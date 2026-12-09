//! Claude usage observation and single-writer OAuth refresh for the daemon.

mod direct;
mod http;
pub(crate) mod locks;
mod refresh;

pub(crate) use direct::DirectState;

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind};
use codator_core::quota::ModelFamily;
use codator_core::state::{AuthStatus, StateIo, StateV2};
use codator_core::status::ProbeOutcome;
use codator_core::store::Store;

use crate::native::NativeProbeError;
use crate::probe_state::{
    Outcome, ProbeState, REFRESH_FENCE, RETRY, Stamp, auth_denied, cancelled, complete,
    has_spent_guard, hide_unverified, local_error, persist, reserve_invalid, result, store_direct,
};
use crate::setup::native_dir;

use direct::{Observation, Reading};
use refresh::{Credentials, FRESHEN, Refresh, Refreshed, reconcile_auth};

/// Token, usage and profile endpoints. Release builds only ever use [`Endpoints::production`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub usage: String,
    pub profile: String,
    pub token: String,
}

impl Endpoints {
    pub fn production() -> Self {
        Endpoints {
            usage: "https://api.anthropic.com/api/oauth/usage".into(),
            profile: "https://api.anthropic.com/api/oauth/profile".into(),
            token: "https://platform.claude.com/v1/oauth/token".into(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// The request certainly did not reach the server.
    BeforeSend,
    /// The request may have reached the server; the response was lost.
    LostAfterSend,
    /// Timed out before transmission.
    Timeout,
    /// Cancelled before transmission.
    Cancelled,
}

pub trait Http: Send + Sync {
    fn get(
        &self,
        url: &str,
        bearer: &str,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError>;
    fn post_form_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError>;
}

/// Real HTTP client (W5: ureq + rustls/ring, 1 MiB response cap).
#[derive(Clone, Copy, Debug, Default)]
pub struct UreqHttp;

/// Per-account daemon policy from `<store>/codatord.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    pub refresh_enabled: bool,
}

/// Caller holds the account `.lock`. Direct usage observation; on a usage 401 with refresh enabled
/// and no spent-generation guard, runs the §6 refresh and retries the usage GET once. No native
/// fallback: equivalent to [`observe_with_native`] with `native = None`.
#[allow(clippy::too_many_arguments)]
pub fn observe(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    model: Option<ModelFamily>,
    force: bool,
    policy: &Policy,
    http: &dyn Http,
    ep: &Endpoints,
    now: SystemTime,
    cancel: &Cancel,
) -> ProbeOutcome {
    observe_with_native(
        store,
        state,
        account,
        model,
        force,
        policy,
        http,
        ep,
        now,
        cancel,
        None,
        &[],
    )
}

/// [`observe`] plus the §5 native fallback probe, using the native `claude` path and base
/// environment the CLI resolved in the caller's process (`codatord` never searches its own `PATH`).
/// The fallback runs only when `native` is `Some`, refresh is enabled for the account and no
/// spent-generation guard applies.
#[allow(clippy::too_many_arguments)]
pub fn observe_with_native(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    model: Option<ModelFamily>,
    force: bool,
    policy: &Policy,
    http: &dyn Http,
    ep: &Endpoints,
    now: SystemTime,
    cancel: &Cancel,
    native: Option<&Path>,
    base: &[(OsString, OsString)],
) -> ProbeOutcome {
    if cancel.is_cancelled() {
        return cancelled(model);
    }
    let started = Instant::now();
    let fail = |reason: &str| local_error(reason, "local usage snapshot is unavailable", model);
    let native_dir = match native_dir(store, account) {
        Ok(dir) => dir,
        Err(reason) => return fail(&reason),
    };
    let account_dir = match store.account_dir(account) {
        Ok(dir) => dir,
        Err(_) => return fail("Claude account directory is unavailable"),
    };
    let mut file = match refresh::load(state, account) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return reserve_invalid(state, account, StateV2::new(Provider::Claude), now, model);
        }
        Err(reason) => return fail(&reason),
    };

    let was_auth = auth_denied(&file);
    if policy.refresh_enabled
        && file
            .auth
            .as_ref()
            .is_some_and(|auth| auth.pending_refresh_fp.is_some())
    {
        if let Err(reason) = recover(store, state, account, now) {
            return fail(&reason);
        }
        match refresh::load(state, account) {
            Ok(Some(reconciled)) => file = reconciled,
            Ok(None) => return fail("Claude local usage state became invalid"),
            Err(reason) => return fail(&reason),
        }
    }
    let disk = match Credentials::read(&native_dir) {
        Ok(disk) => disk,
        Err(reason) => return fail(&reason),
    };
    if reconcile_auth(&mut file, disk.as_ref(), None, now, true)
        && let Err(reason) = refresh::save(state, account, &file)
    {
        return fail(&reason);
    }

    let auth = file.auth.as_ref().map(|auth| auth.status);
    let had_probe = file.probe.is_some();
    let Ok(mut probe) = ProbeState::from_file(&file, now) else {
        return reserve_invalid(state, account, file, now, model);
    };
    if !force
        && !was_auth
        && let Some(imported) = crate::snapshot::cached(store, account, &file, &probe, now, model)
    {
        return imported;
    }
    let access = Access::of(disk.as_ref(), now);
    let credentials_expired = access != Access::Live;
    let can_use_native = native.is_some() && !policy.refresh_enabled;
    let before_expiry = probe.direct.access_until;
    probe.direct.sync_access(&file, disk.as_ref());
    let cleared_auth = (was_auth || probe.outcome == Outcome::Auth) && auth == Some(AuthStatus::Ok);
    if auth == Some(AuthStatus::AuthExpired) || auth == Some(AuthStatus::AuthDead) {
        probe.outcome = Outcome::Auth;
    } else if cleared_auth && probe.outcome == Outcome::Auth {
        probe.outcome = Outcome::Reserved;
        probe.direct.verify_after_rotation = true;
    }

    let last_attempt = probe
        .direct
        .last_attempt
        .or(had_probe.then_some(probe.attempted_at));
    let hard_fence = last_attempt.is_some_and(|at| now < at.0 + REFRESH_FENCE);
    let expired_snapshot = credentials_expired
        && matches!(probe.outcome, Outcome::Usable | Outcome::Unknown)
        && (policy.refresh_enabled || (native.is_some() && !probe.direct.native_snapshot))
        && !has_spent_guard(&file);
    let rotation_retry_due = probe.direct.verify_after_rotation
        && file
            .auth
            .as_ref()
            .and_then(|auth| crate::timestamp::parse(&auth.since))
            .is_some_and(|since| last_attempt.is_none_or(|attempt| since > attempt.0));
    let ordinary_fence = if probe.direct.identity_unconfirmed {
        last_attempt.is_some_and(|at| now < at.0 + RETRY)
    } else {
        had_probe && now < probe.next_probe_at.0
    };
    if auth == Some(AuthStatus::AuthDead)
        || (!force && probe.outcome == Outcome::Auth && auth != Some(AuthStatus::FateUnknown))
        || hard_fence
        || (!force && !cleared_auth && !expired_snapshot && !rotation_retry_due && ordinary_fence)
        || probe.direct.not_before(now).is_some()
    {
        if before_expiry != probe.direct.access_until || cleared_auth {
            if cleared_auth {
                if persist(state, account, &mut file, &probe).is_err() {
                    return fail("Claude usage state could not be updated");
                }
            } else {
                store_direct(&mut file, &probe.direct);
                if let Err(reason) = refresh::save(state, account, &file) {
                    return fail(&reason);
                }
            }
        }
        let expired = credentials_expired && !(can_use_native && probe.direct.native_snapshot);
        let access = if expired { access } else { Access::Live };
        return direct_result(account, &file, &probe, now, model, access, policy);
    }

    let mut previous = probe.clone();
    probe.reserve(now);
    probe.direct.last_attempt = Some(Stamp(now));
    if persist(state, account, &mut file, &probe).is_err() {
        return fail("Claude usage cooldown could not be recorded");
    }
    let observation = Observation {
        store,
        refresh: Refresh {
            native: &native_dir,
            account_dir: &account_dir,
            account,
            state,
            http,
            token_url: &ep.token,
            cancel,
        },
        endpoints: ep,
        native,
        base,
        refresh_enabled: policy.refresh_enabled,
        now,
        started,
    };
    let reading = observation.usage(&mut file, &mut probe, disk);
    let completed = now + started.elapsed();
    let payload = match reading {
        Ok(Reading::Snapshot(payload)) => Ok(payload),
        Ok(reading @ (Reading::Retain | Reading::Unconfirmed)) => {
            if matches!(reading, Reading::Unconfirmed) {
                probe.direct.identity_unconfirmed = true;
            }
            // A skipped follow-up must keep the last snapshot. Keep a newly
            // encountered auth denial instead of restoring an old allowance.
            if probe.outcome != Outcome::Auth {
                previous.direct = probe.direct;
                probe = previous;
            }
            if persist(state, account, &mut file, &probe).is_err() {
                return fail("Claude usage state could not be updated");
            }
            let expired = credentials_expired
                && !(can_use_native && probe.direct.native_snapshot)
                && probe
                    .direct
                    .access_until
                    .is_none_or(|until| until.0 <= completed);
            let access = if expired { access } else { Access::Live };
            return direct_result(account, &file, &probe, completed, model, access, policy);
        }
        Err(NativeProbeError::Failed(error)) => Err(error),
        Err(NativeProbeError::Cancelled) => return cancelled(model),
    };
    complete(
        state, account, model, cancel, file, probe, payload, completed,
    )
}

/// The access token in the native credentials, as observation found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Live,
    Expired,
    Missing,
}

