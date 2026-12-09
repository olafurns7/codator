use std::ffi::OsString;
use std::time::{Duration, Instant, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::env::current_env;
use codator_core::failure::{ProbeFailureKind, probe_failure_reason};
use codator_core::process::{find_native, probe_command};
use codator_core::quota::{Quota, UsageWindow};
use codator_core::state::{AuthState, AuthStatus, Loaded, StateIo, StateV2};
use codator_core::status::{AccountDetails, ProbeOutcome, StatusWindow};
use codator_core::store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::rpc::{APP_SERVER, Rpc, RpcError, check_deadline};
use crate::usage::{Usage, subscription_plan};
use crate::{probe_env, timestamp};

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const FENCE: Duration = Duration::from_secs(10);
const RESERVATION: Duration = Duration::from_secs(60);

fn probe_args() -> Vec<OsString> {
    [
        "--config",
        r#"model_provider="openai""#,
        "--config",
        r#"openai_base_url="https://chatgpt.com/backend-api/codex""#,
        "--config",
        r#"chatgpt_base_url="https://chatgpt.com/backend-api""#,
    ]
    .into_iter()
    .chain(APP_SERVER.iter().copied())
    .map(OsString::from)
    .collect()
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Identity {
    #[serde(rename = "type")]
    kind: Option<String>,
    email: Option<String>,
    plan_type: Option<String>,
}

fn read_account(
    path: &std::path::Path,
    account: &Account,
    base: &[(std::ffi::OsString, std::ffi::OsString)],
    deadline: Instant,
    cancel: &Cancel,
) -> Result<(Rpc, Value), RpcError> {
    check_deadline(deadline, cancel)?;
    let mut rpc = Rpc::start(
        probe_command(path, &probe_args())
            .env_clear()
            .envs(probe_env(&account.native_dir, base))
            .current_dir(&account.native_dir),
    )
    .map_err(|_| RpcError::Io)?;
    rpc.request(
        "initialize",
        1,
        Some(json!({
            "clientInfo": {"name": "codator", "title": "Codator", "version": "0.1.0"},
            "capabilities": {"experimentalApi": false, "requestAttestation": false},
        })),
        deadline,
        cancel,
    )?;
    rpc.send("initialized", None, Some(json!({})), deadline, cancel)?;
    let result = rpc.request(
        "account/read",
        2,
        Some(json!({"refreshToken": false})),
        deadline,
        cancel,
    )?;
    Ok((rpc, result))
}

fn read_usage(rpc: &mut Rpc, deadline: Instant, cancel: &Cancel) -> Result<Usage, RpcError> {
    rpc.request("account/rateLimits/read", 3, None, deadline, cancel)
        .and_then(|result| Usage::deserialize(result).map_err(|_| RpcError::Malformed))
}

fn probe_native(
    path: &std::path::Path,
    account: &Account,
    base: &[(std::ffi::OsString, std::ffi::OsString)],
    deadline: Instant,
    cancel: &Cancel,
) -> ProbeOutcome {
    let (mut rpc, result) = match read_account(path, account, base, deadline, cancel) {
        Ok(result) => result,
        Err(err) => {
            return failure(
                account,
                Quota::default(),
                err.failure(SystemTime::now()).kind,
                true,
            );
        }
    };
    let Some(identity) = result.get("account") else {
        return failure(
            account,
            Quota::default(),
            ProbeFailureKind::Malformed,
            false,
        );
    };
    if identity.is_null() {
        return failure(account, Quota::default(), ProbeFailureKind::Auth, false);
    }
    let Ok(identity) = Identity::deserialize(identity) else {
        return failure(
            account,
            Quota::default(),
            ProbeFailureKind::Malformed,
            false,
        );
    };
    let mut email = identity.email.unwrap_or_default();
    email.retain(|character| !character.is_control());
    let quota = if identity.kind.as_deref() != Some("chatgpt") {
        Quota {
            email,
            known: true,
            reason: "account is not a ChatGPT subscription".into(),
            ..Quota::default()
        }
    } else if !subscription_plan(identity.plan_type.as_deref().unwrap_or_default()) {
        Quota {
            email,
            reason: unverified_plan(identity.plan_type.as_deref()),
            ..Quota::default()
        }
    } else {
        let usage = read_usage(&mut rpc, deadline, cancel);
        let now = SystemTime::now();
        match usage {
            Ok(usage) => usage.quota(email, now),
            Err(err) => {
                let verified = Quota {
                    email,
                    subscription: true,
                    ..Quota::default()
                };
                let mut outcome = failure(account, verified, err.failure(now).kind, false);
                if outcome.quota.probe_failure != Some(ProbeFailureKind::Auth) {
                    outcome.details.auth_status = Some(AuthStatus::Ok);
                }
                return outcome;
            }
        }
    };
    ProbeOutcome {
        quota,
        details: AccountDetails {
            auth_status: Some(AuthStatus::Ok),
            ..AccountDetails::default()
        },
        ..ProbeOutcome::default()
    }
}

/// Names the plan the account reported, so an operator can tell a lapsed plan from a plan name
/// the allowlist lacks. Only a short `[a-z0-9_]` name is echoed.
fn unverified_plan(plan: Option<&str>) -> String {
    match plan.map(str::trim).filter(|plan| !plan.is_empty()) {
        None => "account plan is not a verified subscription".into(),
        Some(plan)
            if plan.len() <= 32
                && plan.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                }) =>
        {
            format!("account plan \"{plan}\" is not a verified subscription")
        }
        Some(_) => "account plan (unrecognised name) is not a verified subscription".into(),
    }
}

