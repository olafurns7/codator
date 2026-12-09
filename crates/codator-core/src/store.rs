//! Account directories, the shared flock, and the v2 state file.

use crate::account::{Account, Provider, valid_label};
use crate::cancel::Cancel;
use crate::fsutil::{Dir, absolute_clean, is_unsafe, open_path_root};
use crate::state::{Loaded, STATE_FILE, STATE_TEMP, StateError, StateIo, StateV2, parse_state};
use rustix::fs::{FlockOperation, OFlags, flock};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

#[derive(Debug)]
pub struct AccountEntry {
    pub name: String,
    pub account: Result<Account, String>,
}

impl Store {
    pub fn from_env() -> Result<Store, String> {
        Self::new(&Self::data_home_from_env()?)
    }

    /// Doctor inspects enrolled accounts without creating a store.
    pub fn open_existing_from_env() -> Result<Store, String> {
        let root = Self::data_home_from_env()?.join("codator");
        let dir = open_path_root(&root, false, true).map_err(|err| err.to_string())?;
        Ok(Self {
            root: dir.path().to_owned(),
        })
    }

    fn data_home_from_env() -> Result<PathBuf, String> {
        Ok(
            match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
                Some(data_home) => {
                    let path = PathBuf::from(data_home);
                    if !path.is_absolute() {
                        return Err("XDG_DATA_HOME must be absolute".into());
                    }
                    path
                }
                None => {
                    let home = std::env::var_os("HOME").map(PathBuf::from);
                    let home = home.filter(|home| home.is_absolute()).ok_or(
                        "HOME must be set to an absolute path when XDG_DATA_HOME is unset",
                    )?;
                    home.join(".local/share")
                }
            },
        )
    }

    pub fn new(data_home: &Path) -> Result<Store, String> {
        let root = absolute_clean(data_home)
            .map_err(|_| "data home must be absolute".to_owned())?
            .join("codator");
        open_path_root(&root, true, true)
            .map_err(|err| format!("secure state directory: {err}"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_account(&self, provider: Provider, name: &str) -> Result<Account, String> {
        let dir = self
            .open_account(provider, name, true)
            .map_err(|err| format!("open account directory: {err}"))?;
        dir.open_sub_dir("native", true)
            .map_err(|err| format!("secure native profile: {err}"))?;
        Ok(self.account(provider, name))
    }

    pub fn accounts(&self, provider: Provider) -> Result<Vec<AccountEntry>, String> {
        let dir = match self.provider_dir(provider, false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("open provider state: {err}")),
        };
        let entries = dir
            .entries()
            .map_err(|err| format!("open provider state: {err}"))?;
        let mut accounts = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| format!("read provider state: {err}"))?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !valid_label(name) {
                continue;
            }
            let account = dir
                .open_sub_dir(name, false)
                .map_err(|err| err.to_string())
                .and_then(|dir| {
                    dir.open_sub_dir("native", false)
                        .map_err(|err| format!("unsafe native profile: {err}"))
                })
                .map(|_| self.account(provider, name));
            accounts.push(AccountEntry {
                name: name.into(),
                account,
            });
        }
        accounts.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(accounts)
    }

    pub fn lock(&self, provider: Provider, name: &str) -> Result<AccountLock, LockError> {
        let dir = self
            .open_account(provider, name, false)
            .map_err(|err| LockError::Other(format!("open account directory: {err}")))?;
        let file = dir
            .open_private_file(".lock", OFlags::CREATE | OFlags::RDWR, 0o600)
            .map_err(|err| LockError::Other(format!("open account lock: {err}")))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(AccountLock(file)),
            Err(Errno::WOULDBLOCK) => Err(LockError::Busy),
            Err(err) => Err(LockError::Other(format!("lock account: {err}"))),
        }
    }

    /// [`Store::lock`], retrying a busy lock every 50 ms until `deadline` or cancellation. A
    /// lock still busy then returns [`LockError::Busy`]; the caller checks cancellation.
    pub fn lock_until(
        &self,
        provider: Provider,
        name: &str,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<AccountLock, LockError> {
        loop {
            match self.lock(provider, name) {
                Err(LockError::Busy) if !cancel.is_cancelled() && Instant::now() < deadline => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(remaining.min(Duration::from_millis(50)));
                }
                result => return result,
            }
        }
    }

    pub fn account_dir(&self, account: &Account) -> io::Result<Dir> {
        self.open_account(account.provider, &account.name, false)
    }

    pub fn native_dir(&self, account: &Account) -> io::Result<Dir> {
        self.account_dir(account)?.open_sub_dir("native", false)
    }

    pub fn lock_store_file(&self, name: &str, cancel: &Cancel) -> Result<AccountLock, String> {
        let dir = open_path_root(&self.root, false, true).map_err(|err| err.to_string())?;
        let file = dir
            .open_private_file(name, OFlags::CREATE | OFlags::RDWR, 0o600)
            .map_err(|err| err.to_string())?;
        loop {
            if cancel.is_cancelled() {
                return Err("operation cancelled".into());
            }
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(AccountLock(file)),
                Err(Errno::WOULDBLOCK) => std::thread::sleep(Duration::from_millis(50)),
                Err(err) => return Err(err.to_string()),
            }
        }
    }

    pub fn state_io(&self) -> FileStateIo {
        FileStateIo {
            store: self.clone(),
        }
    }

    fn account(&self, provider: Provider, name: &str) -> Account {
        let account_dir = self.root.join(provider.as_str()).join(name);
        let native_dir = account_dir.join("native");
        Account {
            provider,
            name: name.into(),
            account_dir,
            native_dir,
        }
    }

    fn provider_dir(&self, provider: Provider, create: bool) -> io::Result<Dir> {
        open_path_root(&self.root, false, true)?.open_sub_dir(provider.as_str(), create)
    }

    fn open_account(&self, provider: Provider, name: &str, create: bool) -> io::Result<Dir> {
        if !valid_label(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid provider or account name",
            ));
        }
        let parent = self.provider_dir(provider, create)?;
        let dir = parent.open_sub_dir(name, create)?;
        // A case-insensitive filesystem can open a directory using a different label.
        for entry in parent.entries()? {
            if entry?.file_name().to_bytes() == name.as_bytes() {
                return Ok(dir);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("account label {name:?} does not match the stored directory name"),
        ))
    }
}