impl Access {
    fn of(disk: Option<&Credentials>, now: SystemTime) -> Self {
        match disk {
            Some(disk) if disk.has_live_access(now) => Self::Live,
            Some(disk) if disk.access().is_some() => Self::Expired,
            _ => Self::Missing,
        }
    }
}

const TOKEN_EXPIRED: &str =
    "Claude access token expired; the sign-in is kept and renews it when a session starts";
const NOT_SIGNED_IN: &str = "Claude is not signed in on this account";

fn direct_result(
    account: &Account,
    file: &StateV2,
    probe: &ProbeState,
    now: SystemTime,
    model: Option<ModelFamily>,
    access: Access,
    policy: &Policy,
) -> ProbeOutcome {
    let mut outcome = result(account, file, probe, now, model, false);
    let reason = match access {
        Access::Live => return outcome,
        // With refresh enabled Codator renews the token itself; keep its old wording and rules.
        _ if policy.refresh_enabled => "Claude access token is unavailable or expired",
        Access::Expired => TOKEN_EXPIRED,
        Access::Missing => NOT_SIGNED_IN,
    };
    // Read-only stage: the native CLI renews an expired token when a session starts, so a
    // previously verified subscription stays launchable explicitly (never automatically).
    let explicit = !policy.refresh_enabled
        && access == Access::Expired
        && verified_before_expiry(file, probe, &outcome);
    hide_unverified(&mut outcome, reason);
    if explicit && outcome.quota.probe_failure != Some(ProbeFailureKind::Auth) {
        outcome.quota.subscription = true;
    }
    outcome
}