pub struct SnapshotMetrics {
    pub observed_at: SystemTime,
    pub windows: Vec<(f64, Option<SystemTime>)>,
}

/// Read the live ChatGPT identity and optionally its usable window metrics using the isolated
/// app-server. The Phase 1 response provides only an email, with no organization identifier.
/// The caller checks the profile directory and holds the account lock when reading usage.
pub fn snapshot_account(
    account: &Account,
    metrics: bool,
    cancel: &Cancel,
) -> Option<(String, Option<SnapshotMetrics>)> {
    let path = find_native(Provider::Codex).ok()?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let (mut rpc, result) = read_account(&path, account, &current_env(), deadline, cancel).ok()?;
    let identity = Identity::deserialize(result.get("account")?).ok()?;
    if identity.kind.as_deref() != Some("chatgpt") {
        return None;
    }
    let email = identity.email?;
    let observation = if metrics && subscription_plan(identity.plan_type.as_deref().unwrap_or("")) {
        read_usage(&mut rpc, deadline, cancel).ok().map(|usage| {
            let observed_at = SystemTime::now();
            SnapshotMetrics {
                observed_at,
                windows: usage.snapshot_metrics(observed_at),
            }
        })
    } else {
        None
    };
    Some((email, observation))
}

fn failure(
    account: &Account,
    mut quota: Quota,
    kind: ProbeFailureKind,
    failed: bool,
) -> ProbeOutcome {
    quota.probe_failure = Some(kind);
    quota.reason = probe_failure_reason(account, kind);
    let auth_status = if kind == ProbeFailureKind::Auth {
        quota.subscription = false;
        Some(AuthStatus::AuthExpired)
    } else {
        None
    };
    ProbeOutcome {
        quota,
        failed,
        details: AccountDetails {
            auth_status,
            ..AccountDetails::default()
        },
        ..ProbeOutcome::default()
    }
}

fn local_failure(account: &Account, reason: &str) -> ProbeOutcome {
    let mut outcome = failure(account, Quota::default(), ProbeFailureKind::Transport, true);
    outcome.quota.reason = reason.into();
    outcome
}

fn read_time(value: &Value) -> Option<SystemTime> {
    parse_time(value.as_str()?)
}

fn parse_time(value: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok().map(Into::into)
}

fn state_time(at: SystemTime) -> String {
    OffsetDateTime::from(at)
        .format(&Rfc3339)
        .expect("RFC 3339 state time")
}

fn probe_section(state: &mut StateV2) -> &mut Value {
    if !state.probe.as_ref().is_some_and(Value::is_object) {
        state.probe = Some(json!({}));
    }
    state.probe.as_mut().expect("probe section")
}

