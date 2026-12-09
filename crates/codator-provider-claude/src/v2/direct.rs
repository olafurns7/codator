use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use codator_core::failure::{ProbeFailure, ProbeFailureKind};
use codator_core::state::{AuthStatus, StateV2};
use codator_core::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::locks::{CONFIG_STALE, NativeLock, fresh_refresh_lock, sibling};
use super::refresh::{Credentials, Refresh, Refreshed, live_owner};
use super::{Endpoints, HttpError, HttpResponse, rate_limit};
use crate::native::{NativeProbeError, probe_usage_for_daemon};
use crate::probe_state::{
    Outcome, ProbeState, Stamp, ensure_auth, has_spent_guard, persist, set_auth,
};
use crate::setup::identity;

const REQUESTS: usize = 30;
const HOUR: Duration = Duration::from_secs(3600);
const POST_429_FLOOR: Duration = Duration::from_secs(360);
const GET_TIMEOUT: Duration = Duration::from_secs(20);
const CONFIG_WAIT: Duration = Duration::from_secs(1);
const CONFIRMATION_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
struct ConfirmedIdentity {
    refresh_fp: String,
    plan: String,
    /// The credentials' `subscriptionType` when the profile was read. It can lag the
    /// profile (native rewrites it later), so the cache is keyed on it as well as `plan`.
    #[serde(default)]
    credential_plan: Option<String>,
    email: String,
    org: String,
    at: Stamp,
}

impl ConfirmedIdentity {
    fn valid(&self, latest: SystemTime) -> bool {
        self.at.0 <= latest
            && self.refresh_fp.len() == 64
            && self.refresh_fp.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !self.email.is_empty()
            && self.email.len() <= 320
            && !self.org.is_empty()
            && self.org.len() <= 128
            && (crate::usage::known_subscription(&self.plan)
                || self.plan.eq_ignore_ascii_case("free"))
            && self.plan.len() <= 32
            && self.credential_plan.as_ref().is_none_or(|plan| {
                plan.len() <= 32
                    && (crate::usage::known_subscription(plan) || plan.eq_ignore_ascii_case("free"))
            })
    }
}

enum Profile {
    Verified(String),
    Unconfirmed,
}

pub(super) enum Reading {
    Snapshot(Value),
    Retain,
    Unconfirmed,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct DirectState {
    pub(crate) last_attempt: Option<Stamp>,
    pub(crate) identity_unconfirmed: bool,
    pub(crate) native_snapshot: bool,
    pub(crate) verify_after_rotation: bool,
    confirmation: Option<ConfirmedIdentity>,
    requests: Vec<Stamp>,
    last_429: Option<Stamp>,
    wait_until: Option<Stamp>,
    pub(crate) last_success: Option<Stamp>,
    pub(crate) access_until: Option<Stamp>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl DirectState {
    pub(crate) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub(crate) fn valid(&self, latest: SystemTime) -> bool {
        self.requests.len() <= REQUESTS
            && self.requests.is_sorted_by_key(|at| at.0)
            && self.requests.last().is_none_or(|at| at.0 <= latest)
            && self.last_success.is_none_or(|at| at.0 <= latest)
            && self.last_attempt.is_none_or(|at| at.0 <= latest)
            && self
                .confirmation
                .as_ref()
                .is_none_or(|entry| entry.valid(latest))
            && match (self.last_429, self.wait_until) {
                (Some(at), Some(until)) => {
                    at.0 <= latest
                        && at.0 < until.0
                        && until.0 <= at.0 + Duration::from_secs(365 * 86400 + 900)
                }
                (None, None) => true,
                _ => false,
            }
    }

    pub(crate) fn not_before(&self, now: SystemTime) -> Option<SystemTime> {
        let budget = (self.requests.len() == REQUESTS).then(|| self.requests[0].0 + HOUR);
        let floor = self.last_429.filter(|at| now < at.0 + HOUR).and_then(|at| {
            self.last_success
                .filter(|success| success.0 >= at.0)
                .map(|success| success.0 + POST_429_FLOOR)
        });
        [budget, floor, self.wait_until.map(|at| at.0)]
            .into_iter()
            .flatten()
            .filter(|&at| at > now)
            .max()
    }

    pub(super) fn rate_limit_until(&self, now: SystemTime) -> Option<SystemTime> {
        self.wait_until.map(|at| at.0).filter(|&at| at > now)
    }

    pub(super) fn sync_access(&mut self, file: &StateV2, disk: Option<&Credentials>) {
        if !has_spent_guard(file) {
            self.access_until = disk.and_then(Credentials::expires).map(Stamp);
        }
    }

    fn reserve_get(&mut self, now: SystemTime) {
        self.requests.retain(|at| at.0 + HOUR > now);
        let index = self.requests.partition_point(|at| at.0 <= now);
        self.requests.insert(index, Stamp(now));
    }

    pub(super) fn set_rate_limit(&mut self, now: SystemTime, failure: &ProbeFailure) {
        self.last_429 = Some(Stamp(now));
        self.wait_until = failure.retry_at.map(Stamp);
    }
}

pub(super) struct Observation<'a> {
    pub(super) store: &'a Store,
    pub(super) refresh: Refresh<'a>,
    pub(super) endpoints: &'a Endpoints,
    pub(super) native: Option<&'a Path>,
    pub(super) base: &'a [(std::ffi::OsString, std::ffi::OsString)],
    pub(super) refresh_enabled: bool,
    pub(super) now: SystemTime,
    pub(super) started: Instant,
    /// Why the native usage check was skipped, when it was.
    pub(super) deferred: Cell<Option<&'static str>>,
}

impl Observation<'_> {
    fn now(&self) -> SystemTime {
        self.now + self.started.elapsed()
    }

