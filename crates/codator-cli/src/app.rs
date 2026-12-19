use crate::cli::{Invocation, USAGE};
use crate::daemon;
use crate::doctor::doctor;
use crate::signals::{Signals, check_cancel};
use crate::status;
use codator_cli::selection::{automatic_candidate, explicit_candidate, profile, validate_profile};
use codator_cli::snapshot;
use codator_cli::status_report::timestamp;
use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::env::current_env;
use codator_core::process::find_native;
use codator_core::quota::{Candidate, ModelFamily, Quota, best_candidate};
use codator_core::state::{AuthStatus, Loaded, StateIo};
use codator_core::status::ProbeOutcome;
use codator_core::store::{AccountEntry, AccountLock, LockError, Store};
use codator_ipc::{Address, REQUEST_TIMEOUT, Reply, Request};
use codator_provider_claude as claude;
use codator_provider_codex as codex;
use std::cell::OnceCell;
use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// How long a launch waits for a busy account: longer than one 20 s native probe, so a status
/// or selection probe that holds the account lock always finishes first.
const LAUNCH_LOCK_WAIT: Duration = Duration::from_secs(30);
const BUSY_RETRY: Duration = Duration::from_millis(250);

fn launch_lock_deadline() -> Instant {
    #[cfg(debug_assertions)]
    if let Some(wait) = std::env::var("CODATOR_TEST_LOCK_WAIT_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Instant::now() + Duration::from_millis(wait);
    }
    Instant::now() + LAUNCH_LOCK_WAIT
}

