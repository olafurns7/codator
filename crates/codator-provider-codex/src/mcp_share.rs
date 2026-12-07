use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::fsutil::{Dir, open_path_root};
use codator_core::process::{find_native, probe_command};
use codator_core::store::Store;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::rpc::{APP_SERVER, Rpc, RpcError};
use crate::{isolated_env, with_sharing_deadline};

const SHARED_FILE: &str = "codex-mcp-shared.json";
const SHARED_TEMP: &str = ".codex-mcp-shared.tmp";
const SHARED_LOCK: &str = ".codex-mcp-shared.lock";
const CONFIG: &str = "config.toml";
const CONFIG_BACKUP: &str = "config.toml.before-mcp-sharing";
const LIMIT: usize = 2 << 20;
type Servers = BTreeMap<String, Value>;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
struct Profile {
    fingerprint: String,
    servers: Servers,
    store: String,
}

#[derive(Debug, Default, PartialEq, Deserialize, Serialize)]
struct Shared {
    version: u8,
    servers: Servers,
    profiles: BTreeMap<String, Profile>,
}

struct UserConfig {
    profile: Profile,
    version: String,
    bytes: Option<Vec<u8>>,
}

pub(crate) struct ConfigClient<'a> {
    rpc: Rpc,
    config_path: PathBuf,
    deadline: Instant,
    cancel: &'a Cancel,
    next_id: u64,
}