    pub(super) fn usage(
        &self,
        file: &mut StateV2,
        probe: &mut ProbeState,
        disk: Option<Credentials>,
    ) -> Result<Reading, NativeProbeError> {
        let mut refreshed = false;
        let mut disk = match disk {
            Some(disk) if disk.has_live_access(self.now()) => disk,
            _ if self.refresh_enabled
                && !has_spent_guard(file)
                && !fresh_refresh_lock(self.refresh.native.path()) =>
            {
                let Some(disk) = self.refresh_access(file, probe, None)? else {
                    return Ok(Reading::Retain);
                };
                refreshed = true;
                disk
            }
            _ if !self.refresh_enabled => {
                return self
                    .native_usage(file, probe)
                    .unwrap_or(Ok(Reading::Retain));
            }
            _ => return Ok(Reading::Retain),
        };
        let mut response = match self.get(file, probe, &self.endpoints.usage, &disk) {
            Ok(Some(response)) => response,
            Ok(None) => return Ok(Reading::Retain),
            Err(NativeProbeError::Failed(error)) => return self.fallback(file, probe, error),
            Err(error) => return Err(error),
        };
        if response.status == 401 && !refreshed {
            let rejected = disk.access_fp();
            self.reject(file, probe, &disk, rejected.as_deref())?;
            if !self.refresh_enabled || has_spent_guard(file) {
                return Err(ProbeFailure::new(ProbeFailureKind::Auth).into());
            }
            let Some(current) = self.refresh_access(file, probe, rejected.as_deref())? else {
                return Err(ProbeFailure::new(ProbeFailureKind::Auth).into());
            };
            disk = current;
            let Some(retried) = self.get(file, probe, &self.endpoints.usage, &disk)? else {
                return Ok(Reading::Retain);
            };
            response = retried;
        }
        match response.status {
            401 | 403 => {
                let rejected = if response.status == 401 {
                    disk.access_fp()
                } else {
                    None
                };
                self.reject(file, probe, &disk, rejected.as_deref())?;
                Err(ProbeFailure::new(ProbeFailureKind::Auth).into())
            }
            429 => Err(self.rate_limited(probe, &response).into()),
            200 => {
                let reading = self.project_usage(file, probe, &disk, &response);
                probe.direct.last_success = Some(probe.attempted_at);
                reading
            }
            _ => self.fallback(file, probe, transport()),
        }
    }

