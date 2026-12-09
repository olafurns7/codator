//! Store-scoped Unix socket discovery and the v2 NDJSON protocol.

mod transport;

pub use transport::{CONNECT_TIMEOUT, Client, Error, MAX_FRAME, REQUEST_TIMEOUT, Wire};

use codator_core::account::Provider;
use codator_core::fsutil::{Dir, open_path_root};
use codator_core::quota::ModelFamily;
use codator_core::status::StatusReport;
use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const PROTOCOL_VERSION: u32 = 2;
pub const STORE_MISMATCH: &str = "E_STORE_MISMATCH";

#[cfg(not(target_os = "linux"))]
pub fn unsupported_platform() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "codatord is unsupported on this platform",
    )
}

#[derive(Debug)]
pub struct Address {
    pub store_root: PathBuf,
    pub socket: PathBuf,
    dir: Dir,
    spawn_lock: String,
}

impl Address {
    #[cfg(target_os = "linux")]
    pub fn from_env(store: &Path) -> io::Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        Self::new(store, runtime.as_deref())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn from_env(_: &Path) -> io::Result<Self> {
        Err(unsupported_platform())
    }

    pub fn new(store: &Path, runtime: Option<&Path>) -> io::Result<Self> {
        let store_root = store.canonicalize()?;
        let store = open_path_root(&store_root, false, true)?;
        let dir = match runtime
            .filter(|path| path.is_absolute())
            .and_then(|path| open_path_root(path, false, false).ok())
            .and_then(|parent| parent.open_sub_dir("codator", true).ok())
        {
            Some(dir) => dir,
            None => store.open_sub_dir(".runtime", true)?,
        };
        let hash = Sha256::digest(store_root.as_os_str().as_bytes());
        let suffix: String = hash[..6].iter().map(|byte| format!("{byte:02x}")).collect();
        let prefix = format!("codatord-{suffix}");
        Ok(Self {
            store_root,
            socket: dir.path().join(format!("{prefix}.sock")),
            spawn_lock: format!("{prefix}.spawn.lock"),
            dir,
        })
    }

    pub fn try_spawn_lock(&self) -> io::Result<Option<File>> {
        try_lock(&self.dir, &self.spawn_lock)
    }
}

pub fn try_lock(dir: &Dir, name: &str) -> io::Result<Option<File>> {
    let file = dir.open_private_file(name, OFlags::CREATE | OFlags::RDWR, 0o600)?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub protocol_version: u32,
    pub store_root: PathBuf,
}

impl Hello {
    pub fn new(store_root: &Path) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            store_root: store_root.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Natives {
    pub codex: Option<PathBuf>,
    pub claude: Option<PathBuf>,
    /// Allow-listed probe environment from the caller (including D-Bus discovery).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_env: Vec<(OsString, OsString)>,
}

/// The caller resolves the model separately when it depends on an account's profile.
pub type Models = BTreeMap<String, Option<String>>;

pub fn account_model(models: &Models, name: &str, model: Option<&str>) -> Option<ModelFamily> {
    models
        .get(name)
        .map_or(model, Option::as_deref)
        .and_then(ModelFamily::for_name)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Status {
        #[serde(with = "optional_provider")]
        provider: Option<Provider>,
        model: Option<String>,
        refresh: bool,
        natives: Natives,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        models: Models,
    },
    Select {
        #[serde(with = "provider")]
        provider: Provider,
        model: Option<String>,
        account: Option<String>,
        exclude: Vec<String>,
        natives: Natives,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        models: Models,
    },
    PrepareLaunch {
        account: String,
    },
    DaemonStatus,
    Stop,
    /// The agy panel (COD-12). Only `Read` and `Refresh` may run agy.
    AgyStatus {
        read: AgyRead,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyRead {
    Cached,
    Read,
    Refresh,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Status {
        report: StatusReport,
        presentation: Vec<RowPresentation>,
    },
    Select {
        candidates: Vec<LaunchCandidate>,
    },
    DaemonStatus(DaemonStatus),
    Ok,
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RowPresentation {
    pub unavailable: Option<String>,
    pub claude_headroom: Option<[f64; 3]>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LaunchCandidate {
    pub account: String,
    pub native_dir: PathBuf,
    pub quota: QuotaSummary,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct QuotaSummary {
    pub known: bool,
    pub on_credits: bool,
    pub headroom_percent: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Enables background Claude observations and keeps a self-bound daemon running.
    pub poll: bool,
    pub claude_refresh: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    Spawned,
    SocketActivated,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub started_at: String,
    pub store_root: PathBuf,
    pub socket_path: PathBuf,
    pub activation: Activation,
    pub config: Config,
    pub tracked_accounts: Vec<TrackedAccount>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TrackedAccount {
    #[serde(with = "provider")]
    pub provider: Provider,
    pub account: String,
}

mod provider {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &Provider, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Provider, D::Error> {
        parse(&String::deserialize(deserializer)?)
    }

    pub(super) fn parse<E: Error>(value: &str) -> Result<Provider, E> {
        Provider::parse(value).ok_or_else(|| E::custom("unknown provider"))
    }
}

mod optional_provider {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Provider>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Provider::as_str).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Provider>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .as_deref()
            .map(provider::parse)
            .transpose()
    }
}
