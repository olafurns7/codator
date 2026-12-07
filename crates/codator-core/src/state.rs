//! `state-v2.json` types and the state I/O seam (provider contract v2 §4).
//!
//! Each provider crate owns the shape of its `probe` section and stores it as JSON.
//! Core owns `auth`, which status reports for both providers, and the file format.
//! The file-backed [`StateIo`] lives in the store module (core/CLI worker);
//! [`MemoryStateIo`] is for tests.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::account::{Account, Provider};

pub const STATE_FILE: &str = "state-v2.json";
pub const STATE_TEMP: &str = "state-v2.json.tmp";
pub const SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    Ok,
    AuthExpired,
    AuthDead,
    FateUnknown,
}

impl AuthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthStatus::Ok => "ok",
            AuthStatus::AuthExpired => "auth_expired",
            AuthStatus::AuthDead => "auth_dead",
            AuthStatus::FateUnknown => "fate_unknown",
        }
    }
}

/// RFC 3339 UTC timestamps are stored as strings so unknown precision round-trips.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthState {
    pub status: AuthStatus,
    /// SHA-256 (hex) of the refresh token this decision applies to.
    #[serde(default)]
    pub credential_fp: Option<String>,
    /// SHA-256 (hex) of the refresh token that received `invalid_grant`.
    #[serde(default)]
    pub struck_fp: Option<String>,
    /// SHA-256 (hex) of a refresh token that may have been sent to the token endpoint and has no
    /// persisted successor yet (contract §6.4). Any non-null value is a spent-generation guard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_refresh_fp: Option<String>,
    pub since: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// The whole file. Unknown top-level keys are kept in `extra` and written back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateV2 {
    pub schema_version: u32,
    pub provider: String,
    /// Provider-owned probe section; `None` when never probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthState>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl StateV2 {
    pub fn new(provider: Provider) -> Self {
        StateV2 {
            schema_version: SCHEMA_VERSION,
            provider: provider.as_str().to_owned(),
            probe: None,
            auth: None,
            extra: BTreeMap::new(),
        }
    }
}

/// What a read found.
// One value per read under the account lock; boxing would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    Missing,
    Valid(StateV2),
    /// Unparseable, wrong provider, or unknown `schema_version`. The caller records a
    /// 60-second fail-closed reservation, as for corruption (§4).
    Invalid,
}

#[derive(Debug)]
pub enum StateError {
    /// Symlink, foreign owner, wrong mode, or not a regular file. Never repaired automatically.
    Unsafe(PathBuf),
    Io(std::io::Error),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::Unsafe(path) => write!(f, "unsafe state file {}", path.display()),
            StateError::Io(err) => write!(f, "state file: {err}"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<std::io::Error> for StateError {
    fn from(err: std::io::Error) -> Self {
        StateError::Io(err)
    }
}

/// Reads and atomically replaces an account's `state-v2.json`.
///
/// Callers hold the account `.lock` around `load` → `store` sequences.
pub trait StateIo {
    fn load(&self, account: &Account) -> Result<Loaded, StateError>;
    fn store(&self, account: &Account, state: &StateV2) -> Result<(), StateError>;
    /// Deletes the file if present (login invalidation).
    fn remove(&self, account: &Account) -> Result<(), StateError>;
}

/// Parses file bytes for `account`'s provider (§4 rules). Shared by every `StateIo`.
pub fn parse_state(provider: Provider, bytes: &[u8]) -> Loaded {
    match serde_json::from_slice::<StateV2>(bytes) {
        Ok(state)
            if state.schema_version == SCHEMA_VERSION && state.provider == provider.as_str() =>
        {
            Loaded::Valid(state)
        }
        _ => Loaded::Invalid,
    }
}

/// In-memory `StateIo` for tests. Values are stored as serialized bytes so the
/// round-trip matches the file implementation.
#[derive(Default)]
pub struct MemoryStateIo {
    files: Mutex<HashMap<(Provider, String), Vec<u8>>>,
    /// When set, every `store` fails with this I/O error kind.
    pub fail_store: Mutex<Option<std::io::ErrorKind>>,
}

impl MemoryStateIo {
    pub fn raw(&self, account: &Account) -> Option<Vec<u8>> {
        self.files
            .lock()
            .unwrap()
            .get(&(account.provider, account.name.clone()))
            .cloned()
    }

    pub fn put_raw(&self, account: &Account, bytes: Vec<u8>) {
        self.files
            .lock()
            .unwrap()
            .insert((account.provider, account.name.clone()), bytes);
    }
}

impl StateIo for MemoryStateIo {
    fn load(&self, account: &Account) -> Result<Loaded, StateError> {
        Ok(match self.raw(account) {
            None => Loaded::Missing,
            Some(bytes) => parse_state(account.provider, &bytes),
        })
    }

    fn store(&self, account: &Account, state: &StateV2) -> Result<(), StateError> {
        if let Some(kind) = *self.fail_store.lock().unwrap() {
            return Err(StateError::Io(kind.into()));
        }
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| StateError::Io(e.into()))?;
        self.put_raw(account, bytes);
        Ok(())
    }

    fn remove(&self, account: &Account) -> Result<(), StateError> {
        self.files
            .lock()
            .unwrap()
            .remove(&(account.provider, account.name.clone()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            provider: Provider::Claude,
            name: "work".into(),
            account_dir: PathBuf::from("/s/claude/work"),
            native_dir: PathBuf::from("/s/claude/work/native"),
        }
    }

    #[test]
    fn unknown_keys_round_trip() {
        let raw = br#"{"schema_version":2,"provider":"claude","future":{"x":1},
            "auth":{"status":"auth_dead","struck_fp":"ab","since":"2026-12-07T00:00:00Z","later":true}}"#;
        let Loaded::Valid(state) = parse_state(Provider::Claude, raw) else {
            panic!()
        };
        assert_eq!(state.auth.as_ref().unwrap().status, AuthStatus::AuthDead);
        let io = MemoryStateIo::default();
        io.store(&account(), &state).unwrap();
        let again: Value = serde_json::from_slice(&io.raw(&account()).unwrap()).unwrap();
        assert_eq!(again["future"]["x"], 1);
        assert_eq!(again["auth"]["later"], true);
    }

    #[test]
    fn pending_refresh_fp_is_a_typed_field() {
        let raw = br#"{"schema_version":2,"provider":"claude",
            "auth":{"status":"ok","pending_refresh_fp":"cd","since":"2026-12-07T00:00:00Z"}}"#;
        let Loaded::Valid(state) = parse_state(Provider::Claude, raw) else {
            panic!()
        };
        let auth = state.auth.unwrap();
        assert_eq!(auth.pending_refresh_fp.as_deref(), Some("cd"));
        assert!(!auth.extra.contains_key("pending_refresh_fp"));
    }

    #[test]
    fn invalid_states() {
        assert_eq!(parse_state(Provider::Claude, b"{"), Loaded::Invalid);
        assert_eq!(
            parse_state(
                Provider::Claude,
                br#"{"schema_version":3,"provider":"claude"}"#
            ),
            Loaded::Invalid
        );
        assert_eq!(
            parse_state(
                Provider::Codex,
                br#"{"schema_version":2,"provider":"claude"}"#
            ),
            Loaded::Invalid
        );
        let io = MemoryStateIo::default();
        assert_eq!(io.load(&account()).unwrap(), Loaded::Missing);
    }
}