    fn refresh_access(
        &self,
        file: &mut StateV2,
        probe: &mut ProbeState,
        rejected: Option<&str>,
    ) -> Result<Option<Credentials>, NativeProbeError> {
        match self.refresh.run(file, rejected, self.now()) {
            Ok(Refreshed::Access(disk)) => {
                probe.direct.sync_access(file, Some(&disk));
                Ok(Some(disk))
            }
            Ok(Refreshed::Skipped) => Ok(None),
            Ok(Refreshed::Failure(failure)) => {
                if failure.kind == ProbeFailureKind::RateLimit {
                    probe.direct.set_rate_limit(self.now(), &failure);
                }
                Err(failure.into())
            }
            Err(_) => Err(transport().into()),
        }
    }

    fn project_usage(
        &self,
        file: &mut StateV2,
        probe: &mut ProbeState,
        disk: &Credentials,
        response: &HttpResponse,
    ) -> Result<Reading, NativeProbeError> {
        let raw = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .filter(|value| value.is_object() && value["error"].is_null());
        let Some(raw) = raw else {
            return self.fallback(file, probe, ProbeFailure::new(ProbeFailureKind::Malformed));
        };
        match self.confirm_plan(file, probe, disk)? {
            Profile::Verified(plan) => {
                probe.direct.access_until = disk.expires().map(Stamp);
                probe.direct.identity_unconfirmed = false;
                probe.direct.native_snapshot = false;
                Ok(Reading::Snapshot(to_native_usage(&raw, Some(&plan))))
            }
            Profile::Unconfirmed => Ok(Reading::Unconfirmed),
        }
    }

    fn get(
        &self,
        file: &mut StateV2,
        probe: &mut ProbeState,
        endpoint: &str,
        disk: &Credentials,
    ) -> Result<Option<HttpResponse>, NativeProbeError> {
        if self.refresh.cancel.is_cancelled() {
            return Err(NativeProbeError::Cancelled);
        }
        let now = self.now();
        let Some(access) = disk
            .access()
            .filter(|_| disk.expires().is_some_and(|at| at > now))
        else {
            return Ok(None);
        };
        if probe.direct.not_before(now).is_some() {
            return Ok(None);
        }
        let previous = probe.direct.clone();
        let mut reserved = file.clone();
        probe.direct.reserve_get(now);
        if persist(
            self.refresh.state,
            self.refresh.account,
            &mut reserved,
            probe,
        )
        .is_err()
        {
            probe.direct = previous;
            return Err(transport().into());
        }
        *file = reserved;
        self.refresh
            .http
            .get(
                endpoint,
                access,
                Instant::now() + GET_TIMEOUT,
                self.refresh.cancel,
            )
            .map(Some)
            .map_err(|error| {
                if error == HttpError::Cancelled || self.refresh.cancel.is_cancelled() {
                    NativeProbeError::Cancelled
                } else {
                    transport().into()
                }
            })
    }

    fn reject(
        &self,
        file: &mut StateV2,
        probe: &mut ProbeState,
        disk: &Credentials,
        rejected: Option<&str>,
    ) -> Result<(), NativeProbeError> {
        let now = self.now();
        set_auth(file, AuthStatus::AuthExpired, now);
        let auth = ensure_auth(file, now);
        if !matches!(auth.status, AuthStatus::AuthDead | AuthStatus::FateUnknown)
            && auth.pending_refresh_fp.is_none()
        {
            auth.credential_fp = disk.refresh_fp();
        }
        auth.extra.remove("rejected_access_fp");
        if let Some(fp) = rejected {
            auth.extra.insert("rejected_access_fp".into(), json!(fp));
        }
        probe.outcome = Outcome::Auth;
        persist(self.refresh.state, self.refresh.account, file, probe)
            .map_err(|_| NativeProbeError::Failed(ProbeFailure::new(ProbeFailureKind::Auth)))
    }

    fn fallback(
        &self,
        file: &StateV2,
        probe: &mut ProbeState,
        error: ProbeFailure,
    ) -> Result<Reading, NativeProbeError> {
        if self.refresh_enabled
            && let Some(result) = self.native_usage(file, probe)
        {
            return result;
        }
        Err(error.into())
    }

