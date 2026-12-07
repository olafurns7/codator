use crate::app::{CLAUDE_RETRY_PREFIX, probe};
use crate::cli::StatusOptions;
use crate::doctor::providers;
use crate::signals::check_cancel;
use crate::table::render_panel;
use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::failure::ProbeFailureKind;
use codator_core::process::find_native;
use codator_core::quota::{ModelFamily, UsageWindow};
use codator_core::state::{AuthStatus, StateIo};
use codator_core::status::{
    AccountDetails, ProbeOutcome, STATUS_SCHEMA_VERSION, StatusAccount, StatusProvider,
    StatusReport, StatusWindow,
};
use codator_core::store::{AccountEntry, LockError, Store};
use codator_provider_claude as claude;
use std::cell::OnceCell;
use std::io::Write;
use std::time::SystemTime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub fn run(
    store: &Store,
    options: StatusOptions,
    out: &mut dyn Write,
    color: bool,
    cancel: &Cancel,
) -> Result<(), String> {
    let mut report = StatusReport {
        schema_version: STATUS_SCHEMA_VERSION,
        generated_at: timestamp(SystemTime::now()),
        evaluated_model: options.model.map(ModelFamily::as_str),
        providers: Vec::new(),
        accounts: Vec::new(),
    };
    let default = OnceCell::new();
    let default_model = || {
        *default.get_or_init(|| {
            find_native(Provider::Claude)
                .ok()
                .and_then(|path| claude::runtime_default(&path, cancel))
        })
    };
    let state = store.state_io();
    let collected = (|| {
        for &provider in providers(options.provider.as_ref()) {
            check_cancel(cancel)?;
            let (summary, accounts) = gather_accounts(store, provider);
            let start = report.accounts.len();
            report.providers.push(summary);
            let rows = accounts.into_iter().try_for_each(|entry| {
                let row = collect_account(
                    store,
                    &state,
                    provider,
                    entry,
                    &options,
                    &default_model,
                    cancel,
                )?;
                report.accounts.push(row);
                Ok::<_, String>(())
            });
            if !options.json {
                let provider = report
                    .providers
                    .last()
                    .expect("provider has a status summary");
                let accounts = &report.accounts[start..];
                if provider.status != "ok" || !accounts.is_empty() {
                    render_panel(out, provider, accounts, color, SystemTime::now())
                        .map_err(|err| err.to_string())?;
                }
            }
            rows?;
        }
        check_cancel(cancel)
    })();
    if options.json {
        serde_json::to_writer_pretty(&mut *out, &report).map_err(|err| err.to_string())?;
        writeln!(out).map_err(|err| err.to_string())?;
    }
    collected
}

fn gather_accounts(store: &Store, provider: Provider) -> (StatusProvider, Vec<AccountEntry>) {
    let (accounts, error) = match store.accounts(provider) {
        Ok(accounts) => (accounts, None),
        Err(err) => (Vec::new(), Some(err)),
    };
    let status = if error.is_some() {
        "unavailable"
    } else if accounts.is_empty() {
        "no_accounts"
    } else {
        "ok"
    };
    (
        StatusProvider {
            provider: provider.as_str(),
            status,
            error,
        },
        accounts,
    )
}

fn collect_account(
    store: &Store,
    state: &dyn StateIo,
    provider: Provider,
    entry: AccountEntry,
    options: &StatusOptions,
    default_model: &dyn Fn() -> Option<ModelFamily>,
    cancel: &Cancel,
) -> Result<StatusAccount, String> {
    check_cancel(cancel)?;
    let explicit_model = options.model.filter(|_| provider == Provider::Claude);
    let mut row = empty_row(provider, entry.name, explicit_model);
    let Ok(account) = entry.account else {
        row.reason = Some("unsafe profile directory".into());
        return Ok(row);
    };
    if provider == Provider::Claude {
        row.login_expires_at = claude::login_expiry(store, &account).map(timestamp);
    }
    let lock = match store.lock(provider, &account.name) {
        Ok(lock) => lock,
        Err(LockError::Busy) => {
            row.state = "busy";
            return Ok(row);
        }
        Err(LockError::Other(_)) => {
            row.reason = Some("cannot lock profile".into());
            return Ok(row);
        }
    };
    if store.native_dir(&account).is_err() {
        row.reason = Some("unsafe profile directory".into());
        return Ok(row);
    }
    let model = if provider == Provider::Claude {
        explicit_model.or_else(|| claude::launch_model(&[], &account, default_model))
    } else {
        None
    };
    let outcome = probe(store, state, &account, model, options.refresh, cancel)?;
    let row = build_row(row, &account, store, outcome, model, SystemTime::now());
    drop(lock);
    Ok(row)
}