#[derive(Debug)]
pub enum LockError {
    Busy,
    Other(String),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("account is busy"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LockError {}

#[derive(Debug)]
pub struct AccountLock(File);

impl AccountLock {
    pub fn inherit_on_exec(&self) -> io::Result<()> {
        Ok(fcntl_setfd(&self.0, FdFlags::empty())?)
    }

    pub fn release(self) -> io::Result<()> {
        Ok(flock(&self.0, FlockOperation::Unlock)?)
    }
}

/// Closing the file descriptor releases the lock, including when a native process
/// inherits it and exits without calling Codator.
#[derive(Clone, Debug)]
pub struct FileStateIo {
    store: Store,
}

impl FileStateIo {
    fn map_error(&self, account: &Account, error: io::Error) -> StateError {
        if is_unsafe(&error) {
            StateError::Unsafe(
                self.store
                    .root
                    .join(account.provider.as_str())
                    .join(&account.name)
                    .join(STATE_FILE),
            )
        } else {
            StateError::Io(error)
        }
    }

    fn dir(&self, account: &Account) -> Result<Dir, StateError> {
        self.store
            .account_dir(account)
            .map_err(|err| self.map_error(account, err))
    }
}

impl StateIo for FileStateIo {
    fn load(&self, account: &Account) -> Result<Loaded, StateError> {
        let dir = self.dir(account)?;
        let mut file = match dir.open_private_file(STATE_FILE, OFlags::RDONLY, 0o600) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Loaded::Missing),
            Err(err) => return Err(self.map_error(account, err)),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| self.map_error(account, err))?;
        Ok(parse_state(account.provider, &bytes))
    }

    fn store(&self, account: &Account, state: &StateV2) -> Result<(), StateError> {
        let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::from)?;
        self.dir(account)?
            .replace_private(STATE_FILE, STATE_TEMP, &bytes, 0o600)
            .map_err(|err| self.map_error(account, err))
    }

    fn remove(&self, account: &Account) -> Result<(), StateError> {
        let dir = self.dir(account)?;
        if dir
            .check_private_entry(STATE_FILE, 0o600)
            .map_err(|err| self.map_error(account, err))?
        {
            dir.remove(STATE_FILE)
                .map_err(|err| self.map_error(account, err))?;
        }
        Ok(())
    }
}