fn valid_probe(section: &Value, now: SystemTime) -> bool {
    let Some(attempted) = read_time(&section["attempted_at"]) else {
        return false;
    };
    if attempted > now + RESERVATION * 2 {
        return false;
    }
    if let Some(allowances) = section.get("allowance_models")
        && !allowances.as_array().is_some_and(Vec::is_empty)
    {
        return false;
    }
    match section["outcome"].as_str() {
        Some("reserved") => read_time(&section["next_probe_at"]) == Some(attempted + RESERVATION),
        Some("auth") => {
            section["next_probe_at"].is_null()
                || read_time(&section["next_probe_at"]) == Some(attempted + RESERVATION)
        }
        Some("usable") => read_time(&section["observed_at"]).is_some_and(|at| {
            (attempted..=now + RESERVATION * 2).contains(&at)
                && read_time(&section["next_probe_at"]) == Some(at)
        }),
        _ => false,
    }
}

fn set_auth(state: &mut StateV2, status: AuthStatus, now: SystemTime) {
    match &mut state.auth {
        Some(auth) if auth.status == status => {}
        Some(auth) => {
            auth.status = status;
            auth.since = state_time(now);
            auth.credential_fp = None;
            auth.struck_fp = None;
        }
        None => {
            state.auth = Some(AuthState {
                status,
                since: state_time(now),
                credential_fp: None,
                struck_fp: None,
                pending_refresh_fp: None,
                extra: Default::default(),
            });
        }
    }
}

fn record_attempt(state: &mut StateV2, now: SystemTime, auth: bool) {
    let probe = probe_section(state);
    probe["attempted_at"] = state_time(now).into();
    probe["next_probe_at"] = state_time(now + RESERVATION).into();
    probe["observed_at"] = Value::Null;
    probe["allowance_models"] = json!([]);
    probe["subscription"] = false.into();
    probe["outcome"] = if auth { "auth" } else { "reserved" }.into();
}

fn window_details(window: &UsageWindow, known: bool) -> StatusWindow {
    let used = (0.0..=100.0).contains(&window.used).then_some(window.used);
    StatusWindow {
        label: window.label.clone(),
        used_percent: used,
        remaining_percent: used.map(|used| 100.0 - used),
        exhausted: known && used == Some(100.0),
        resets_at: window.resets_at.map(timestamp),
        unavailable: used.is_none().then(|| "malformed utilization".into()),
        stale_display: false,
        reset_for_state: window.resets_at,
        claude_scope: String::new(),
    }
}

/// Caller holds the selected account's lock for the entire probe and state transaction.
/// Resolves native Codex on this process's `PATH` and uses this process's environment.
pub fn probe(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    force: bool,
    cancel: &Cancel,
) -> ProbeOutcome {
    let native = find_native(Provider::Codex).ok();
    probe_with_native(
        store,
        state,
        account,
        force,
        cancel,
        native.as_deref(),
        &current_env(),
    )
}

/// The Phase 1 probe transaction with a caller-resolved native path and caller base environment
/// (`codatord` passes the CLI's values; it never searches its own `PATH`). `None` means no native
/// Codex is known and records a transport failure without searching.
pub fn probe_with_native(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    force: bool,
    cancel: &Cancel,
    native: Option<&std::path::Path>,
    base: &[(std::ffi::OsString, std::ffi::OsString)],
) -> ProbeOutcome {
    probe_with(state, account, force, cancel, SystemTime::now(), || {
        if !store
            .native_dir(account)
            .is_ok_and(|dir| dir.path() == account.native_dir)
        {
            return local_failure(account, "Codex native directory is unsafe or unavailable");
        }
        match native {
            Some(path) => probe_native(path, account, base, Instant::now() + PROBE_TIMEOUT, cancel),
            None => failure(account, Quota::default(), ProbeFailureKind::Transport, true),
        }
    })
}

