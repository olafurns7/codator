use crate::app::probe;
use crate::cli::StatusOptions;
use crate::daemon;
use crate::doctor::providers;
use crate::signals::check_cancel;
use crate::table::render_panel;
use codator_cli::status_report::{build_row, empty_row, gather_accounts, new_report, timestamp};
use codator_core::account::Provider;
use codator_core::agy;
use codator_core::cancel::Cancel;
use codator_core::process::find_native;
use codator_core::quota::ModelFamily;
use codator_core::state::StateIo;
use codator_core::status::{STATUS_SCHEMA_VERSION, StatusAccount, StatusReport};
use codator_core::store::{AccountEntry, LockError, Store};
use codator_ipc::{AgyRead, REQUEST_TIMEOUT, Reply, Request};
use codator_provider_claude as claude;
use std::cell::OnceCell;
use std::io::Write;
use std::time::{Duration, Instant, SystemTime};

pub fn watch(
    store: &Store,
    options: StatusOptions,
    out: &mut dyn Write,
    color: bool,
    tty: bool,
    cancel: &Cancel,
) -> Result<(), String> {
    let mut frame = Vec::new();
    while !cancel.is_cancelled() {
        let next = Instant::now() + Duration::from_secs(5);
        frame.clear();
        let result = run(store, &options, &mut frame, color, cancel);
        if cancel.is_cancelled() {
            break;
        }
        result?;
        (|| {
            if tty {
                out.write_all(b"\x1b[2J\x1b[H")?;
            }
            out.write_all(&frame)?;
            out.flush()
        })()
        .map_err(|err: std::io::Error| err.to_string())?;
        while !cancel.is_cancelled() && Instant::now() < next {
            std::thread::sleep(
                next.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
        }
    }
    Ok(())
}

pub fn run(
    store: &Store,
    options: &StatusOptions,
    out: &mut dyn Write,
    color: bool,
    cancel: &Cancel,
) -> Result<(), String> {
    if options.agy {
        return agy_status(store, options, out, color, cancel);
    }
    if let Ok((address, client)) = daemon::connect(store, true, cancel) {
        let codex = daemon::find(Provider::Codex);
        let claude = daemon::find(Provider::Claude);
        let models = if options.provider != Some(Provider::Codex) && options.model.is_none() {
            let runtime = OnceCell::new();
            let default = || {
                *runtime.get_or_init(|| {
                    claude
                        .as_deref()
                        .and_then(|path| claude::runtime_default(path, cancel))
                })
            };
            let accounts = store.accounts(Provider::Claude).unwrap_or_default();
            daemon::models(&accounts, |account| {
                claude::launch_model(&[], account, &default)
            })
        } else {
            Default::default()
        };
        let request = Request::Status {
            provider: options.provider,
            model: options.model.map(|model| model.as_str().into()),
            refresh: options.refresh,
            natives: daemon::natives(codex, claude),
            models,
        };
        if let Ok(Reply::Status {
            mut report,
            presentation,
        }) = client.request(&request, REQUEST_TIMEOUT)
            && report.schema_version == STATUS_SCHEMA_VERSION
            && report.accounts.len() == presentation.len()
        {
            check_cancel(cancel)?;
            if options.json {
                return write_json(out, &report);
            }
            for (row, details) in report.accounts.iter_mut().zip(presentation) {
                row.unavailable = details.unavailable;
                row.claude_headroom = details.claude_headroom;
            }
            for provider in &report.providers {
                let accounts = report
                    .accounts
                    .iter()
                    .filter(|row| row.provider == provider.provider)
                    .cloned()
                    .collect::<Vec<_>>();
                if provider.status != "ok" || !accounts.is_empty() {
                    render_panel(out, provider, &accounts, color, SystemTime::now())
                        .map_err(|err| err.to_string())?;
                }
            }
            // The plain table adds the saved agy panel where agy is designated; never a read.
            if options.provider.is_none()
                && let Ok(client) = daemon::reconnect(&address, cancel)
                && let Some(report) = agy_report(client, AgyRead::Cached)
                && report
                    .providers
                    .iter()
                    .all(|provider| provider.status == "ok")
            {
                render_report(out, &report, color)?;
            }
            return Ok(());
        }
    }
    run_daemonless(store, options, out, color, cancel)
}

/// `status agy`: only codatord answers it; no native lookup, account work or spawn.
fn agy_status(
    store: &Store,
    options: &StatusOptions,
    out: &mut dyn Write,
    color: bool,
    cancel: &Cancel,
) -> Result<(), String> {
    let read = match (options.watch, options.refresh) {
        (true, _) => AgyRead::Cached,
        (_, true) => AgyRead::Refresh,
        _ => AgyRead::Read,
    };
    let report = daemon::connect(store, false, cancel)
        .ok()
        .and_then(|(_, client)| agy_report(client, read))
        .unwrap_or_else(|| {
            let mut report = new_report(None);
            let unavailable = agy::provider("unavailable", Some("codatord unavailable"));
            report.providers.push(unavailable);
            report
        });
    check_cancel(cancel)?;
    if options.json {
        write_json(out, &report)
    } else {
        render_report(out, &report, color)
    }
}

fn agy_report(client: codator_ipc::Client, read: AgyRead) -> Option<StatusReport> {
    match client.request(&Request::AgyStatus { read }, REQUEST_TIMEOUT) {
        Ok(Reply::Status { report, .. }) if report.schema_version == STATUS_SCHEMA_VERSION => {
            Some(report)
        }
        _ => None,
    }
}

fn render_report(out: &mut dyn Write, report: &StatusReport, color: bool) -> Result<(), String> {
    for provider in &report.providers {
        render_panel(out, provider, &report.accounts, color, SystemTime::now())
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn write_json(out: &mut dyn Write, report: &StatusReport) -> Result<(), String> {
    serde_json::to_writer_pretty(&mut *out, report).map_err(|err| err.to_string())?;
    writeln!(out).map_err(|err| err.to_string())
}

fn run_daemonless(
    store: &Store,
    options: &StatusOptions,
    out: &mut dyn Write,
    color: bool,
    cancel: &Cancel,
) -> Result<(), String> {
    let mut report = new_report(options.model);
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
                    options,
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
        write_json(out, &report)?;
    }
    collected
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
    if provider == Provider::Claude && !cfg!(target_os = "macos") {
        row.login_expires_at = claude::login_expiry(store, &account, cancel).map(timestamp);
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
    if provider == Provider::Claude && cfg!(target_os = "macos") {
        row.login_expires_at = claude::login_expiry(store, &account, cancel).map(timestamp);
    }
    let row = build_row(row, &account, store, outcome, model, SystemTime::now());
    drop(lock);
    Ok(row)
}