/// Take an account lock for a launch, waiting up to `deadline` if another operation holds it.
fn lock_for_launch(
    store: &Store,
    provider: Provider,
    name: &str,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<AccountLock, LockError> {
    match store.lock(provider, name) {
        Err(LockError::Busy) if !cancel.is_cancelled() && Instant::now() < deadline => {
            eprintln!("codator: waiting for {provider} account {name} (busy)");
            store.lock_until(provider, name, deadline, cancel)
        }
        result => result,
    }
}

pub fn execute(invocation: Invocation) -> Result<(), String> {
    match invocation {
        Invocation::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        Invocation::Launch {
            provider, ref args, ..
        } if native_info(provider, args) => {
            return exec_native(
                None,
                native_command(provider, &find_native(provider)?, None, args),
                None,
            );
        }
        _ => {}
    }

    let watch = matches!(&invocation, Invocation::Status(options) if options.watch);
    let signals = Signals::listen(watch)?;
    let cancel = &signals.cancel;
    if let Invocation::Doctor(provider) = invocation {
        return doctor(&mut io::stdout(), provider, cancel);
    }
    if let Invocation::SnapshotImport { file, hold } = invocation {
        return snapshot::import(&file, hold, &mut io::stdout().lock(), cancel);
    }
    let store = Store::from_env()?;
    match invocation {
        Invocation::Login {
            provider,
            name,
            args,
        } => login(&store, provider, &name, &args, cancel),
        Invocation::Launch {
            provider,
            name,
            args,
        } => launch(&store, provider, name.as_deref(), &args, cancel),
        Invocation::Status(options) => {
            let stdout = io::stdout();
            let no_color = std::env::var_os("NO_COLOR");
            let term = std::env::var_os("TERM");
            let color =
                crate::table::color_enabled(stdout.as_fd(), no_color.as_deref(), term.as_deref());
            if watch {
                status::watch(
                    &store,
                    options,
                    &mut stdout.lock(),
                    color,
                    stdout.is_terminal(),
                    cancel,
                )
            } else {
                status::run(&store, &options, &mut stdout.lock(), color, cancel)
            }
        }
        Invocation::SnapshotExport => snapshot::export(&store, &mut io::stdout().lock(), cancel),
        Invocation::Daemon { stop } => daemon::manage(&store, stop, cancel),
        Invocation::McpShare => {
            codex::sync_shared_mcp(&store, true, &mut io::stdout(), cancel).map(|_| ())
        }
        Invocation::McpLogin(inv) => {
            codex::login_mcp(&store, &inv, io::stdin().as_fd(), &mut io::stdout(), cancel)
        }
        Invocation::Help | Invocation::Doctor(_) | Invocation::SnapshotImport { .. } => {
            unreachable!()
        }
    }
}

fn native_info(provider: Provider, args: &[OsString]) -> bool {
    matches!(
        (provider, args.first().and_then(|arg| arg.to_str())),
        (_, Some("-h" | "--help" | "--version"))
            | (Provider::Codex, Some("-V"))
            | (Provider::Claude, Some("-v"))
    )
}

fn native_command(
    provider: Provider,
    native: &Path,
    profile: Option<&Path>,
    args: &[OsString],
) -> Command {
    let base = current_env();
    let env = match provider {
        Provider::Codex => codex::env(profile, &base),
        Provider::Claude => claude::env(profile, &base),
    };
    let mut command = Command::new(native);
    if let Some(name) = native.file_name() {
        command.arg0(name);
    }
    command.args(args).env_clear().envs(env);
    command
}

fn exec_native(
    lock: Option<AccountLock>,
    mut command: Command,
    cancel: Option<&Cancel>,
) -> Result<(), String> {
    if let Some(lock) = &lock {
        lock.inherit_on_exec()
            .map_err(|err| format!("prepare account lock: {err}"))?;
    }
    if let Some(cancel) = cancel {
        check_cancel(cancel)?;
    }
    let err = command.exec();
    if err.kind() == io::ErrorKind::NotFound {
        Err("native CLI executable disappeared before launch".into())
    } else {
        Err(format!("launch native CLI: {err}"))
    }
}

fn share_for_session(
    store: &Store,
    provider: Provider,
    args: &[OsString],
    cancel: &Cancel,
) -> Result<(), String> {
    let mut out = io::stderr();
    codex::share_config_for_session(store, provider, &mut out, cancel)?;
    if provider == Provider::Codex {
        codex::sync_shared_mcp_for_session(store, args, &mut out, cancel)?;
    }
    check_cancel(cancel)
}

fn login(
    store: &Store,
    provider: Provider,
    name: &str,
    args: &[OsString],
    cancel: &Cancel,
) -> Result<(), String> {
    let native = find_native(provider)?;
    let account = store.ensure_account(provider, name)?;
    share_for_session(store, provider, &[], cancel)?;
    let lock = store.lock(provider, name).map_err(|err| err.to_string())?;
    validate_profile(store, &account)?;
    invalidate_login(&store.state_io(), &account)?;
    let mut login_args: Vec<OsString> = match provider {
        Provider::Codex => vec!["login".into()],
        Provider::Claude => vec!["auth".into(), "login".into()],
    };
    login_args.extend_from_slice(args);
    let mut command = native_command(provider, &native, Some(&account.native_dir), &login_args);
    command.current_dir(&account.native_dir);
    exec_native(Some(lock), command, Some(cancel))
}

fn invalidate_login(state_io: &dyn StateIo, account: &Account) -> Result<(), String> {
    let err = || format!("cannot safely invalidate {} usage state", account.provider);
    let mut state = match state_io.load(account).map_err(|_| err())? {
        Loaded::Valid(state) => state,
        Loaded::Missing => return Ok(()),
        Loaded::Invalid => return state_io.remove(account).map_err(|_| err()),
    };
    let mut changed = state.probe.take().is_some();
    if let Some(auth) = &mut state.auth
        && auth.status == AuthStatus::AuthExpired
    {
        auth.status = AuthStatus::Ok;
        auth.since = timestamp(SystemTime::now());
        changed = true;
    }
    if changed {
        state_io.store(account, &state).map_err(|_| err())?;
    }
    Ok(())
}

pub(crate) fn probe(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    model: Option<ModelFamily>,
    force: bool,
    cancel: &Cancel,
) -> Result<ProbeOutcome, String> {
    check_cancel(cancel)?;
    let outcome = match account.provider {
        Provider::Codex => codex::probe(store, state, account, force, cancel),
        Provider::Claude => claude::probe(store, state, account, model, force, cancel),
    };
    if outcome.cancelled {
        cancel.cancel();
    }
    check_cancel(cancel)?;
    Ok(outcome)
}

fn launch(
    store: &Store,
    provider: Provider,
    name: Option<&str>,
    args: &[OsString],
    cancel: &Cancel,
) -> Result<(), String> {
    check_cancel(cancel)?;
    let native = find_native(provider)?;
    share_for_session(store, provider, args, cancel)?;
    let accounts = store.accounts(provider)?;
    if accounts.is_empty() {
        return Err(format!(
            "no {provider} accounts enrolled; run codator login {provider} NAME"
        ));
    }

    let deadline = launch_lock_deadline();
    let runtime = OnceCell::new();
    let default_model = || *runtime.get_or_init(|| claude::runtime_default(&native, cancel));
    let mut reconcile = None;
    if let Ok((address, client)) = daemon::connect(store, true, cancel) {
        let resolved = Some(native.clone());
        let (codex, claude) = match provider {
            Provider::Codex => (resolved, daemon::find(Provider::Claude)),
            Provider::Claude => (daemon::find(Provider::Codex), resolved),
        };
        let models = if provider == Provider::Claude {
            daemon::models(&accounts, |account| {
                claude::launch_model(args, account, &default_model)
            })
        } else {
            Default::default()
        };
        let request = Request::Select {
            provider,
            model: None,
            account: name.map(str::to_owned),
            exclude: Vec::new(),
            natives: daemon::natives(codex, claude),
            models,
        };
        // A busy account is waited for by repeating the whole Select, so every attempt uses
        // fresh eligibility and never a candidate list from before the wait.
        let mut client = Some(client);
        let mut waiting = false;
        loop {
            let Some(next) = client
                .take()
                .or_else(|| daemon::reconnect(&address, cancel).ok())
            else {
                break;
            };
            let refusal = match next.request(&request, REQUEST_TIMEOUT) {
                Ok(Reply::Select { candidates }) => {
                    match take_daemon_selection(
                        store,
                        provider,
                        name.is_some(),
                        candidates,
                        &address,
                        cancel,
                    )? {
                        DaemonSelection::Locked {
                            account,
                            summary,
                            lock,
                        } => {
                            let quota = Quota {
                                known: summary.known,
                                on_credits: summary.on_credits,
                                ..Quota::default()
                            };
                            return exec_selected(
                                store,
                                &native,
                                args,
                                Candidate { account, quota },
                                lock,
                                cancel,
                            );
                        }
                        DaemonSelection::Fallback { lost_prepare } => {
                            reconcile = lost_prepare;
                            break;
                        }
                        DaemonSelection::Busy(refusal) => refusal,
                    }
                }
                Ok(Reply::Error { code, message }) if code == "E_SELECTION" => {
                    if !busy_refusal(&message) {
                        return Err(message);
                    }
                    message
                }
                _ => break,
            };
            if !wait_for_busy(provider, name, deadline, &mut waiting, cancel)? {
                return Err(refusal);
            }
        }
    }
    let state = store.state_io();
    let probe = |account: &Account| {
        let model = if provider == Provider::Claude {
            claude::launch_model(args, account, &default_model)
        } else {
            None
        };
        if reconcile.as_deref() == Some(&account.name)
            && let Some(outcome) = reconcile_prepare(&state, account)
        {
            return Ok(outcome);
        }
        probe(store, &state, account, model, false, cancel)
    };
    let (selected, lock) = if let Some(name) = name {
        select_explicit(store, provider, name, accounts, &probe, deadline, cancel)?
    } else {
        select_best(store, provider, accounts, &probe, deadline, cancel)?
    };
    validate_profile(store, &selected.account)?;
    exec_selected(store, &native, args, selected, lock, cancel)
}

enum DaemonSelection {
    Locked {
        account: Account,
        summary: codator_ipc::QuotaSummary,
        lock: AccountLock,
    },
    Fallback {
        lost_prepare: Option<String>,
    },
    /// Nothing was taken and at least one candidate was busy: the refusal to report if the
    /// account stays busy until the deadline.
    Busy(String),
}

const BUSY: &str = "account is busy";

/// A daemon Select refusal that names a busy account, so a later Select may succeed.
fn busy_refusal(message: &str) -> bool {
    message == BUSY || message.ends_with(": busy)") || message.contains(": busy; ")
}

/// Before the next attempt: false at the deadline, otherwise a cancel-aware pause.
fn wait_for_busy(
    provider: Provider,
    name: Option<&str>,
    deadline: Instant,
    waiting: &mut bool,
    cancel: &Cancel,
) -> Result<bool, String> {
    check_cancel(cancel)?;
    if Instant::now() >= deadline {
        return Ok(false);
    }
    if !*waiting {
        match name {
            Some(name) => eprintln!("codator: waiting for {provider} account {name} (busy)"),
            None => eprintln!("codator: waiting for a busy {provider} account"),
        }
        *waiting = true;
    }
    let until = deadline.min(Instant::now() + BUSY_RETRY);
    while Instant::now() < until && !cancel.is_cancelled() {
        std::thread::sleep(Duration::from_millis(50).min(until - Instant::now()));
    }
    check_cancel(cancel)?;
    Ok(true)
}

/// Take the first candidate whose lock is free, in the daemon's order, without waiting.
fn take_daemon_selection(
    store: &Store,
    provider: Provider,
    explicit: bool,
    candidates: Vec<codator_ipc::LaunchCandidate>,
    address: &Address,
    cancel: &Cancel,
) -> Result<DaemonSelection, String> {
    let mut skipped = Vec::new();
    let mut busy = false;
    for candidate in candidates {
        check_cancel(cancel)?;
        match take_candidate(store, provider, &candidate, address, cancel) {
            Ok(Taken::Locked(account, lock)) => {
                return Ok(DaemonSelection::Locked {
                    account,
                    summary: candidate.quota,
                    lock,
                });
            }
            Ok(Taken::Fallback(lost_prepare)) => {
                return Ok(DaemonSelection::Fallback { lost_prepare });
            }
            // The daemon released the lock after its probe, and a concurrent operation took
            // it; its own PrepareLaunch reports the same.
            Err(reason) if reason == BUSY => {
                busy = true;
                skipped.push(format!("{}: busy", candidate.account));
            }
            Err(reason) if !explicit => skipped.push(format!("{}: {reason}", candidate.account)),
            Err(reason) => return Err(reason),
        }
    }
    let refusal = if explicit {
        BUSY.to_owned()
    } else {
        format!("no eligible {provider} accounts ({})", skipped.join("; "))
    };
    if busy {
        Ok(DaemonSelection::Busy(refusal))
    } else {
        Err(refusal)
    }
}

enum Taken {
    Locked(Account, AccountLock),
    Fallback(Option<String>),
}

fn take_candidate(
    store: &Store,
    provider: Provider,
    candidate: &codator_ipc::LaunchCandidate,
    address: &Address,
    cancel: &Cancel,
) -> Result<Taken, String> {
    let name = &candidate.account;
    let account = profile(store.accounts(provider)?, provider, name)?;
    if candidate.native_dir != account.native_dir {
        return Err("selected profile has an unsafe native directory".into());
    }
    if provider == Provider::Claude {
        match daemon::prepare(address, name, cancel) {
            Ok(Reply::Ok) => {}
            Ok(Reply::Error { code, message }) if code == "E_PREPARE" => {
                return Err(message);
            }
            Err(codator_ipc::Error::LostReply) => return Ok(Taken::Fallback(Some(name.clone()))),
            _ => return Ok(Taken::Fallback(None)),
        }
    }
    let lock = store.lock(provider, name).map_err(|err| err.to_string())?;
    check_cancel(cancel)?;
    validate_profile(store, &account)?;
    Ok(Taken::Locked(account, lock))
}

/// The daemon may have started a refresh before losing the connection. Read its committed
/// outcome under the same account lock that protects any subsequent daemonless probe.
fn reconcile_prepare(state: &dyn StateIo, account: &Account) -> Option<ProbeOutcome> {
    let guarded = match state.load(account) {
        Ok(Loaded::Missing) => false,
        Ok(Loaded::Valid(state)) => state.auth.is_some_and(|auth| {
            auth.pending_refresh_fp.is_some()
                || matches!(auth.status, AuthStatus::AuthDead | AuthStatus::FateUnknown)
        }),
        Ok(Loaded::Invalid) | Err(_) => true,
    };
    guarded.then(|| ProbeOutcome {
        failed: true,
        quota: Quota {
            probe_failure: Some(codator_core::failure::ProbeFailureKind::Auth),
            reason: "cannot verify Claude refresh outcome; run codator status claude".into(),
            ..Quota::default()
        },
        ..ProbeOutcome::default()
    })
}

fn select_explicit(
    store: &Store,
    provider: Provider,
    name: &str,
    accounts: Vec<AccountEntry>,
    probe: &dyn Fn(&Account) -> Result<ProbeOutcome, String>,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<(Candidate, AccountLock), String> {
    let account = profile(accounts, provider, name)?;
    let lock =
        lock_for_launch(store, provider, name, deadline, cancel).map_err(|err| err.to_string())?;
    check_cancel(cancel)?;
    validate_profile(store, &account)?;
    let outcome = probe(&account)?;
    Ok((explicit_candidate(account, outcome)?, lock))
}

enum Attempt {
    Ready(Box<Candidate>, AccountLock),
    Busy,
    Skipped(String),
}

fn attempt(
    store: &Store,
    provider: Provider,
    entry: &AccountEntry,
    probe: &dyn Fn(&Account) -> Result<ProbeOutcome, String>,
) -> Result<Attempt, String> {
    let name = &entry.name;
    let Ok(account) = entry.account.clone() else {
        return Ok(Attempt::Skipped(format!("{name}: unsafe profile")));
    };
    let lock = match store.lock(provider, name) {
        Ok(lock) => lock,
        Err(LockError::Busy) => return Ok(Attempt::Busy),
        Err(LockError::Other(_)) => return Ok(Attempt::Skipped(format!("{name}: lock failed"))),
    };
    if validate_profile(store, &account).is_err() {
        return Ok(Attempt::Skipped(format!("{name}: unsafe profile")));
    }
    let outcome = probe(&account)?;
    Ok(match automatic_candidate(account, outcome) {
        Ok(candidate) => Attempt::Ready(Box::new(candidate), lock),
        Err(reason) => Attempt::Skipped(reason),
    })
}

/// Probes every account once. When none is eligible and some were busy, retries only the busy
/// ones until `deadline`, holding no account lock while it waits.
fn select_best(
    store: &Store,
    provider: Provider,
    accounts: Vec<AccountEntry>,
    probe: &dyn Fn(&Account) -> Result<ProbeOutcome, String>,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<(Candidate, AccountLock), String> {
    let mut skipped = vec![String::new(); accounts.len()];
    let mut pending: Vec<usize> = (0..accounts.len()).collect();
    let mut waiting = false;
    loop {
        let mut candidates = Vec::new();
        let mut locks = Vec::new();
        let mut busy = Vec::new();
        for index in pending {
            check_cancel(cancel)?;
            match attempt(store, provider, &accounts[index], probe)? {
                Attempt::Ready(candidate, lock) => {
                    candidates.push(*candidate);
                    locks.push(lock);
                }
                Attempt::Busy => {
                    skipped[index] = format!("{}: busy", accounts[index].name);
                    busy.push(index);
                }
                Attempt::Skipped(reason) => skipped[index] = reason,
            }
        }
        check_cancel(cancel)?;
        if let Some(winner) = best_candidate(&candidates) {
            let name = winner.account.name.clone();
            return Ok(candidates
                .into_iter()
                .zip(locks)
                .find(|(candidate, _)| candidate.account.name == name)
                .expect("ranked candidate has an account lock"));
        }
        let now = Instant::now();
        if busy.is_empty() || now >= deadline {
            return Err(format!(
                "no eligible {provider} accounts ({})",
                skipped.join("; ")
            ));
        }
        drop(locks);
        if !waiting {
            eprintln!("codator: waiting for a busy {provider} account");
            waiting = true;
        }
        std::thread::sleep(BUSY_RETRY.min(deadline - now));
        pending = busy;
    }
}

fn exec_selected(
    store: &Store,
    native: &Path,
    args: &[OsString],
    selected: Candidate,
    lock: AccountLock,
    cancel: &Cancel,
) -> Result<(), String> {
    let Candidate { account, quota } = selected;
    let provider = account.provider;
    if provider == Provider::Claude {
        if let Err(err) = claude::recover_setup(store, &account, native, cancel)
            && !cancel.is_cancelled()
        {
            eprintln!("codator: Claude setup recovery skipped: {err}");
        }
        check_cancel(cancel)?;
    }
    let mut usage = String::new();
    if !quota.known {
        usage.push_str(" (usage unknown)");
    }
    if quota.on_credits {
        usage.push_str(" (on credits)");
    }
    eprintln!("codator: using {provider} account {}{usage}", account.name);
    if provider == Provider::Claude
        && let Some(expires) = claude::login_expiry(store, &account, cancel)
    {
        let (text, warn) = claude::login_expiry_text(expires, SystemTime::now());
        if warn {
            eprintln!(
                "codator: claude account {} {text}; run: codator login claude {}",
                account.name, account.name
            );
        }
    }

    let codex_args;
    let forwarded = if provider == Provider::Codex {
        codex_args = codex::args(&account.native_dir, args);
        &codex_args
    } else {
        args
    };
    let command = native_command(provider, native, Some(&account.native_dir), forwarded);
    let lock = if credential_mutation(provider, args) {
        Some(lock)
    } else {
        lock.release().map_err(|_| "cannot release session lock")?;
        None
    };
    exec_native(lock, command, Some(cancel))
}

fn credential_mutation(provider: Provider, args: &[OsString]) -> bool {
    for arg in args {
        if arg == "--" && provider == Provider::Codex {
            return false;
        }
        if arg == "login"
            || arg == "logout"
            || (provider == Provider::Claude && arg == "setup-token")
        {
            return true;
        }
    }
    false
}