    fn native_usage(
        &self,
        file: &StateV2,
        probe: &mut ProbeState,
    ) -> Option<Result<Reading, NativeProbeError>> {
        let profile = self.refresh.native.path();
        let Some(binary) = self.native.filter(|binary| binary.is_absolute()) else {
            self.deferred.set(Some("native claude was not found"));
            return None;
        };
        // A live owner of this login is skipped only when Codator is its single refresh
        // writer. In the read-only stage the probe is just another native session.
        let deferred = if has_spent_guard(file) {
            Some("a token renewal is not yet confirmed")
        } else if self.refresh.cancel.is_cancelled() {
            Some("cancelled")
        } else if fresh_refresh_lock(profile) {
            Some("another Claude process is renewing the token")
        } else if self.refresh_enabled && live_owner(profile) {
            Some("a process is using this profile")
        } else {
            None
        };
        if deferred.is_some() {
            self.deferred.set(deferred);
            return None;
        }
        Some(
            probe_usage_for_daemon(binary, profile, self.refresh.cancel, self.base).map(
                |payload| {
                    probe.direct.access_until = None;
                    probe.direct.identity_unconfirmed = false;
                    if payload["error"].is_null() {
                        probe.direct.native_snapshot = true;
                    }
                    Reading::Snapshot(payload)
                },
            ),
        )
    }

    fn rate_limited(&self, probe: &mut ProbeState, response: &HttpResponse) -> ProbeFailure {
        let now = self.now();
        let failure = rate_limit(response.retry_after.as_deref(), now);
        probe.direct.set_rate_limit(now, &failure);
        failure
    }

    fn confirm_plan(
        &self,
        file: &mut StateV2,
        probe: &mut ProbeState,
        disk: &Credentials,
    ) -> Result<Profile, NativeProbeError> {
        let Some(plan) = disk.subscription().map(str::trim).filter(|plan| {
            crate::usage::known_subscription(plan) || plan.eq_ignore_ascii_case("free")
        }) else {
            probe.direct.confirmation = None;
            return Ok(Profile::Unconfirmed);
        };
        let fingerprint = disk.refresh_fp();
        let now = self.now();
        // `None` only when the native config lock is busy: the identity is unknown, not changed.
        let local = self.local_identity();
        let same_identity = |cached: &ConfirmedIdentity, local: &crate::Identity| {
            local
                .email
                .as_deref()
                .is_some_and(|email| email.eq_ignore_ascii_case(&cached.email))
                && local.org_uuid.as_deref() == Some(cached.org.as_str())
        };
        if let (Some(cached), Some(local)) = (&probe.direct.confirmation, &local)
            && !same_identity(cached, local)
        {
            // Revoke the confirmed identity's allowance now, so a failed or rate-limited
            // re-confirmation cannot leave it launchable for the new identity.
            probe.direct.identity_unconfirmed = true;
        }
        if let Some(cached) = &mut probe.direct.confirmation
            && fingerprint.as_ref() == Some(&cached.refresh_fp)
            && now
                .duration_since(cached.at.0)
                .is_ok_and(|age| age < CONFIRMATION_TTL)
            && local
                .as_ref()
                .is_none_or(|local| same_identity(cached, local))
        {
            if cached.plan.eq_ignore_ascii_case(plan) {
                // The credentials caught up: a later change away from this plan re-verifies.
                cached.credential_plan = None;
                return Ok(Profile::Verified(cached.plan.clone()));
            }
            if cached
                .credential_plan
                .as_deref()
                .is_some_and(|seen| seen.eq_ignore_ascii_case(plan))
            {
                return Ok(Profile::Verified(cached.plan.clone()));
            }
        }
        probe.direct.confirmation = None;
        let Some(crate::Identity {
            email: Some(email),
            org_uuid: Some(org),
        }) = local
        else {
            return Ok(Profile::Unconfirmed);
        };
        let response = match self.get(file, probe, &self.endpoints.profile, disk) {
            Ok(Some(response)) => response,
            Ok(None) | Err(NativeProbeError::Failed(_)) => return Ok(Profile::Unconfirmed),
            Err(error) => return Err(error),
        };
        if response.status == 429 {
            return Err(self.rate_limited(probe, &response).into());
        }
        if response.status != 200 {
            return Ok(Profile::Unconfirmed);
        }
        let Ok(profile) = serde_json::from_slice::<Value>(&response.body) else {
            return Ok(Profile::Unconfirmed);
        };
        // An identity mismatch or an unrecognised plan is not evidence of "no
        // subscription": stay unconfirmed (hidden, never ineligible).
        let Some(verified) = profile_plan(&profile, &email, &org) else {
            return Ok(Profile::Unconfirmed);
        };
        if let Some(refresh_fp) = fingerprint {
            let confirmed = ConfirmedIdentity {
                refresh_fp,
                plan: verified.to_owned(),
                credential_plan: (!verified.eq_ignore_ascii_case(plan)).then(|| plan.to_owned()),
                email,
                org,
                at: Stamp(now),
            };
            if confirmed.valid(self.now()) {
                probe.direct.confirmation = Some(confirmed);
            }
        }
        // The profile is the server's view; native claude adopts it over a stale
        // credentials `subscriptionType` the same way.
        Ok(Profile::Verified(verified.to_owned()))
    }

