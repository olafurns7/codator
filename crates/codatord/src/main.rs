//! The per-store Codator daemon.

mod accounts;
mod listener;

use accounts::Accounts;
use codator_cli::status_report::timestamp;
use codator_core::account::{Provider, valid_label};
use codator_core::cancel::Cancel;
use codator_core::fsutil::open_path_root;
use codator_core::quota::ModelFamily;
use codator_core::store::Store;
use codator_ipc::{
    Address, CONNECT_TIMEOUT, Config, DaemonStatus, Hello, REQUEST_TIMEOUT, Reply, Request,
    RowPresentation, STORE_MISMATCH, TrackedAccount, Wire, try_lock,
};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::net::sockopt::socket_peercred;
use rustix::process::geteuid;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const MAX_CONNECTIONS: usize = 64;
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const TICK: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("codatord: {err}");
            ExitCode::FAILURE
        }
    }
}

// The short-lived launcher lets the CLI reap its child before the CLI execs a long-lived native.
// The serving process starts its own session before opening the store or accepting connections.
fn spawn_session() -> io::Result<()> {
    std::process::Command::new(std::env::current_exe()?)
        .arg("--session")
        .spawn()?;
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("--spawn") => return spawn_session().map_err(Into::into),
        Some("--session") => {
            rustix::process::setsid()?;
        }
        None => {}
        Some(_) => return Err("invalid codatord invocation".into()),
    }
    let started_at = SystemTime::now();
    let activated = listener::activation_socket()?;
    let store = Store::from_env()?;
    let dir = open_path_root(store.root(), false, true)?;
    let Some(_singleton) = try_lock(&dir, ".codatord.lock")? else {
        return Ok(());
    };
    let config: Config = dir
        .read_private_limited("codatord.json", 0o600, codator_ipc::MAX_FRAME)?
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| "invalid codatord.json")?
        .unwrap_or_default();
    if config.claude_refresh.iter().any(|name| !valid_label(name)) {
        return Err("invalid Claude account name in codatord.json".into());
    }
    let address = Address::from_env(store.root())?;
    let cancel = Cancel::new();
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, cancel.flag())?;
    }
    let accounts = Accounts::new(store, config, cancel);
    accounts.recover();
    let listener = listener::Listener::open(&address.socket, activated)?;
    thread::scope(|scope| {
        if accounts.config.poll {
            scope.spawn(|| accounts.poll());
        }
        let mut connections = Vec::<thread::ScopedJoinHandle<'_, ()>>::new();
        let mut last_activity = Instant::now();
        let result = (|| {
            while !accounts.cancel.is_cancelled() {
                connections.retain(|handle| !handle.is_finished());
                if !connections.is_empty() {
                    last_activity = Instant::now();
                } else if idle_expired(
                    listener.activated(),
                    accounts.config.poll,
                    last_activity.elapsed(),
                ) {
                    break;
                }
                if connections.len() == MAX_CONNECTIONS {
                    thread::sleep(TICK);
                    continue;
                }
                if let Some(stream) = accept(&listener.socket)? {
                    last_activity = Instant::now();
                    let (accounts, listener, address) = (&accounts, &listener, &address);
                    connections.push(scope.spawn(move || {
                        handle(stream, accounts, listener, address, started_at);
                    }));
                }
            }
            Ok::<(), io::Error>(())
        })();
        accounts.cancel.cancel();
        result
    })?;
    Ok(())
}

fn idle_expired(socket_activated: bool, polling: bool, idle: Duration) -> bool {
    !socket_activated && !polling && idle >= IDLE_TIMEOUT
}

#[cfg(test)]
#[test]
fn only_spawned_daemons_without_polling_expire_when_idle() {
    assert!(!idle_expired(
        false,
        false,
        IDLE_TIMEOUT - Duration::from_secs(1)
    ));
    assert!(idle_expired(false, false, IDLE_TIMEOUT));
    assert!(!idle_expired(false, true, IDLE_TIMEOUT));
    assert!(!idle_expired(true, false, IDLE_TIMEOUT));
}

fn accept(socket: &UnixListener) -> io::Result<Option<UnixStream>> {
    let tick = TICK.try_into().unwrap();
    match poll(&mut [PollFd::new(socket, PollFlags::IN)], Some(&tick)) {
        Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(None),
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }
    match socket.accept() {
        Ok((stream, _)) => Ok(Some(stream)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(None),
        Err(err) => Err(err),
    }
}

fn handle(
    stream: UnixStream,
    accounts: &Accounts,
    listener: &listener::Listener,
    address: &Address,
    started_at: SystemTime,
) {
    if !socket_peercred(&stream).is_ok_and(|peer| peer.uid == geteuid()) {
        return;
    }
    let Ok(mut wire) = Wire::new(stream, Instant::now() + CONNECT_TIMEOUT, &accounts.cancel) else {
        return;
    };
    let hello = Hello::new(&address.store_root);
    let client = wire.receive::<Hello>();
    if wire.send(&hello).is_err() {
        return;
    }
    if !client.is_ok_and(|client| client == hello) {
        let _ = wire.send(&error(STORE_MISMATCH, STORE_MISMATCH));
        return;
    }
    wire.set_deadline(Instant::now() + REQUEST_TIMEOUT);
    let Ok(request) = wire.receive() else {
        return;
    };
    let stop = matches!(request, Request::Stop);
    let reply = match request {
        Request::Status {
            provider,
            model,
            refresh,
            natives,
            models,
        } => {
            let report = accounts.status(provider, model.as_deref(), refresh, &natives, &models);
            let presentation = report
                .accounts
                .iter()
                .map(|row| RowPresentation {
                    unavailable: row.unavailable.clone(),
                    claude_headroom: row.claude_headroom,
                })
                .collect();
            Reply::Status {
                report,
                presentation,
            }
        }
        Request::Select {
            provider,
            model,
            account,
            exclude,
            natives,
            models,
        } => {
            let model = model.as_deref().and_then(ModelFamily::for_name);
            match accounts.select(
                provider,
                model,
                account.as_deref(),
                &exclude,
                &natives,
                &models,
            ) {
                Ok(candidates) => Reply::Select { candidates },
                Err(err) => error("E_SELECTION", err),
            }
        }
        Request::PrepareLaunch { account } => match accounts.prepare(&account) {
            Ok(()) => Reply::Ok,
            Err(err) => error("E_PREPARE", err),
        },
        Request::DaemonStatus => Reply::DaemonStatus(DaemonStatus {
            pid: std::process::id(),
            started_at: timestamp(started_at),
            store_root: address.store_root.clone(),
            socket_path: address.socket.clone(),
            activation: listener.activation(),
            config: accounts.config.clone(),
            tracked_accounts: Provider::ALL
                .into_iter()
                .flat_map(|provider| {
                    accounts
                        .store
                        .accounts(provider)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|entry| entry.account.is_ok())
                        .map(move |entry| TrackedAccount {
                            provider,
                            account: entry.name,
                        })
                })
                .collect(),
        }),
        Request::Stop => Reply::Ok,
    };
    let _ = wire.send(&reply);
    if stop {
        accounts.cancel.cancel();
    }
}

fn error(code: &str, message: impl Into<String>) -> Reply {
    Reply::Error {
        code: code.into(),
        message: message.into(),
    }
}
