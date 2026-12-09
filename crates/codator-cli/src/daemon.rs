use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::env::current_env;
use codator_core::process::find_native;
use codator_core::quota::ModelFamily;
use codator_core::store::{AccountEntry, Store};
use codator_ipc::{
    Address, CONNECT_TIMEOUT, Client, Error, Models, Natives, REQUEST_TIMEOUT, Reply, Request,
};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn manage(store: &Store, stop: bool, cancel: &Cancel) -> Result<(), String> {
    let (_, client) = connect(store, false, cancel)?;
    let request = if stop {
        Request::Stop
    } else {
        Request::DaemonStatus
    };
    match client
        .request(&request, REQUEST_TIMEOUT)
        .map_err(|err| err.to_string())?
    {
        Reply::DaemonStatus(status) if !stop => {
            let json = serde_json::to_string_pretty(&status).map_err(|err| err.to_string())?;
            println!("{json}");
            Ok(())
        }
        Reply::Ok if stop => Ok(()),
        Reply::Error { message, .. } => Err(message),
        _ => Err("invalid codatord reply".into()),
    }
}

pub fn connect(store: &Store, spawn: bool, cancel: &Cancel) -> Result<(Address, Client), String> {
    if std::env::var_os("CODATOR_NO_DAEMON").is_some_and(|value| value == "1") {
        return Err("codatord disabled by CODATOR_NO_DAEMON".into());
    }
    let address = Address::from_env(store.root()).map_err(|err| err.to_string())?;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    match Client::connect(&address, deadline, cancel) {
        Ok(client) => return Ok((address, client)),
        Err(err) if spawn && unavailable(&err) && spawn_allowed() => {}
        Err(err) => return Err(err.to_string()),
    }
    let executable = std::env::current_exe()
        .map_err(|err| err.to_string())?
        .with_file_name("codatord");
    if !executable.is_file() || cancel.is_cancelled() {
        return Err("codatord is unavailable".into());
    }
    let lock = address.try_spawn_lock().map_err(|err| err.to_string())?;
    // Another CLI might have finished spinning up codatord before we acquired the lock.
    match Client::connect(&address, deadline, cancel) {
        Ok(client) => return Ok((address, client)),
        Err(err) if unavailable(&err) => {}
        Err(err) => return Err(err.to_string()),
    }
    if lock.is_some() {
        spawn_daemon(&executable).map_err(|err| err.to_string())?;
    }
    loop {
        match Client::connect(&address, deadline, cancel) {
            Ok(client) => return Ok((address, client)),
            Err(err) if unavailable(&err) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn unavailable(err: &Error) -> bool {
    matches!(err, Error::Connect(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
}

fn spawn_allowed() -> bool {
    if std::env::var_os("CODATOR_NO_SPAWN").is_some() {
        return false;
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        });
    config.is_none_or(|config| {
        matches!(config.join("systemd/user/codatord.socket").symlink_metadata(),
            Err(err) if err.kind() == io::ErrorKind::NotFound)
    })
}

fn spawn_daemon(executable: &Path) -> io::Result<()> {
    let status = Command::new(executable)
        .arg("--spawn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_FDNAMES")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("could not start codatord"))
    }
}

pub fn natives(codex: Option<PathBuf>, claude: Option<PathBuf>) -> Natives {
    let base = current_env();
    let mut base_env = codator_provider_codex::probe_env(Path::new(""), &base);
    base_env.extend(base.into_iter().filter(|(key, _)| key == "USER"));
    Natives {
        codex,
        claude,
        base_env,
    }
}

pub fn models(
    accounts: &[AccountEntry],
    resolve: impl Fn(&Account) -> Option<ModelFamily>,
) -> Models {
    accounts
        .iter()
        .filter_map(|entry| {
            entry.account.as_ref().ok().map(|account| {
                (
                    account.name.clone(),
                    resolve(account).map(|model| model.as_str().into()),
                )
            })
        })
        .collect()
}

/// A new connection to a running daemon, for a request repeated after a busy refusal.
pub fn reconnect(address: &Address, cancel: &Cancel) -> Result<Client, Error> {
    Client::connect(address, Instant::now() + CONNECT_TIMEOUT, cancel)
}

pub fn prepare(address: &Address, account: &str, cancel: &Cancel) -> Result<Reply, Error> {
    Client::connect(address, Instant::now() + CONNECT_TIMEOUT, cancel)?.request(
        &Request::PrepareLaunch {
            account: account.into(),
        },
        REQUEST_TIMEOUT,
    )
}

pub fn find(provider: Provider) -> Option<PathBuf> {
    find_native(provider).ok()
}