impl<'a> ConfigClient<'a> {
    pub(crate) fn start(
        path: &Path,
        account: &Account,
        deadline: Instant,
        cancel: &'a Cancel,
    ) -> Result<Self, String> {
        let home = &account.native_dir;
        let mut rpc = Rpc::start(
            probe_command(path, &APP_SERVER.map(OsString::from))
                .env_clear()
                .envs(isolated_env(home))
                .current_dir(home),
        )
        .map_err(|_| "cannot start Codex configuration process")?;
        let initialize = (|| {
            let result = rpc.request(
                "initialize",
                1,
                Some(json!({
                    "clientInfo": {"name": "codator-mcp-sharing", "version": "1"},
                    "capabilities": {"experimentalApi": true, "requestAttestation": false},
                })),
                deadline,
                cancel,
            )?;
            if result["codexHome"].as_str().map(std::ffi::OsStr::new) != Some(home.as_os_str()) {
                return Err(RpcError::Malformed);
            }
            rpc.send("initialized", None, None, deadline, cancel)
        })();
        initialize.map_err(|_| "Codex configuration handshake failed; update Codex if needed")?;
        Ok(Self {
            rpc,
            config_path: home.join(CONFIG),
            deadline,
            cancel,
            next_id: 1,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        self.rpc.request(method, self.next_id, Some(params), self.deadline, self.cancel).map_err(|err| {
            if let Some(code) = err.rpc_code() {
                return format!("Codex configuration request failed (RPC {code}); configuration may have changed concurrently");
            }
            match err {
                RpcError::Timeout => "Codex configuration request timed out",
                RpcError::Cancelled => "operation cancelled",
                RpcError::Closed => "Codex configuration process closed before responding",
                RpcError::Malformed => "Codex returned an invalid configuration response",
                _ => "Codex configuration process was unreadable",
            }.into()
        })
    }

    pub(crate) fn user_layer(&mut self) -> Result<(Value, String), String> {
        let result = self.request("config/read", json!({"includeLayers": true}))?;
        let layers = result["layers"]
            .as_array()
            .ok_or("Codex did not return the selected profile's user configuration")?;
        for layer in layers {
            let name = &layer["name"];
            if name["type"] == "user"
                && name["profile"].is_null()
                && name["file"].as_str().map(std::ffi::OsStr::new)
                    == Some(self.config_path.as_os_str())
            {
                let version = layer["version"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .filter(|_| layer["disabledReason"].is_null())
                    .ok_or("Codex user configuration is unavailable for sharing")?;
                return Ok((layer["config"].clone(), version.to_owned()));
            }
        }
        Err("Codex did not return the selected profile's user configuration".into())
    }

    pub(crate) fn batch_write(&mut self, version: &str, edits: Vec<Value>) -> Result<(), String> {
        self.request(
            "config/batchWrite",
            json!({"expectedVersion": version, "edits": edits}),
        )?;
        Ok(())
    }

    fn read_config(&mut self, dir: &Dir) -> Result<UserConfig, String> {
        let (bytes, fingerprint) = read_config_file(dir)?;
        let (layer, version) = self.user_layer()?;
        if read_config_file(dir)?.1 != fingerprint {
            return Err("Codex config changed while being read; retry the command".into());
        }
        #[derive(Default, Deserialize)]
        struct NativeConfig {
            mcp_servers: Option<Servers>,
            mcp_oauth_credentials_store: Option<String>,
        }
        let config: NativeConfig = if layer.is_null() {
            NativeConfig::default()
        } else {
            serde_json::from_value(layer)
                .map_err(|_| "Codex returned an invalid configuration response")?
        };
        Ok(UserConfig {
            profile: Profile {
                fingerprint,
                servers: config.mcp_servers.unwrap_or_default(),
                store: config.mcp_oauth_credentials_store.unwrap_or_default(),
            },
            version,
            bytes,
        })
    }

    fn write_mcp(&mut self, version: &str, servers: &Servers) -> Result<(), String> {
        self.batch_write(version, vec![
            json!({"keyPath": "mcp_servers", "value": servers, "mergeStrategy": "replace"}),
            json!({"keyPath": "mcp_oauth_credentials_store", "value": "keyring", "mergeStrategy": "replace"}),
        ])
    }
}

fn merge_shared(previous: &Shared, current: BTreeMap<String, Profile>) -> Result<Shared, String> {
    let mut servers = previous.servers.clone();
    let mut changes = BTreeMap::new();
    for (name, profile) in &current {
        let old = previous.profiles.get(name);
        let keys: BTreeSet<_> = profile
            .servers
            .keys()
            .chain(old.into_iter().flat_map(|profile| profile.servers.keys()))
            .collect();
        for key in keys {
            let value = profile.servers.get(key);
            let shared = previous.servers.get(key);
            if old.is_some_and(|p| p.servers.get(key) == value) || shared == value {
                continue;
            }
            if let Some((owner, edit)) = changes.get(key)
                && *edit != value
            {
                return Err(format!(
                    "conflicting MCP edits for {key:?} in accounts {owner:?} and {name:?}; align those server entries before retrying"
                ));
            }
            if old.is_none() && shared.is_some() {
                return Err(format!(
                    "new profile {name:?} conflicts with shared MCP server {key:?}; align its server entry before retrying"
                ));
            }
            changes.insert(key.clone(), (name, value));
        }
    }
    for (key, (_, value)) in changes {
        if let Some(value) = value {
            servers.insert(key, value.clone());
        } else {
            servers.remove(&key);
        }
    }
    Ok(Shared {
        version: 1,
        servers,
        profiles: current,
    })
}

fn config_is_link(dir: &Dir) -> bool {
    fs::symlink_metadata(dir.path().join(CONFIG)).is_ok_and(|info| info.is_symlink())
}

fn config_key(dir: &Dir, account: &str) -> String {
    if config_is_link(dir)
        && let Ok(path) = dir.path().join(CONFIG).canonicalize()
        && let Some(path) = path.to_str()
    {
        return path.to_owned();
    }
    account.to_owned()
}

fn read_config_file(dir: &Dir) -> Result<(Option<Vec<u8>>, String), String> {
    let bytes = if config_is_link(dir) {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NONBLOCK.bits() as i32)
            .open(dir.path().join(CONFIG))
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok((None, "missing".into()));
            }
            Err(err) => return Err(err.to_string()),
        };
        if !file.metadata().is_ok_and(|info| info.is_file()) {
            return Err("shared Codex config must be a regular file".into());
        }
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Codex config is too large or unreadable")?;
        if bytes.len() > LIMIT {
            return Err("Codex config is too large or unreadable".into());
        }
        Some(bytes)
    } else {
        dir.read_private_limited(CONFIG, 0o600, LIMIT)
            .map_err(|err| {
                if err.kind() == io::ErrorKind::InvalidData {
                    "Codex config is too large or unreadable"
                } else {
                    "Codex config must be a private regular file"
                }
            })?
    };
    let fingerprint = bytes
        .as_ref()
        .map_or_else(|| "missing".into(), |data| hex_digest(data));
    Ok((bytes, fingerprint))
}

