use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::failure::{
    ProbeFailure, ProbeFailureKind, classify_native_error, probe_failure_reason,
};
use codator_core::quota::{ModelFamily, Quota};
use codator_core::state::{AuthState, AuthStatus, Loaded, StateIo, StateV2};
use codator_core::status::{AccountDetails, ProbeOutcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::native::NativeProbeError;
use crate::status::{LastGood, details, usage_windows};
use crate::timestamp;
use crate::usage::{Scope, Usage, model_key, parse_quota, sanitize};

const REFRESH_FENCE: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(60);
pub(crate) const FRESHNESS: Duration = Duration::from_secs(300);
const RATE_LIMIT: Duration = Duration::from_secs(900);
const CLOCK_TOLERANCE: Duration = Duration::from_secs(120);
const MAX_RATE_LIMIT: Duration = Duration::from_secs(366 * 24 * 3600);
const EXHAUSTED: &str = "all applicable usage headroom is exhausted";
const RETRY_PREFIX: &str = "Claude usage probe cooling down; retry after ";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Stamp(pub(crate) SystemTime);

impl TryFrom<String> for Stamp {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        timestamp::parse(&value)
            .map(Self)
            .ok_or("invalid timestamp")
    }
}

impl From<Stamp> for String {
    fn from(value: Stamp) -> Self {
        timestamp::format(value.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Reserved,
    Usable,
    Unknown,
    Transport,
    RateLimit,
    Malformed,
    Auth,
}

impl Outcome {
    pub(crate) fn failure(self) -> Option<ProbeFailureKind> {
        match self {
            Self::Transport => Some(ProbeFailureKind::Transport),
            Self::RateLimit => Some(ProbeFailureKind::RateLimit),
            Self::Malformed => Some(ProbeFailureKind::Malformed),
            Self::Auth => Some(ProbeFailureKind::Auth),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Denial {
    pub(crate) scope: Scope,
    pub(crate) until: Stamp,
    pub(crate) observed_at: Stamp,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl Denial {
    pub(crate) fn active(&self, now: SystemTime) -> bool {
        self.observed_at.0 <= now && now < self.until.0
    }

    fn from_usage(usage: &Usage, now: SystemTime) -> Vec<Self> {
        usage.rate_limits.as_ref().map_or_else(Vec::new, |limits| {
            limits
                .exhaustions(now)
                .into_iter()
                .map(|(scope, until)| Self {
                    scope,
                    until: Stamp(until),
                    observed_at: Stamp(now),
                    extra: BTreeMap::new(),
                })
                .collect()
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ProbeState {
    pub(crate) outcome: Outcome,
    pub(crate) attempted_at: Stamp,
    pub(crate) observed_at: Option<Stamp>,
    pub(crate) next_probe_at: Stamp,
    pub(crate) subscription: bool,
    subscription_until: Option<Stamp>,
    pub(crate) snapshot: Option<Value>,
    #[serde(default)]
    allowance_models: Vec<String>,
    #[serde(default)]
    pub(crate) denials: Vec<Denial>,
    pub(crate) last_good: Option<LastGood>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl ProbeState {
    fn reserved(now: SystemTime) -> Self {
        Self {
            outcome: Outcome::Reserved,
            attempted_at: Stamp(now),
            observed_at: None,
            next_probe_at: Stamp(now + RETRY),
            subscription: false,
            subscription_until: None,
            snapshot: None,
            allowance_models: Vec::new(),
            denials: Vec::new(),
            last_good: None,
            extra: BTreeMap::new(),
        }
    }

    fn reserve(&mut self, now: SystemTime) {
        self.attempted_at = Stamp(now);
        self.next_probe_at = Stamp(now + RETRY);
        if self.outcome != Outcome::Auth {
            self.outcome = Outcome::Reserved;
        }
        self.allowance_models.clear();
        self.denials.retain(|denial| denial.active(now));
    }

    fn valid(&self, now: SystemTime) -> bool {
        if self.attempted_at.0 > now + CLOCK_TOLERANCE
            || self
                .last_good
                .as_ref()
                .is_some_and(|last_good| !last_good.valid(now + CLOCK_TOLERANCE))
            || self.allowance_models.len() > crate::usage::MODEL_CHOICES.len()
            || self
                .allowance_models
                .iter()
                .enumerate()
                .any(|(i, model)| self.allowance_models[..i].contains(model))
            || self.denials.len() > 6
            || self
                .denials
                .iter()
                .any(|d| d.until.0 <= d.observed_at.0 || d.observed_at.0 > now + CLOCK_TOLERANCE)
        {
            return false;
        }
        let expected = self.attempted_at.0
            + if self.outcome == Outcome::Usable {
                FRESHNESS
            } else {
                RETRY
            };
        if self.outcome == Outcome::RateLimit {
            if self.next_probe_at.0 <= self.attempted_at.0
                || self.next_probe_at.0 > now + MAX_RATE_LIMIT
            {
                return false;
            }
        } else if self.next_probe_at.0 != expected {
            return false;
        }

        let completed = matches!(self.outcome, Outcome::Usable | Outcome::Unknown);
        let (Some(snapshot), Some(observed)) = (&self.snapshot, self.observed_at) else {
            return self.snapshot.is_none()
                && self.observed_at.is_none()
                && !completed
                && !self.subscription
                && self.subscription_until.is_none()
                && self.allowance_models.is_empty();
        };
        if observed.0 > now + CLOCK_TOLERANCE
            || self.subscription != self.subscription_until.is_some()
            || completed && self.subscription && self.subscription_until != Some(self.next_probe_at)
            || !completed && !self.allowance_models.is_empty()
        {
            return false;
        }

        let (Ok(projection), Ok(usage)) = (
            sanitize(snapshot, observed.0),
            serde_json::from_value::<Usage>(snapshot.clone()),
        ) else {
            return false;
        };
        let canonical = serde_json::to_value(projection.usage);
        let known_fields = serde_json::to_value(usage);
        canonical.ok() == known_fields.ok()
            && self.subscription == projection.subscription
            && self
                .allowance_models
                .iter()
                .all(|model| projection.known_models.contains(&model.as_str()))
            && (!completed || (self.outcome == Outcome::Usable) == projection.usable)
    }

    fn merge_denials(&mut self, next: Vec<Denial>, now: SystemTime) {
        self.denials.retain(|denial| denial.active(now));
        for denial in next.into_iter().filter(|d| d.active(now)) {
            if let Some(old) = self
                .denials
                .iter_mut()
                .find(|old| old.scope == denial.scope)
            {
                if (denial.until.0, denial.observed_at.0) > (old.until.0, old.observed_at.0) {
                    old.until = denial.until;
                    old.observed_at = denial.observed_at;
                }
            } else {
                self.denials.push(denial);
            }
        }
    }

    fn quota(&self, now: SystemTime, model: Option<ModelFamily>) -> Quota {
        if self.outcome == Outcome::Auth {
            return Quota {
                probe_failure: Some(ProbeFailureKind::Auth),
                ..Quota::default()
            };
        }
        let failure = self.outcome.failure();
        let subscription = self.subscription
            && match self.outcome {
                Outcome::Reserved => false,
                Outcome::Transport | Outcome::RateLimit | Outcome::Malformed => true,
                _ => self.subscription_until.is_some_and(|until| now < until.0),
            };
        let previous = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| parse_quota(snapshot, now, model).ok());
        if self
            .denials
            .iter()
            .any(|denial| denial.active(now) && denial.scope.applies(model))
        {
            return Quota {
                subscription,
                known: true,
                reason: self.retry(EXHAUSTED),
                probe_failure: failure,
                ..Quota::default()
            };
        }
        if self.outcome == Outcome::Reserved {
            return Quota {
                reason: self.retry(""),
                ..Quota::default()
            };
        }
        if let Some(mut quota) = previous {
            quota.subscription = subscription;
            quota.probe_failure = failure;
            if quota.known && !quota.eligible {
                quota.reason = self.retry(&quota.reason);
                return quota;
            }
            if failure.is_none()
                && subscription
                && self.observed_at.is_some_and(|at| fresh(at.0, now))
                && self
                    .allowance_models
                    .iter()
                    .any(|key| key == model_key(model))
            {
                return quota;
            }
            if failure.is_none() {
                return Quota {
                    subscription,
                    reason: self.retry(&quota.reason),
                    ..Quota::default()
                };
            }
        }
        Quota {
            subscription,
            reason: self.retry(""),
            probe_failure: failure,
            ..Quota::default()
        }
    }

    fn retry(&self, reason: &str) -> String {
        let at = timestamp::format(self.next_probe_at.0);
        if reason.is_empty() {
            format!("{RETRY_PREFIX}{at}")
        } else {
            format!("{reason}; {RETRY_PREFIX}{at}")
        }
    }
}

pub(crate) fn fresh(observed: SystemTime, now: SystemTime) -> bool {
    now.duration_since(observed)
        .is_ok_and(|age| age < FRESHNESS)
}

pub(crate) fn run(
    state_io: &dyn StateIo,
    account: &Account,
    model: Option<ModelFamily>,
    force: bool,
    cancel: &Cancel,
    clock: impl Fn() -> SystemTime,
    native: impl FnOnce() -> Result<Value, NativeProbeError>,
) -> ProbeOutcome {
    if cancel.is_cancelled() {
        return cancelled(model);
    }
    let attempted = clock();
    let (mut file, mut state) = match state_io.load(account) {
        Ok(Loaded::Missing) => (
            StateV2::new(Provider::Claude),
            ProbeState::reserved(attempted),
        ),
        Ok(Loaded::Valid(file)) => {
            if let Some(raw) = &file.probe {
                match serde_json::from_value::<ProbeState>(raw.clone()) {
                    Ok(mut state) if state.valid(attempted) => {
                        if auth_denied(&file) {
                            state.outcome = Outcome::Auth;
                        }
                        if has_spent_guard(&file)
                            || (!force
                                && (state.outcome == Outcome::Auth
                                    || attempted < state.next_probe_at.0))
                            || force && attempted < state.attempted_at.0 + REFRESH_FENCE
                        {
                            return result(account, &file, &state, attempted, model, false);
                        }
                        (file, state)
                    }
                    _ => return reserve_invalid(state_io, account, file, attempted, model),
                }
            } else {
                let mut state = ProbeState::reserved(attempted);
                if auth_denied(&file) {
                    state.outcome = Outcome::Auth;
                    if !force || has_spent_guard(&file) {
                        return result(account, &file, &state, attempted, model, false);
                    }
                }
                (file, state)
            }
        }
        Ok(Loaded::Invalid) => {
            return reserve_invalid(
                state_io,
                account,
                StateV2::new(Provider::Claude),
                attempted,
                model,
            );
        }
        Err(_) => {
            return local_error(
                "Claude local usage state is unsafe or unavailable",
                "local usage snapshot is unavailable",
                model,
            );
        }
    };

    state.reserve(attempted);
    if cancel.is_cancelled() {
        return cancelled(model);
    }
    if persist(state_io, account, &mut file, &state).is_err() {
        return local_error(
            "Claude usage cooldown could not be recorded",
            "local usage snapshot is unavailable",
            model,
        );
    }
    if cancel.is_cancelled() {
        return cancelled(model);
    }
    let payload = match native() {
        Err(NativeProbeError::Cancelled) => return cancelled(model),
        Err(NativeProbeError::Failed(error)) => Err(error),
        Ok(payload) => Ok(payload),
    };
    let completed = clock();
    let mut next = state.clone();
    let mut next_file = file.clone();
    let error = match payload {
        Ok(payload) if !payload["error"].is_null() => {
            Some(classify_native_error(&payload, completed))
        }
        Ok(payload) => match sanitize(&payload, completed) {
            Ok(projected) if state.outcome != Outcome::Auth || projected.usable => {
                let denials = Denial::from_usage(&projected.usage, completed);
                if projected.usable {
                    let old_denials = std::mem::take(&mut next.denials);
                    next.merge_denials(denials, completed);
                    for denial in &mut next.denials {
                        if let Some(old) = old_denials.iter().find(|old| old.scope == denial.scope)
                        {
                            denial.extra.clone_from(&old.extra);
                        }
                    }
                    next.last_good = projected.subscription.then(|| {
                        let mut last_good =
                            LastGood::new(completed, usage_windows(&projected.usage, completed));
                        last_good.preserve_extensions(next.last_good.as_ref());
                        last_good
                    });
                    set_auth(&mut next_file, AuthStatus::Ok, completed);
                } else {
                    next.merge_denials(denials, completed);
                    if projected.subscription {
                        set_auth(&mut next_file, AuthStatus::Ok, completed);
                    }
                }
                next.outcome = if projected.usable {
                    Outcome::Usable
                } else {
                    Outcome::Unknown
                };
                next.observed_at = Some(Stamp(completed));
                next.next_probe_at =
                    Stamp(attempted + if projected.usable { FRESHNESS } else { RETRY });
                next.subscription = projected.subscription;
                next.subscription_until = projected.subscription.then_some(next.next_probe_at);
                next.allowance_models = projected
                    .known_models
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                let mut snapshot =
                    serde_json::to_value(projected.usage).expect("serializable usage snapshot");
                if let Some(old) = &state.snapshot {
                    preserve_snapshot_extensions(&mut snapshot, old);
                }
                next.snapshot = Some(snapshot);
                None
            }
            Ok(projected) => {
                next.merge_denials(Denial::from_usage(&projected.usage, completed), completed);
                Some(ProbeFailure::new(ProbeFailureKind::Malformed))
            }
            Err(()) => {
                if let Ok(usage) = serde_json::from_value::<Usage>(payload) {
                    next.merge_denials(Denial::from_usage(&usage, completed), completed);
                }
                Some(ProbeFailure::new(ProbeFailureKind::Malformed))
            }
        },
        Err(error) => Some(error),
    };

    if let Some(error) = &error {
        next.outcome = if state.outcome == Outcome::Auth || error.kind == ProbeFailureKind::Auth {
            set_auth(&mut next_file, AuthStatus::AuthExpired, completed);
            Outcome::Auth
        } else {
            match error.kind {
                ProbeFailureKind::Transport => Outcome::Transport,
                ProbeFailureKind::RateLimit => {
                    next.next_probe_at = Stamp(error.retry_at.unwrap_or(attempted + RATE_LIMIT));
                    Outcome::RateLimit
                }
                ProbeFailureKind::Malformed => Outcome::Malformed,
                ProbeFailureKind::Auth => unreachable!("auth handled above"),
            }
        };
    }

    // A reply already received remains authoritative even if the caller is cancelling.
    let persisted = persist(state_io, account, &mut next_file, &next);
    if cancel.is_cancelled() {
        return cancelled(model);
    }
    if persisted.is_err() {
        state.merge_denials(next.denials, completed);
        let mut outcome = result(account, &file, &state, completed, model, error.is_some());
        if let Some(error) = error {
            outcome.quota.probe_failure = Some(error.kind);
            outcome.quota.reason = format!(
                "{}; {}",
                probe_failure_reason(account, error.kind),
                outcome.quota.reason
            );
            if error.kind == ProbeFailureKind::Auth {
                outcome.details.auth_status = Some(AuthStatus::AuthExpired);
            }
        }
        return outcome;
    }
    result(account, &next_file, &next, completed, model, false)
}

fn preserve_snapshot_extensions(next: &mut Value, old: &Value) {
    match (next, old) {
        (Value::Object(next), Value::Object(old)) => {
            for (key, value) in old {
                if let Some(field) = next.get_mut(key) {
                    preserve_snapshot_extensions(field, value);
                } else {
                    next.insert(key.clone(), value.clone());
                }
            }
        }
        (Value::Array(next), Value::Array(old)) => {
            // A scoped window can move when the native CLI changes the order it reports.
            for window in next {
                if let Some(previous) = old.iter().find(|row| {
                    row["display_name"] == window["display_name"]
                        && row["resets_at"] == window["resets_at"]
                        && row["utilization"] == window["utilization"]
                }) {
                    preserve_snapshot_extensions(window, previous);
                }
            }
        }
        _ => {}
    }
}

fn reserve_invalid(
    io: &dyn StateIo,
    account: &Account,
    mut file: StateV2,
    now: SystemTime,
    model: Option<ModelFamily>,
) -> ProbeOutcome {
    let mut state = ProbeState::reserved(now);
    if auth_denied(&file) {
        state.outcome = Outcome::Auth;
    }
    if persist(io, account, &mut file, &state).is_err() {
        return local_error(
            "Claude local usage state is invalid and its cooldown could not be recorded",
            "local usage snapshot is unavailable",
            model,
        );
    }
    result(account, &file, &state, now, model, false)
}

fn persist(
    io: &dyn StateIo,
    account: &Account,
    file: &mut StateV2,
    state: &ProbeState,
) -> Result<(), codator_core::state::StateError> {
    file.probe = Some(serde_json::to_value(state).expect("serializable Claude probe state"));
    io.store(account, file)
}

fn auth_denied(file: &StateV2) -> bool {
    has_spent_guard(file)
        || file
            .auth
            .as_ref()
            .is_some_and(|auth| auth.status != AuthStatus::Ok)
}

fn has_spent_guard(file: &StateV2) -> bool {
    file.auth.as_ref().is_some_and(|auth| {
        matches!(auth.status, AuthStatus::AuthDead | AuthStatus::FateUnknown)
            || auth
                .extra
                .get("pending_refresh_fp")
                .is_some_and(|fp| !fp.is_null())
    })
}

fn set_auth(file: &mut StateV2, status: AuthStatus, now: SystemTime) {
    if file.auth.as_ref().is_some_and(|auth| auth.status == status) {
        return;
    }
    let extra = file
        .auth
        .take()
        .map_or_else(BTreeMap::new, |auth| auth.extra);
    file.auth = Some(AuthState {
        status,
        since: timestamp::format(now),
        credential_fp: None,
        struck_fp: None,
        extra,
    });
}

fn result(
    account: &Account,
    file: &StateV2,
    state: &ProbeState,
    now: SystemTime,
    model: Option<ModelFamily>,
    failed: bool,
) -> ProbeOutcome {
    let mut quota = state.quota(now, model);
    if let Some(kind) = quota.probe_failure {
        let reason = probe_failure_reason(account, kind);
        quota.reason = if quota.reason.is_empty() {
            reason
        } else {
            format!("{reason}; {}", quota.reason)
        };
    }
    let mut details = details(state, now, model);
    details.auth_status = if state.outcome == Outcome::Auth || auth_denied(file) {
        Some(AuthStatus::AuthExpired)
    } else {
        file.auth.as_ref().map(|auth| auth.status)
    };
    ProbeOutcome {
        quota,
        failed,
        cancelled: false,
        details,
    }
}

pub(crate) fn local_error(
    reason: &str,
    unavailable: &str,
    model: Option<ModelFamily>,
) -> ProbeOutcome {
    ProbeOutcome {
        quota: Quota {
            reason: reason.into(),
            ..Quota::default()
        },
        failed: true,
        details: AccountDetails {
            model,
            unavailable: Some(unavailable.into()),
            ..AccountDetails::default()
        },
        ..ProbeOutcome::default()
    }
}

fn cancelled(model: Option<ModelFamily>) -> ProbeOutcome {
    ProbeOutcome {
        cancelled: true,
        failed: true,
        details: AccountDetails {
            model,
            ..AccountDetails::default()
        },
        ..ProbeOutcome::default()
    }
}