    fn local_identity(&self) -> Option<crate::Identity> {
        let native = self.refresh.native.path();
        let config = if fs::symlink_metadata(native.join(".config.json"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            native.join(".claude.json")
        } else {
            native.join(".config.json")
        };
        match NativeLock::acquire(
            &sibling(&config, ".lock"),
            CONFIG_STALE,
            Instant::now() + CONFIG_WAIT,
            self.refresh.cancel,
        ) {
            Ok(_lock) => Some(identity(self.store, self.refresh.account)),
            // Genuine contention only: the identity is unknown, not changed.
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => None,
            // An unsafe or unreadable lock, or cancellation: nothing is confirmed.
            Err(_) => Some(crate::Identity::default()),
        }
    }
}

/// The plan a `/api/oauth/profile` body names for this local identity, or `None` when
/// the identity differs or no plan is recognised.
///
/// Native claude (2.1.337) derives `subscriptionType` from
/// `organization.organization_type` through a fixed table (`claude_max`, `claude_pro`,
/// `claude_team`, `claude_enterprise`); `account.has_claude_max`/`has_claude_pro` only
/// drive an upsell notice there and are used here as a last resort.
pub(super) fn profile_plan(profile: &Value, email: &str, org: &str) -> Option<&'static str> {
    let account = &profile["account"];
    let organization = &profile["organization"];
    let same = account["email"]
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case(email))
        && organization["uuid"].as_str() == Some(org);
    if !same {
        return None;
    }
    let named = |field: &Value| {
        let value = field.as_str()?.trim().to_ascii_lowercase();
        match value.strip_prefix("claude_").unwrap_or(&value) {
            "max" => Some("max"),
            "pro" => Some("pro"),
            "team" => Some("team"),
            "enterprise" => Some("enterprise"),
            "free" => Some("free"),
            _ => None,
        }
    };
    // A present field decides alone, even when unrecognised or malformed: native treats an
    // unmapped type as no subscription, so a weaker field must not override it.
    for field in [
        &organization["organization_type"],
        &organization["subscription_type"],
    ] {
        if !field.is_null() {
            return named(field);
        }
    }
    if account["has_claude_max"] == true {
        Some("max")
    } else if account["has_claude_pro"] == true {
        Some("pro")
    } else {
        None
    }
}

pub(super) fn to_native_usage(raw: &Value, plan: Option<&str>) -> Value {
    let mut limits = serde_json::Map::new();
    for key in [
        "five_hour",
        "seven_day",
        "seven_day_oauth_apps",
        "seven_day_opus",
        "seven_day_sonnet",
        "model_scoped",
        "limits",
    ] {
        if let Some(window) = raw.get(key) {
            limits.insert(key.into(), window.clone());
        }
    }
    let available = if limits.values().any(|value| !value.is_null()) {
        Some(true)
    } else if limits.is_empty() {
        None
    } else {
        Some(false)
    };
    json!({
        "subscription_type": plan,
        "rate_limits_available": available,
        "rate_limits": (!limits.is_empty()).then_some(limits),
    })
}

fn transport() -> ProbeFailure {
    ProbeFailure::new(ProbeFailureKind::Transport)
}