fn hex_digest(data: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        write!(hex, "{byte:02x}").expect("write to string");
    }
    hex
}

fn read_shared(root: &Dir) -> Result<Option<Shared>, String> {
    let Some(bytes) = root
        .read_private_limited(SHARED_FILE, 0o600, LIMIT)
        .map_err(
            |_| "shared MCP state must be a private, readable regular file within the size limit",
        )?
    else {
        return Ok(None);
    };
    let shared: Shared = serde_json::from_slice(&bytes)
        .map_err(|_| "shared MCP state is malformed or from an unsupported version")?;
    if shared.version != 1 {
        return Err("shared MCP state is malformed or from an unsupported version".into());
    }
    Ok(Some(shared))
}

fn write_shared(root: &Dir, shared: &Shared) -> Result<(), String> {
    let json =
        serde_json::to_string_pretty(shared).map_err(|_| "cannot encode shared MCP state")?;
    // Match Go's JSON encoder, including its escapes for HTML and line separators.
    let mut data = String::with_capacity(json.len() + 1);
    for character in json.chars() {
        match character {
            '<' => data.push_str(r"\u003c"),
            '>' => data.push_str(r"\u003e"),
            '&' => data.push_str(r"\u0026"),
            '\u{2028}' => data.push_str(r"\u2028"),
            '\u{2029}' => data.push_str(r"\u2029"),
            other => data.push(other),
        }
    }
    data.push('\n');
    if data.len() > LIMIT {
        return Err("shared MCP state is too large to save".into());
    }
    root.replace_private(SHARED_FILE, SHARED_TEMP, data.as_bytes(), 0o600)
        .map_err(|err| err.to_string())
}