/// The last observation verified the subscription, and nothing since denies the account: no
/// auth denial or spent-generation guard, no unconfirmed identity, and no known exhaustion.
fn verified_before_expiry(file: &StateV2, probe: &ProbeState, outcome: &ProbeOutcome) -> bool {
    probe.subscription
        && matches!(
            probe.outcome,
            Outcome::Usable | Outcome::Transport | Outcome::RateLimit
        )
        && !has_spent_guard(file)
        && file
            .auth
            .as_ref()
            .is_none_or(|auth| auth.status == AuthStatus::Ok)
        && !probe.direct.identity_unconfirmed
        && !probe.direct.verify_after_rotation
        && !(outcome.quota.known && !outcome.quota.eligible)
        && !outcome
            .details
            .windows
            .iter()
            .any(|window| window.exhausted)
}

/// Caller holds the account `.lock`. Proactive pre-launch refresh check (§6.1).
#[allow(clippy::too_many_arguments)]
pub fn prepare_launch(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    policy: &Policy,
    http: &dyn Http,
    ep: &Endpoints,
    now: SystemTime,
    cancel: &Cancel,
) -> Result<(), String> {
    if !policy.refresh_enabled || cancel.is_cancelled() {
        return Ok(());
    }
    let native = native_dir(store, account)?;
    let dir = store
        .account_dir(account)
        .map_err(|_| "Claude account directory is unavailable")?;
    let Some(mut file) = refresh::load(state, account)? else {
        return Err("Claude local usage state is invalid".into());
    };
    let guard_before = refresh_guard(&file);
    if file
        .auth
        .as_ref()
        .is_some_and(|auth| auth.pending_refresh_fp.is_some())
    {
        recover(store, state, account, now)?;
        file = refresh::load(state, account)?.ok_or("Claude local usage state is invalid")?;
    }
    let disk = Credentials::read(&native)?;
    if reconcile_auth(&mut file, disk.as_ref(), None, now, true) {
        refresh::save(state, account, &file)?;
    }
    if let Some(guard) = refresh_guard(&file)
        && Some(guard) != guard_before
    {
        return Err("Claude refresh has no confirmed successor".into());
    }
    if !disk
        .as_ref()
        .and_then(Credentials::expires)
        .is_some_and(|expires| expires <= now + FRESHEN)
    {
        return Ok(());
    }
    let mut limits =
        ProbeState::direct_from_file(&file, now).map_err(|_| "Claude usage limits are invalid")?;
    if limits.rate_limit_until(now).is_some() {
        return Ok(());
    }
    let refresh = Refresh {
        native: &native,
        account_dir: &dir,
        account,
        state,
        http,
        token_url: &ep.token,
        cancel,
    };
    let started = Instant::now();
    match refresh.run(&mut file, None, now)? {
        Refreshed::Failure(failure) => {
            if failure.kind == ProbeFailureKind::RateLimit {
                limits.set_rate_limit(now + started.elapsed(), &failure);
                store_direct(&mut file, &limits);
                refresh::save(state, account, &file)?;
            }
            Err(match failure.kind {
                ProbeFailureKind::Auth => "Claude refresh token was rejected",
                ProbeFailureKind::RateLimit => "Claude token refresh was rate limited",
                _ => "Claude token refresh failed",
            }
            .into())
        }
        Refreshed::Skipped if has_spent_guard(&file) && refresh_guard(&file) != guard_before => {
            Err("Claude refresh has no confirmed successor".into())
        }
        Refreshed::Access(disk) => {
            limits.sync_access(&file, Some(&disk));
            store_direct(&mut file, &limits);
            refresh::save(state, account, &file)
        }
        Refreshed::Skipped => Ok(()),
    }
}