pub(crate) fn empty_row(
    provider: Provider,
    name: String,
    model: Option<ModelFamily>,
) -> StatusAccount {
    StatusAccount {
        provider: provider.as_str(),
        account: name,
        email: None,
        org_uuid: None,
        state: "unknown",
        launchable: false,
        evaluated_model: model.map(ModelFamily::as_str),
        headroom_percent: None,
        reason: None,
        available_at: None,
        observed_at: None,
        next_probe_at: None,
        login_expires_at: None,
        auth_status: "unknown",
        reset_credits: 0,
        credits_balance: None,
        on_credits: false,
        windows: Vec::new(),
        last_good_windows: Vec::new(),
        known_exhausted: Vec::new(),
        unavailable: None,
        claude_headroom: None,
    }
}

fn build_row(
    mut row: StatusAccount,
    account: &Account,
    store: &Store,
    outcome: ProbeOutcome,
    model: Option<ModelFamily>,
    now: SystemTime,
) -> StatusAccount {
    let ProbeOutcome {
        quota,
        failed,
        mut details,
        ..
    } = outcome;
    if account.provider == Provider::Claude {
        let identity = claude::identity(store, account);
        row.email = identity.email;
        row.org_uuid = identity.org_uuid;
    } else {
        row.email = nonempty(quota.email.clone());
        row.reset_credits = quota.reset_credits;
        row.credits_balance = nonempty(quota.credits);
        row.on_credits = quota.on_credits;
        if details.windows.is_empty() {
            details.windows = quota.windows.iter().map(codex_window).collect();
        }
    }
    let model = details.model.or(model);
    row.evaluated_model = model.map(ModelFamily::as_str);
    row.auth_status = match details.auth_status {
        Some(AuthStatus::Ok) => "ok",
        Some(AuthStatus::AuthExpired) => "auth_expired",
        _ if quota.probe_failure == Some(ProbeFailureKind::Auth) => "auth_expired",
        _ => "unknown",
    };
    let auth_blocked = matches!(
        details.auth_status,
        Some(AuthStatus::AuthExpired | AuthStatus::AuthDead | AuthStatus::FateUnknown)
    ) || quota.probe_failure == Some(ProbeFailureKind::Auth);
    let exhausted = if auth_blocked || quota.eligible {
        None
    } else {
        exhausted_until(&details, now, model)
    };
    row.launchable = !failed
        && !auth_blocked
        && quota.known
        && quota.subscription
        && quota.eligible
        && quota.probe_failure.is_none();
    (row.state, row.available_at) = if row.launchable {
        ("available", None)
    } else if let Some(at) = exhausted {
        ("exhausted", Some(timestamp(at)))
    } else if auth_blocked || (!failed && quota.known) {
        ("ineligible", None)
    } else {
        ("unknown", None)
    };
    row.reason = if quota.reason.is_empty() && !row.launchable {
        Some(
            if failed {
                "usage check failed"
            } else {
                "usage is unknown"
            }
            .into(),
        )
    } else {
        nonempty(status_reason(quota.reason))
    };
    row.headroom_percent =
        (quota.known && (0.0..=100.0).contains(&quota.headroom)).then_some(quota.headroom);
    row.claude_headroom = quota.claude_headroom;
    row.observed_at = details.observed_at.map(timestamp);
    row.next_probe_at = details.next_probe_at.filter(|at| *at > now).map(timestamp);
    row.windows = details.windows;
    row.last_good_windows = details.last_good_windows;
    row.known_exhausted = details.known_exhausted;
    row.unavailable = details.unavailable;
    row
}