fn backup_config(dir: &Dir, bytes: Option<&[u8]>) -> Result<(), String> {
    let Some(bytes) = bytes else { return Ok(()) };
    let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY;
    match dir.open_private_file(CONFIG_BACKUP, flags, 0o600) {
        Ok(mut file) => {
            if let Err(err) = file.write_all(bytes).and_then(|_| file.sync_all()) {
                let _ = dir.remove(CONFIG_BACKUP);
                return Err(err.to_string());
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            dir.open_private_file(CONFIG_BACKUP, OFlags::RDONLY, 0o600)
                .map_err(|err| err.to_string())?;
            Ok(())
        }
        Err(err) => Err(err.to_string()),
    }
}

fn check_credentials(dir: &Dir, profile: &Profile, account: &str) -> Result<(), String> {
    if profile.store == "keyring" {
        return Ok(());
    }
    match fs::symlink_metadata(dir.path().join(".credentials.json")) {
        Ok(_) => Err(format!(
            "account {account:?} has file-based MCP credentials; configure and sign in with the native keyring before enabling sharing"
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

struct Entry {
    account: Account,
    dir: Dir,
    key: String,
}

pub fn sync_shared_mcp(
    store: &Store,
    enable: bool,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<bool, String> {
    sync_with(store, enable, out, cancel, || find_native(Provider::Codex))
}

fn sync_with(
    store: &Store,
    enable: bool,
    out: &mut dyn Write,
    cancel: &Cancel,
    find: impl Fn() -> Result<PathBuf, String>,
) -> Result<bool, String> {
    let root = open_path_root(store.root(), false, true).map_err(|err| err.to_string())?;
    if !enable {
        match fs::symlink_metadata(root.path().join(SHARED_FILE)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.to_string()),
            Ok(_) => {}
        }
    }
    with_sharing_deadline(cancel, |deadline, cancel| {
        let _lock = store
            .lock_store_file(SHARED_LOCK, cancel)
            .map_err(|err| format!("lock shared MCP configuration: {err}"))?;
        let previous = match read_shared(&root)? {
            Some(shared) => shared,
            None if enable => Shared::default(),
            None => return Ok(false),
        };
        let accounts = store.accounts(Provider::Codex)?;
        if accounts.is_empty() {
            return Err("enroll a Codex account before enabling MCP sharing".into());
        }
        let mut entries = Vec::new();
        let mut clients = BTreeMap::new();
        let mut current = BTreeMap::new();
        let mut dirty = enable;
        for entry in accounts {
            let account = entry.account.map_err(|_| {
                format!(
                    "cannot share MCP settings with unsafe profile {:?}",
                    entry.name
                )
            })?;
            let dir = store.native_dir(&account).map_err(|err| err.to_string())?;
            let key = config_key(&dir, &account.name);
            if !current.contains_key(&key) {
                let (_, fingerprint) = read_config_file(&dir)
                    .map_err(|err| format!("account {:?}: {err}", account.name))?;
                let profile = match previous
                    .profiles
                    .get(&key)
                    .filter(|cached| cached.fingerprint == fingerprint)
                {
                    Some(cached) => {
                        dirty |= cached.store != "keyring" || cached.servers != previous.servers;
                        cached.clone()
                    }
                    None => {
                        dirty = true;
                        let mut client = ConfigClient::start(&find()?, &account, deadline, cancel)?;
                        let config = client.read_config(&dir).map_err(|err| {
                            format!("read MCP config for {:?}: {err}", account.name)
                        })?;
                        clients.insert(account.name.clone(), client);
                        config.profile
                    }
                };
                current.insert(key.clone(), profile);
            }
            entries.push(Entry { account, dir, key });
        }
        if !dirty && current.len() == previous.profiles.len() {
            return Ok(true);
        }
        for entry in &entries {
            check_credentials(&entry.dir, &current[&entry.key], &entry.account.name)?;
        }
        let mut next = merge_shared(&previous, current)?;
        // Commit accepted edits before broadcasting. A subsequent run compares to
        // these per-profile values even if the current broadcast was interrupted.
        write_shared(&root, &next)?;
        let mut synced = BTreeSet::new();
        let mut updated = 0;
        for entry in &entries {
            let account = &entry.account;
            let profile = &next.profiles[&entry.key];
            if !synced.insert(&entry.key)
                || (profile.store == "keyring" && profile.servers == next.servers)
            {
                continue;
            }
            let _guard = store.lock(Provider::Codex, &account.name).map_err(|err| {
                format!("cannot synchronize MCP settings for {:?}: {err}; retry after its guarded operation finishes", account.name)
            })?;
            let sync = (|| {
                use std::collections::btree_map::Entry as ClientEntry;
                let client = match clients.entry(account.name.clone()) {
                    ClientEntry::Occupied(client) => client.into_mut(),
                    ClientEntry::Vacant(slot) => {
                        slot.insert(ConfigClient::start(&find()?, account, deadline, cancel)?)
                    }
                };
                let fresh = client.read_config(&entry.dir)?;
                if fresh.profile.fingerprint != profile.fingerprint {
                    return Err("profile config changed concurrently; retry the command".into());
                }
                check_credentials(&entry.dir, &fresh.profile, &account.name)?;
                backup_config(&entry.dir, fresh.bytes.as_deref())?;
                client.write_mcp(&fresh.version, &next.servers)?;
                let written = client.read_config(&entry.dir)?.profile;
                if written.store != "keyring" || written.servers != next.servers {
                    return Err("native Codex did not retain the shared MCP settings".into());
                }
                Ok(written)
            })();
            let written = sync.map_err(|err: String| {
                format!("synchronize MCP settings for {:?}: {err}", account.name)
            })?;
            next.profiles.insert(entry.key.clone(), written);
            updated += 1;
        }
        write_shared(&root, &next)?;
        if enable || updated > 0 {
            writeln!(
                out,
                "codator: MCP settings and keyring logins shared across {} Codex profiles",
                entries.len()
            )
            .map_err(|err| err.to_string())?;
        }
        Ok(true)
    })
}

pub fn sync_shared_mcp_for_session(
    store: &Store,
    native_args: &[OsString],
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    sync_for_session(native_args, out, cancel, |out| {
        sync_shared_mcp(store, false, out, cancel)
    })
}

fn sync_for_session(
    native_args: &[OsString],
    out: &mut dyn Write,
    cancel: &Cancel,
    sync: impl FnOnce(&mut dyn Write) -> Result<bool, String>,
) -> Result<(), String> {
    if let Err(err) = sync(out) {
        if cancel.is_cancelled() {
            return Err("operation cancelled".into());
        }
        if native_args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "mcp")
        {
            return Err(err);
        }
        let _ = writeln!(
            out,
            "codator: warning: MCP settings were not shared ({err}); continuing with each profile's existing MCP settings"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/mcp_share.rs"]
mod tests;
