use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind};
use codator_core::fsutil::Dir;
use codator_core::state::{AuthStatus, Loaded, StateIo, StateV2};
use codator_core::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::locks::{NATIVE_STALE, NativeLock, STORAGE_STALE, legacy_refresh_lock, oauth_lock};
use super::{Http, HttpError, HttpResponse, rate_limit};
use crate::probe_state::{ensure_auth, has_spent_guard};
use crate::setup::native_dir;
use crate::timestamp;
use crate::usage::MAX_FRAME;

const CREDENTIALS: &str = ".credentials.json";
const CREDENTIALS_PREV: &str = ".credentials.json.prev";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const PRIVATE: u32 = 0o600;
const OAUTH: &str = "claudeAiOauth";
const POST_TIMEOUT: Duration = Duration::from_secs(30);
const LOCK_WAIT: Duration = Duration::from_secs(30);
pub(super) const FRESHEN: Duration = Duration::from_secs(600);
const MAX_EXPIRY_MILLIS: u64 = 253_402_300_799_999;

pub(super) struct Credentials {
    bytes: Vec<u8>,
    document: Value,
}

impl Credentials {
    pub(super) fn read(native: &Dir) -> Result<Option<Self>, String> {
        let bytes = native
            .read_private_limited(CREDENTIALS, PRIVATE, MAX_FRAME)
            .map_err(|_| "Claude credentials are unsafe or unreadable")?;
        bytes
            .map(|bytes| {
                let document: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| "Claude credentials are malformed")?;
                if !document.is_object()
                    || (!document[OAUTH].is_null() && !document[OAUTH].is_object())
                {
                    return Err("Claude credentials are malformed".into());
                }
                Ok(Self { bytes, document })
            })
            .transpose()
    }

    fn oauth(&self) -> &Value {
        &self.document[OAUTH]
    }

    pub(super) fn access(&self) -> Option<&str> {
        token(&self.oauth()["accessToken"])
    }

    fn refresh(&self) -> Option<&str> {
        token(&self.oauth()["refreshToken"])
    }

    pub(super) fn has_live_access(&self, now: SystemTime) -> bool {
        self.access().is_some() && self.expires().is_some_and(|at| at > now)
    }

    pub(super) fn access_fp(&self) -> Option<String> {
        self.access().map(fingerprint)
    }

    pub(super) fn refresh_fp(&self) -> Option<String> {
        self.refresh().map(fingerprint)
    }

    pub(super) fn expires(&self) -> Option<SystemTime> {
        expiry(self.oauth()["expiresAt"].as_u64()?)
    }

    pub(super) fn subscription(&self) -> Option<&str> {
        self.oauth()["subscriptionType"].as_str()
    }

    fn install(&self, native: &Dir, storage: &NativeLock, fields: &OAuthFields) -> io::Result<()> {
        let mut document = self.document.clone();
        let oauth = document[OAUTH]
            .as_object_mut()
            .ok_or_else(|| io::Error::other("Claude OAuth credentials are missing"))?;
        oauth.insert("accessToken".into(), json!(fields.access_token));
        oauth.insert("expiresAt".into(), json!(fields.expires_at));
        if let Some(refresh) = &fields.refresh_token {
            oauth.insert("refreshToken".into(), json!(refresh));
        }
        if let Some(scopes) = &fields.scopes {
            oauth.insert("scopes".into(), json!(scopes));
        }
        let bytes = serde_json::to_vec(&document)?;
        if bytes.len() > MAX_FRAME {
            return Err(io::Error::other("Claude credentials exceed size limit"));
        }
        let hash = Sha256::digest(&self.bytes);
        if !native
            .read_private_limited(CREDENTIALS, PRIVATE, MAX_FRAME)?
            .is_some_and(|current| Sha256::digest(current) == hash)
        {
            return Err(io::Error::other("Claude credentials changed"));
        }
        if !storage.held() {
            return Err(io::Error::other("Claude credential store lock was lost"));
        }
        native.replace_private(
            CREDENTIALS_PREV,
            ".codator-credentials-prev.tmp",
            &self.bytes,
            PRIVATE,
        )?;
        if !storage.held() {
            return Err(io::Error::other("Claude credential store lock was lost"));
        }
        // Compare the entire original bytes again inside the atomic replacement,
        // which also protects against a write while the backup is being synced.
        native.replace_private_if_unchanged(
            CREDENTIALS,
            ".codator-credentials.tmp",
            Some(&self.bytes),
            &bytes,
            PRIVATE,
        )
    }
}