fn probe_with(
    state: &dyn StateIo,
    account: &Account,
    force: bool,
    cancel: &Cancel,
    now: SystemTime,
    live: impl FnOnce() -> ProbeOutcome,
) -> ProbeOutcome {
    let cancelled = || ProbeOutcome {
        cancelled: true,
        ..ProbeOutcome::default()
    };
    if cancel.is_cancelled() {
        return cancelled();
    }
    let (mut cached, invalid) = match state.load(account) {
        Ok(Loaded::Missing) => (StateV2::new(Provider::Codex), false),
        Ok(Loaded::Valid(state)) => {
            let invalid = state
                .probe
                .as_ref()
                .is_some_and(|section| !valid_probe(section, now));
            (state, invalid)
        }
        Ok(Loaded::Invalid) => (StateV2::new(Provider::Codex), true),
        Err(_) => {
            return local_failure(account, "Codex local probe state is unsafe or unavailable");
        }
    };
    let section = cached.probe.as_ref().unwrap_or(&Value::Null);
    let auth = cached
        .auth
        .as_ref()
        .filter(|auth| auth.status == AuthStatus::AuthExpired);
    let attempted = read_time(&section["attempted_at"])
        .or_else(|| auth.and_then(|auth| parse_time(&auth.since)));
    let auth_required = auth.is_some();
    let auth_failure = || failure(account, Quota::default(), ProbeFailureKind::Auth, false);
    if invalid {
        record_attempt(&mut cached, now, false);
        if state.store(account, &cached).is_err() {
            return local_failure(account, "cannot record Codex probe reservation");
        }
        let mut outcome = local_failure(account, "Codex local probe state is invalid");
        outcome.details.next_probe_at = Some(now + RESERVATION);
        return outcome;
    }
    if section["outcome"] == "reserved"
        && let Some(until) = read_time(&section["next_probe_at"]).filter(|&at| at > now)
    {
        let mut outcome = local_failure(account, "Codex usage probe is reserved");
        outcome.details.next_probe_at = Some(until);
        return outcome;
    }
    if auth_required {
        let fence = attempted.map(|at| at + FENCE);
        if !force || fence.is_some_and(|at| now < at) {
            let mut outcome = auth_failure();
            outcome.details.next_probe_at = fence.filter(|&at| at > now);
            return outcome;
        }
        record_attempt(&mut cached, now, true);
        if state.store(account, &cached).is_err() {
            return local_failure(account, "cannot record Codex auth refresh");
        }
    }
    let mut outcome = live();
    if cancel.is_cancelled() {
        return cancelled();
    }
    let known =
        outcome.quota.subscription && outcome.quota.known && outcome.quota.probe_failure.is_none();
    let auth_rejected = outcome.details.auth_status == Some(AuthStatus::AuthExpired);
    if auth_rejected || auth_required {
        if auth_required && !known && !auth_rejected {
            return auth_failure();
        }
        // Codex keeps no usage cache. This write records an auth rejection or
        // clears the old marker after a validated eligibility/exhaustion result.
        let status = if auth_rejected {
            AuthStatus::AuthExpired
        } else {
            AuthStatus::Ok
        };
        set_auth(&mut cached, status, now);
        let section = probe_section(&mut cached);
        section["attempted_at"] = state_time(now).into();
        if auth_rejected {
            section["outcome"] = "auth".into();
            section["observed_at"] = Value::Null;
            section["next_probe_at"] = Value::Null;
            section["subscription"] = false.into();
        } else {
            let observed = state_time(SystemTime::now().max(now));
            section["outcome"] = "usable".into();
            section["observed_at"] = observed.clone().into();
            section["next_probe_at"] = observed.into();
            section["subscription"] = true.into();
        }
        if state.store(account, &cached).is_err() {
            let mut failure = local_failure(account, "cannot persist Codex login decision");
            failure.details.next_probe_at = auth_required.then_some(now + RESERVATION);
            return failure;
        }
    }
    if known {
        outcome.details.observed_at = Some(SystemTime::now().max(now));
    }
    outcome.details.windows = outcome
        .quota
        .windows
        .iter()
        .map(|window| window_details(window, known))
        .collect();
    outcome
}

#[cfg(test)]
#[path = "tests/probe.rs"]
mod tests;