fn codex_window(window: &UsageWindow) -> StatusWindow {
    let used = (0.0..=100.0).contains(&window.used).then_some(window.used);
    StatusWindow {
        label: window.label.clone(),
        used_percent: used,
        remaining_percent: used.map(|used| 100.0 - used),
        exhausted: used == Some(100.0),
        resets_at: window.resets_at.map(timestamp),
        unavailable: used.is_none().then(|| "malformed utilization".into()),
        stale_display: false,
        reset_for_state: window.resets_at,
        claude_scope: String::new(),
    }
}

fn exhausted_until(
    details: &AccountDetails,
    now: SystemTime,
    model: Option<ModelFamily>,
) -> Option<SystemTime> {
    let applies = |scope: &str| {
        let scope = ModelFamily::for_name(&scope.to_ascii_lowercase());
        scope.is_none() || model.is_none() || scope == model
    };
    let windows = details
        .windows
        .iter()
        .filter(|window| window.exhausted && applies(&window.claude_scope))
        .filter_map(|window| {
            window
                .reset_for_state
                .or_else(|| parse_time(window.resets_at.as_deref()?))
        });
    let denials = details
        .known_exhausted
        .iter()
        .filter(|denial| applies(&denial.claude_scope))
        .filter_map(|denial| denial.until_for_state.or_else(|| parse_time(&denial.until)));
    windows.chain(denials).filter(|at| *at > now).max()
}

fn nonempty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn status_reason(mut reason: String) -> String {
    if let Some(start) = reason.rfind(CLAUDE_RETRY_PREFIX) {
        let offset = start + CLAUDE_RETRY_PREFIX.len();
        if let Some(at) = parse_time(&reason[offset..]) {
            reason.replace_range(offset.., &timestamp(at));
        }
    }
    reason
}

pub(crate) fn timestamp(at: SystemTime) -> String {
    OffsetDateTime::from(at)
        .replace_nanosecond(0)
        .expect("whole seconds are valid")
        .format(&Rfc3339)
        .expect("status timestamp is RFC 3339")
}

pub(crate) fn parse_time(value: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok().map(Into::into)
}

pub(crate) fn elapsed(now: SystemTime, then: SystemTime) -> std::time::Duration {
    now.duration_since(then).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use codator_core::status::StatusKnownExhausted;
    use std::time::Duration;

    #[test]
    fn status_reason_truncates_cooldown_without_rewriting_unrelated_text() {
        let raw = format!("{CLAUDE_RETRY_PREFIX}2026-09-25T13:02:41.123456789-02:00");
        assert_eq!(
            status_reason(raw),
            format!("{CLAUDE_RETRY_PREFIX}2026-09-25T15:02:41Z")
        );
        assert_eq!(status_reason("untimed failure".into()), "untimed failure");
    }

    #[test]
    fn available_at_combines_applicable_windows_and_retained_denials() {
        let now = parse_time("2026-09-25T12:00:00Z").unwrap();
        let before = now - Duration::from_secs(60);
        let opus = now + Duration::from_secs(600);
        let fable = now + Duration::from_secs(900);
        let shared = now + Duration::from_secs(10);
        let mut shared_window = codex_window(&UsageWindow {
            label: "session".into(),
            used: 100.0,
            resets_at: Some(shared),
        });
        shared_window.claude_scope = String::new();
        let mut opus_window = codex_window(&UsageWindow {
            label: "opus".into(),
            used: 100.0,
            resets_at: Some(opus),
        });
        opus_window.claude_scope = "Opus".into();
        let mut stale = codex_window(&UsageWindow {
            label: "session".into(),
            used: 100.0,
            resets_at: Some(fable + Duration::from_secs(60)),
        });
        stale.stale_display = true;
        let details = AccountDetails {
            windows: vec![shared_window, opus_window],
            last_good_windows: vec![stale],
            known_exhausted: vec![StatusKnownExhausted {
                scope: "Weekly (Fable)".into(),
                until: timestamp(fable),
                observed_at: timestamp(before),
                until_for_state: Some(fable),
                claude_scope: "Fable".into(),
            }],
            ..AccountDetails::default()
        };
        assert_eq!(
            exhausted_until(&details, now, Some(ModelFamily::Opus)),
            Some(opus)
        );
        assert_eq!(
            exhausted_until(&details, now, Some(ModelFamily::Sonnet)),
            Some(shared)
        );
        assert_eq!(exhausted_until(&details, now, None), Some(fable));
        assert_eq!(exhausted_until(&details, fable, None), None);
    }
}