fn token(raw: &Value) -> Option<&str> {
    raw.as_str().filter(|value| !value.is_empty())
}

fn expiry(millis: u64) -> Option<SystemTime> {
    (millis > 0 && millis <= MAX_EXPIRY_MILLIS).then(|| UNIX_EPOCH + Duration::from_millis(millis))
}

fn fingerprint(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OAuthFields {
    access_token: String,
    expires_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scopes: Option<Vec<String>>,
}

impl OAuthFields {
    fn from_response(response: &Value, now: SystemTime) -> Option<Self> {
        let access_token = token(&response["access_token"])?.into();
        let seconds = response["expires_in"]
            .as_u64()
            .filter(|seconds| *seconds > 0)?;
        let expires_at = u64::try_from(timestamp::unix_millis(now))
            .ok()?
            .checked_add(seconds.checked_mul(1000)?)?;
        expiry(expires_at)?;
        let refresh_token = if response["refresh_token"].is_null() {
            None
        } else {
            Some(token(&response["refresh_token"])?.into())
        };
        let scopes = response["scope"]
            .as_str()
            .map(|scope| scope.split_ascii_whitespace().map(str::to_owned).collect());
        Some(Self {
            access_token,
            expires_at,
            refresh_token,
            scopes,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stash {
    account: String,
    consumed_fp: String,
    oauth_fields: OAuthFields,
    observed_at: String,
}

impl Stash {
    fn publish(self, account_dir: &Dir) -> Result<(), String> {
        let bytes =
            serde_json::to_vec(&self).map_err(|_| "Claude refresh stash could not be encoded")?;
        let name = format!(".unclaimed-{}.json", Uuid::new_v4());
        if bytes.len() > MAX_FRAME {
            return Err("Claude refresh stash exceeds size limit".into());
        }
        account_dir
            .replace_private_if_unchanged(&name, ".codator-unclaimed.tmp", None, &bytes, PRIVATE)
            .map_err(|_| "Claude refresh stash could not be written".into())
    }
}

fn stash_names(account_dir: &Dir) -> Result<Vec<String>, String> {
    let entries =
        fs::read_dir(account_dir.path()).map_err(|_| "Claude account directory is unreadable")?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| "Claude account directory is unreadable")?;
        if let Some(name) = entry.file_name().to_str()
            && let Some(id) = name
                .strip_prefix(".unclaimed-")
                .and_then(|name| name.strip_suffix(".json"))
            && Uuid::parse_str(id).is_ok()
        {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn reconcile_stashes(
    account: &Account,
    account_dir: &Dir,
    native: &Dir,
    cancel: &Cancel,
) -> Result<(Option<Credentials>, Option<String>), String> {
    let names = stash_names(account_dir)?;
    if names.is_empty() {
        return Credentials::read(native).map(|disk| (disk, None));
    }
    let storage =
        storage_lock(native, cancel).map_err(|_| "Claude credential store lock is unavailable")?;
    let mut disk = Credentials::read(native)?;
    let mut adopted = None;
    for name in names {
        let Some(bytes) = account_dir
            .read_private_limited(&name, PRIVATE, MAX_FRAME)
            .map_err(|_| "Claude refresh stash is unsafe or unreadable")?
        else {
            continue;
        };
        let Ok(stash) = serde_json::from_slice::<Stash>(&bytes) else {
            continue; // An incomplete stash never authorizes adoption.
        };
        if stash.account != account.name
            || stash.oauth_fields.access_token.is_empty()
            || expiry(stash.oauth_fields.expires_at).is_none()
            || stash.oauth_fields.refresh_token.as_deref() == Some("")
            || timestamp::parse(&stash.observed_at).is_none()
        {
            continue;
        }
        if let Some(current) = &disk
            && current.refresh_fp().as_ref() == Some(&stash.consumed_fp)
        {
            current
                .install(native, &storage, &stash.oauth_fields)
                .map_err(|_| "Claude refresh stash could not be adopted")?;
            adopted = Some(stash.consumed_fp);
            disk = Credentials::read(native)?;
        }
        account_dir
            .remove(&name)
            .map_err(|_| "Claude refresh stash could not be retired")?;
    }
    Ok((disk, adopted))
}

fn native_locks(
    native: &Dir,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<(NativeLock, NativeLock), String> {
    let oauth = NativeLock::acquire(&oauth_lock(native.path()), NATIVE_STALE, deadline, cancel)
        .map_err(|_| "Claude OAuth refresh lock is unavailable")?;
    // Claude retains this lock to interoperate with earlier native versions.
    let legacy =
        legacy_refresh_lock(native.path()).map_err(|_| "Claude native directory is unavailable")?;
    let credentials = NativeLock::acquire(&legacy, NATIVE_STALE, deadline, cancel)
        .map_err(|_| "Claude credentials lock is unavailable")?;
    // The credentials guard must be dropped first.
    Ok((credentials, oauth))
}

fn storage_lock(native: &Dir, cancel: &Cancel) -> io::Result<NativeLock> {
    NativeLock::acquire(
        &native.path().join(".storage-write.lock"),
        STORAGE_STALE,
        Instant::now() + LOCK_WAIT,
        cancel,
    )
}

fn refresh_locks_held(locks: &(NativeLock, NativeLock)) -> bool {
    locks.0.held() && locks.1.held()
}

/// A same-effective-UID native `claude` CLI with this exact CLAUDE_CONFIG_DIR is treated as
/// owning the login. Helpers that merely inherited the variable (shells, MCP servers, other
/// tools) do not own it. /proc can hide or race exiting processes, so unreadable entries count
/// as unowned. The native lock remains the writer interlock.
pub(super) fn live_owner(native: &Path) -> bool {
    let Ok(processes) = fs::read_dir("/proc") else {
        return false;
    };
    let uid = rustix::process::geteuid().as_raw();
    let ours = std::process::id();
    processes.flatten().any(|entry| {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            return false;
        };
        if pid == ours
            || !entry.metadata().is_ok_and(|meta| meta.uid() == uid)
            || !native_cli(&entry.path())
        {
            return false;
        }
        fs::read(entry.path().join("environ")).is_ok_and(|env| {
            env.split(|byte| *byte == 0).any(|var| {
                var.strip_prefix(b"CLAUDE_CONFIG_DIR=") == Some(native.as_os_str().as_bytes())
            })
        })
    })
}

/// The process runs the native Claude CLI: its command name (set from the executed file, or
/// by the CLI itself) or its executable's file name is `claude`. A native install's
/// executable is a versioned file, so the command name is the usual match.
fn native_cli(process: &Path) -> bool {
    fs::read(process.join("comm")).is_ok_and(|comm| comm.trim_ascii_end() == b"claude")
        || fs::read_link(process.join("exe"))
            .is_ok_and(|exe| exe.file_name().is_some_and(|name| name == "claude"))
}

pub(super) fn transition(file: &mut StateV2, status: AuthStatus, now: SystemTime) {
    let auth = ensure_auth(file, now);
    if auth.status != status {
        auth.status = status;
        auth.since = timestamp::format(now);
    }
}

pub(super) fn reconcile_auth(
    file: &mut StateV2,
    disk: Option<&Credentials>,
    adopted: Option<&str>,
    now: SystemTime,
    pending_is_uncertain: bool,
) -> bool {
    let Some(auth) = file.auth.as_mut() else {
        return false;
    };
    let previous = auth.clone();
    let refresh = disk.and_then(Credentials::refresh_fp);
    let access = disk.and_then(Credentials::access_fp);
    let same_refresh = |fp: &str| refresh.as_deref() == Some(fp);
    let pending_adopted = adopted.is_some() && adopted == auth.pending_refresh_fp.as_deref();
    if auth
        .pending_refresh_fp
        .as_deref()
        .is_some_and(|fp| pending_adopted || !same_refresh(fp))
    {
        auth.pending_refresh_fp = None;
    }
    let clear = match auth.status {
        AuthStatus::AuthDead => auth
            .struck_fp
            .as_deref()
            .is_some_and(|fp| !same_refresh(fp)),
        AuthStatus::FateUnknown => {
            pending_adopted
                || auth
                    .credential_fp
                    .as_deref()
                    .is_some_and(|fp| !same_refresh(fp))
        }
        AuthStatus::AuthExpired => {
            pending_adopted
                || auth
                    .credential_fp
                    .as_deref()
                    .is_some_and(|fp| !same_refresh(fp))
                || auth
                    .extra
                    .get("rejected_access_fp")
                    .and_then(Value::as_str)
                    .is_some_and(|fp| access.as_deref() != Some(fp))
        }
        AuthStatus::Ok => false,
    };
    if clear {
        auth.status = AuthStatus::Ok;
        auth.since = timestamp::format(now);
        auth.credential_fp = refresh;
        auth.struck_fp = None;
        auth.extra.remove("rejected_access_fp");
    }
    if pending_is_uncertain
        && auth.pending_refresh_fp.is_some()
        && auth.status != AuthStatus::AuthDead
    {
        auth.credential_fp.clone_from(&auth.pending_refresh_fp);
        if auth.status != AuthStatus::FateUnknown {
            auth.status = AuthStatus::FateUnknown;
            auth.since = timestamp::format(now);
        }
    }
    *auth != previous
}

pub(super) fn load(state: &dyn StateIo, account: &Account) -> Result<Option<StateV2>, String> {
    match state.load(account) {
        Ok(Loaded::Missing) => Ok(Some(StateV2::new(Provider::Claude))),
        Ok(Loaded::Valid(file)) => Ok(Some(file)),
        Ok(Loaded::Invalid) => Ok(None),
        Err(_) => Err("Claude local usage state is unsafe or unavailable".into()),
    }
}

pub(super) fn save(state: &dyn StateIo, account: &Account, file: &StateV2) -> Result<(), String> {
    state
        .store(account, file)
        .map_err(|_| "Claude OAuth state could not be written".into())
}

pub(super) fn recover(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    now: SystemTime,
) -> Result<(), String> {
    let Some(mut file) = load(state, account)? else {
        return Ok(());
    };
    let native = native_dir(store, account)?;
    let dir = store
        .account_dir(account)
        .map_err(|_| "Claude account directory is unavailable")?;
    let (disk, adopted) = if stash_names(&dir)?.is_empty() {
        (Credentials::read(&native)?, None)
    } else {
        let cancel = Cancel::new();
        let _locks = native_locks(&native, Instant::now() + LOCK_WAIT, &cancel)?;
        reconcile_stashes(account, &dir, &native, &cancel)?
    };
    if reconcile_auth(&mut file, disk.as_ref(), adopted.as_deref(), now, true) {
        save(state, account, &file)?;
    }
    Ok(())
}

pub(super) struct Refresh<'a> {
    pub(super) native: &'a Dir,
    pub(super) account_dir: &'a Dir,
    pub(super) account: &'a Account,
    pub(super) state: &'a dyn StateIo,
    pub(super) http: &'a dyn Http,
    pub(super) token_url: &'a str,
    pub(super) cancel: &'a Cancel,
}

pub(super) enum Refreshed {
    Access(Credentials),
    Skipped,
    Failure(ProbeFailure),
}

impl Refresh<'_> {
    pub(super) fn run(
        &self,
        file: &mut StateV2,
        rejected: Option<&str>,
        now: SystemTime,
    ) -> Result<Refreshed, String> {
        if has_spent_guard(file) || self.cancel.is_cancelled() || live_owner(self.native.path()) {
            return Ok(Refreshed::Skipped);
        }
        let started = Instant::now();
        let locks = native_locks(self.native, started + LOCK_WAIT, self.cancel)?;
        let now = now + started.elapsed();
        let (disk, adopted) =
            reconcile_stashes(self.account, self.account_dir, self.native, self.cancel)?;
        if reconcile_auth(file, disk.as_ref(), adopted.as_deref(), now, true) {
            self.save(file)?;
        }
        let Some(disk) = disk.filter(|_| !has_spent_guard(file)) else {
            return Ok(Refreshed::Skipped);
        };
        if token(&disk.oauth()["clientId"]).is_some_and(|client| client != CLIENT_ID) {
            return Ok(Refreshed::Skipped);
        }
        let access = disk.access_fp();
        if access.is_some()
            && access.as_deref() != rejected
            && disk.expires().is_some_and(|at| at > now + FRESHEN)
        {
            return Ok(Refreshed::Access(disk));
        }
        let Some(refresh) = disk.refresh() else {
            return Ok(Refreshed::Skipped);
        };
        if self.cancel.is_cancelled() || live_owner(self.native.path()) {
            return Ok(Refreshed::Skipped);
        }
        let consumed = fingerprint(refresh);
        let previous = file.auth.clone();
        let auth = ensure_auth(file, now);
        auth.credential_fp = Some(consumed.clone());
        auth.pending_refresh_fp = Some(consumed.clone());
        if let Err(error) = self.save(file) {
            file.auth = previous;
            return Err(error);
        }
        if self.cancel.is_cancelled() || !refresh_locks_held(&locks) {
            file.auth = previous;
            self.save(file)?;
            return Ok(Refreshed::Skipped);
        }
        let started = Instant::now();
        let body =
            json!({"grant_type":"refresh_token", "refresh_token":refresh, "client_id":CLIENT_ID});
        let response = self.post(&locks, &body, started + POST_TIMEOUT);
        let completed = now + started.elapsed();
        match response {
            Ok(response) if response.status != 200 && !refresh_locks_held(&locks) => {
                self.uncertain(file, &disk, &consumed, completed)
            }
            Ok(response) => self.handle_response(file, &disk, consumed, &response, completed),
            Err(HttpError::LostAfterSend) => self.uncertain(file, &disk, &consumed, completed),
            Err(HttpError::BeforeSend | HttpError::Timeout | HttpError::Cancelled) => {
                ensure_auth(file, completed).pending_refresh_fp = None;
                self.save(file)?;
                Ok(Refreshed::Failure(ProbeFailure::new(
                    ProbeFailureKind::Transport,
                )))
            }
        }
    }

    fn post(
        &self,
        locks: &(NativeLock, NativeLock),
        body: &Value,
        deadline: Instant,
    ) -> Result<HttpResponse, HttpError> {
        let caller = self.cancel;
        let cancel = Cancel::new();
        if caller.is_cancelled() || !refresh_locks_held(locks) {
            return Err(HttpError::Cancelled);
        }
        thread::scope(|scope| {
            let (done, listener) = mpsc::channel::<()>();
            let in_flight = cancel.clone();
            scope.spawn(move || {
                while listener.recv_timeout(Duration::from_millis(100))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    if caller.is_cancelled() || !refresh_locks_held(locks) {
                        in_flight.cancel();
                        break;
                    }
                }
            });
            let response = self
                .http
                .post_form_json(self.token_url, body, deadline, &cancel);
            drop(done);
            response
        })
    }

    fn save(&self, file: &StateV2) -> Result<(), String> {
        save(self.state, self.account, file)
    }

    fn uncertain(
        &self,
        file: &mut StateV2,
        posted: &Credentials,
        consumed: &str,
        now: SystemTime,
    ) -> Result<Refreshed, String> {
        // Exactly one re-read. Missing or changed credentials retire the pending
        // generation, while an unreadable file leaves the durable guard in place.
        if let Ok(disk) = Credentials::read(self.native)
            && disk.as_ref().and_then(Credentials::refresh_fp).as_deref() != Some(consumed)
        {
            reconcile_auth(file, disk.as_ref(), None, now, false);
            self.save(file)?;
            if let Some(disk) = disk.filter(|disk| {
                disk.access_fp().is_some()
                    && disk.access_fp() != posted.access_fp()
                    && disk.expires().is_some_and(|at| at > now + FRESHEN)
            }) {
                return Ok(Refreshed::Access(disk));
            }
            return Ok(Refreshed::Skipped);
        }
        transition(file, AuthStatus::FateUnknown, now);
        self.save(file)?;
        Ok(Refreshed::Skipped)
    }

    fn handle_response(
        &self,
        file: &mut StateV2,
        disk: &Credentials,
        consumed: String,
        response: &HttpResponse,
        now: SystemTime,
    ) -> Result<Refreshed, String> {
        let body = serde_json::from_slice::<Value>(&response.body).ok();
        if response.status == 200 {
            let Some(fields) = body
                .as_ref()
                .and_then(|body| OAuthFields::from_response(body, now))
            else {
                return self.uncertain(file, disk, &consumed, now);
            };
            // The token may already be spent. Persist a known successor even
            // when the original caller or daemon is shutting down.
            let installed = storage_lock(self.native, &Cancel::new())
                .and_then(|storage| disk.install(self.native, &storage, &fields));
            if installed.is_ok() {
                let current = Credentials::read(self.native)?;
                let auth = ensure_auth(file, now);
                auth.credential_fp = current.as_ref().and_then(Credentials::refresh_fp);
                auth.pending_refresh_fp = None;
                self.save(file)?;
                return Ok(current.map_or(Refreshed::Skipped, Refreshed::Access));
            }
            let stash = Stash {
                account: self.account.name.clone(),
                consumed_fp: consumed.clone(),
                oauth_fields: fields,
                observed_at: timestamp::format(now),
            };
            if stash.publish(self.account_dir).is_err() {
                transition(file, AuthStatus::FateUnknown, now);
                self.save(file)?;
            }
            // The matching durable stash now resolves the pending generation on
            // recovery. A usage retry should wait until the successor is adopted.
            return Ok(Refreshed::Skipped);
        }

        let auth = ensure_auth(file, now);
        auth.pending_refresh_fp = None;
        let failure = if matches!(response.status, 400 | 401)
            && body
                .as_ref()
                .is_some_and(|body| body["error"] == "invalid_grant")
        {
            auth.struck_fp = Some(consumed);
            transition(file, AuthStatus::AuthDead, now);
            ProbeFailure::new(ProbeFailureKind::Auth)
        } else if response.status == 429 {
            rate_limit(response.retry_after.as_deref(), now)
        } else {
            ProbeFailure::new(ProbeFailureKind::Transport)
        };
        self.save(file)?;
        Ok(Refreshed::Failure(failure))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_writer_cannot_take_codators_store_lock() {
        let root = crate::tests::tempdir();
        let (store, account) = crate::tests::account(root.path());
        let native = native_dir(&store, &account).unwrap();
        let lock = storage_lock(&native, &Cancel::new()).unwrap();
        let path = native.path().join(".storage-write.lock");
        assert_eq!(
            fs::create_dir(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(lock);
        fs::create_dir(path).unwrap();
    }
}