/// Caller holds the account `.lock`. Startup reconciliation of `pending_refresh_fp` and
/// `.unclaimed-<uuid>.json` stashes (§6.4, §6.6).
pub fn recover(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    now: SystemTime,
) -> Result<(), String> {
    refresh::recover(store, state, account, now)
}

fn refresh_guard(file: &StateV2) -> Option<(AuthStatus, Option<String>, Option<String>)> {
    file.auth
        .as_ref()
        .filter(|_| has_spent_guard(file))
        .map(|auth| {
            (
                auth.status,
                auth.struck_fp.clone(),
                auth.pending_refresh_fp.clone(),
            )
        })
}

fn rate_limit(retry_after: Option<&str>, now: SystemTime) -> ProbeFailure {
    const YEAR: Duration = Duration::from_secs(365 * 86400);
    let retry = retry_after.map(str::trim).and_then(|value| {
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            value.parse::<u64>().ok().map(Duration::from_secs)
        } else {
            let at = httpdate::parse_http_date(value).ok()?;
            at.duration_since(now).ok().filter(|wait| !wait.is_zero())
        }
    });
    let wait = match retry {
        Some(wait) if wait.is_zero() => Duration::from_secs(300),
        Some(wait) if wait <= YEAR => wait + Duration::from_secs(900),
        _ => Duration::from_secs(900),
    };
    ProbeFailure {
        kind: ProbeFailureKind::RateLimit,
        retry_at: Some(now + wait),
    }
}

#[cfg(test)]
mod tests;
