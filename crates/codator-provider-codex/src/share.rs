use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::process::find_native;
use codator_core::store::Store;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::format_description;

use crate::mcp_share::ConfigClient;
use crate::with_sharing_deadline;

const SHARE_LOCK: &str = ".config-share.lock";
const CLAUDE_ITEMS: &[&str] = &[
    "settings.json",
    "CLAUDE.md",
    "keybindings.json",
    "agents",
    "commands",
    "output-styles",
    "routines",
    "rules",
    "skills",
    "themes",
    "workflows",
    "projects",
];
const CODEX_ITEMS: &[&str] = &[
    "config.toml",
    "AGENTS.md",
    "AGENTS.override.md",
    "hooks.json",
    "prompts",
    "rules",
    "skills",
    "themes",
    ".tmp/bundled-marketplaces",
    "plugins/cache/openai-bundled",
    "computer-use",
    "sessions",
    "archived_sessions",
];

pub fn share_config_for_session(
    store: &Store,
    provider: Provider,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    if let Err(err) = share_config(store, provider, out, cancel) {
        if cancel.is_cancelled() {
            return Err("operation cancelled".into());
        }
        let _ = writeln!(
            out,
            "codator: warning: some {provider} configuration is not shared ({err})"
        );
    }
    Ok(())
}

pub fn share_config(
    store: &Store,
    provider: Provider,
    out: &mut dyn Write,
    cancel: &Cancel,
) -> Result<(), String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    share_at(store, provider, &home, out, cancel, || {
        find_native(Provider::Codex)
    })
}

fn share_at(
    store: &Store,
    provider: Provider,
    home: &Path,
    out: &mut dyn Write,
    cancel: &Cancel,
    native: impl Fn() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if !home.is_absolute() {
        return Err("HOME must be an absolute path".into());
    }
    let shared = home.join(format!(".{provider}"));
    with_sharing_deadline(cancel, |deadline, cancel| {
        let _lock = store.lock_store_file(SHARE_LOCK, cancel)?;
        let accounts: Vec<_> = store
            .accounts(provider)?
            .into_iter()
            .filter_map(|entry| entry.account.ok())
            .collect();
        let now = OffsetDateTime::now_utc();
        let stamp = now
            .format(format_description!(
                "[year][month][day]T[hour][minute][second]Z"
            ))
            .expect("UTC backup stamp");
        let items = match provider {
            Provider::Codex => CODEX_ITEMS,
            Provider::Claude => CLAUDE_ITEMS,
        };
        let sharing = Sharing {
            provider,
            accounts: &accounts,
            stamp: &stamp,
            deadline,
            cancel,
            native: &native,
        };
        let mut errors = Vec::new();
        for name in items {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err("configuration sharing timed out or was cancelled".into());
            }
            if let Err(err) = sharing.item(name, &shared.join(name), out) {
                errors.push(format!("{name}: {err}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    })
}

struct Sharing<'a> {
    provider: Provider,
    accounts: &'a [Account],
    stamp: &'a str,
    deadline: Instant,
    cancel: &'a Cancel,
    native: &'a dyn Fn() -> Result<PathBuf, String>,
}

struct ProfileCopy<'a> {
    account: &'a Account,
    path: PathBuf,
    modified: SystemTime,
    dir: bool,
}

impl Sharing<'_> {
    fn item(&self, name: &str, target: &Path, out: &mut dyn Write) -> Result<(), String> {
        let codex_config = self.provider == Provider::Codex && name == "config.toml";
        if codex_config && restricts_codex_login(target) {
            return Err(format!(
                "not shared because {} restricts login and Codex signs out accounts that do not match",
                target.display()
            ));
        }
        let mut copies = Vec::new();
        for account in self.accounts {
            if linked_parent(&account.native_dir, name) {
                continue;
            }
            let path = account.native_dir.join(name);
            let Some(info) = metadata(&path).map_err(|err| err.to_string())? else {
                continue;
            };
            if info.is_symlink()
                || fs::metadata(target).is_ok_and(|shared| same_file(&info, &shared))
                || (codex_config && restricts_codex_login(&path))
            {
                continue;
            }
            copies.push(ProfileCopy {
                account,
                path,
                modified: info.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                dir: info.is_dir(),
            });
        }
        copies.sort_by_key(|copy| std::cmp::Reverse(copy.modified));
        for copy in copies {
            self.share_copy(copy, name, target, codex_config, out)
                .map_err(|err| err.to_string())?;
        }
        if metadata(target).map_err(|err| err.to_string())?.is_some() {
            for account in self.accounts {
                let path = account.native_dir.join(name);
                if !linked_parent(&account.native_dir, name)
                    && metadata(&path).map_err(|err| err.to_string())?.is_none()
                {
                    link_item(target, &path).map_err(|err| err.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn share_copy(
        &self,
        copy: ProfileCopy<'_>,
        name: &str,
        target: &Path,
        codex_config: bool,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        let seed = metadata(target)?.is_none();
        if seed {
            private_dirs(target.parent().expect("sharing item parent"))?;
            if copy.dir {
                DirBuilder::new().mode(0o700).create(target)?;
            }
        }
        let mut backup = copy.path.as_os_str().to_owned();
        backup.push(format!(".before-sharing-{}", self.stamp));
        let backup = PathBuf::from(backup);
        let kept = if copy.dir {
            check_backup(&backup)?;
            share_dir(&copy.path, target, &backup)?
        } else {
            absorb(&copy.path, target)?
        };
        let provider = self.provider;
        let account = &copy.account.name;
        if seed {
            let _ = writeln!(
                out,
                "codator: moved {provider} account {account}'s {name} to {} to share it with every account",
                target.display()
            );
        }
        if !kept {
            return Ok(());
        }
        let merge = if copy.dir {
            None
        } else {
            check_backup(&backup)?;
            if codex_config {
                Some(self.keep_codex_config(copy.account, &copy.path, &backup, target)?)
            } else {
                let merge = name
                    .ends_with(".json")
                    .then(|| merge_json_file(&copy.path, target).map_err(|err| err.to_string()));
                fs::rename(&copy.path, &backup)?;
                merge
            }
        };
        match merge {
            Some(Ok(())) => {
                let _ = writeln!(
                    out,
                    "codator: merged {provider} account {account}'s {name} into {}; its original is saved as {}",
                    target.display(),
                    backup.display()
                );
            }
            result => {
                let note = match result {
                    Some(Err(err)) => format!(" (not merged: {err})"),
                    _ => String::new(),
                };
                let _ = writeln!(
                    out,
                    "codator: {provider} account {account} now uses the shared {}; its differing copy is saved as {}{note}",
                    target.display(),
                    backup.display()
                );
            }
        }
        Ok(())
    }

    fn keep_codex_config(
        &self,
        account: &Account,
        path: &Path,
        backup: &Path,
        target: &Path,
    ) -> io::Result<Result<(), String>> {
        let client = (self.native)().and_then(|native| {
            let mut client = ConfigClient::start(&native, account, self.deadline, self.cancel)?;
            let (own, _) = client.user_layer()?;
            Ok((client, own))
        });
        fs::rename(path, backup)?;
        if let Err(err) = symlink(target, path) {
            if metadata(path)?.is_none() {
                fs::rename(backup, path)?;
            }
            return Err(err);
        }
        Ok(client.and_then(|(mut client, own)| {
            let (shared, version) = client.user_layer()?;
            let own = config_table(own)?;
            let shared = config_table(shared)?;
            let mut edits = Vec::new();
            for (key, value) in own {
                let existing = shared.get(&key).cloned().unwrap_or(Value::Null);
                let merged = merge_missing(existing.clone(), value);
                if merged != existing {
                    edits
                        .push(json!({"keyPath": key, "value": merged, "mergeStrategy": "replace"}));
                }
            }
            if !edits.is_empty() {
                client.batch_write(&version, edits)?;
            }
            Ok(())
        }))
    }
}

fn config_table(value: Value) -> Result<serde_json::Map<String, Value>, String> {
    match value {
        Value::Null => Ok(serde_json::Map::new()),
        Value::Object(table) => Ok(table),
        _ => Err("Codex returned an invalid configuration".into()),
    }
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn private_dirs(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(path)
}

fn link_item(target: &Path, path: &Path) -> io::Result<()> {
    private_dirs(path.parent().expect("sharing item parent"))?;
    symlink(target, path)
}

fn check_backup(backup: &Path) -> io::Result<()> {
    if metadata(backup)?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", backup.display()),
        ));
    }
    Ok(())
}

fn linked_parent(dir: &Path, name: &str) -> bool {
    let path = Path::new(name);
    path.ancestors()
        .skip(1)
        .take_while(|part| !part.as_os_str().is_empty())
        .any(|part| fs::symlink_metadata(dir.join(part)).is_ok_and(|info| info.is_symlink()))
}

fn share_dir(src: &Path, dst: &Path, backup: &Path) -> io::Result<bool> {
    link_missing(src, dst)?;
    fs::rename(src, backup)?;
    // Hard links preserve writes to transcripts while the profile path is swapped.
    let link = symlink(dst, src);
    let kept = absorb(backup, dst);
    link?;
    kept
}

fn link_missing(src: &Path, dst: &Path) -> io::Result<()> {
    if private_dirs(dst).is_err() {
        return Ok(());
    }
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let to = dst.join(entry.file_name());
            if kind.is_dir() {
                link_missing(&entry.path(), &to)?;
            } else if kind.is_file()
                && let Err(err) = fs::hard_link(entry.path(), to)
                && err.kind() == io::ErrorKind::CrossesDevices
            {
                return Err(err);
            }
        }
    }
    Ok(())
}

fn absorb(src: &Path, dst: &Path) -> io::Result<bool> {
    let own = fs::symlink_metadata(src)?;
    if metadata(dst)?.is_none() {
        fs::rename(src, dst)?;
        return Ok(false);
    }
    let Ok(shared) = fs::metadata(dst) else {
        return Ok(true);
    };
    if own.is_file() && shared.is_file() {
        if same_file(&own, &shared)
            || (own.len() == shared.len() && fs::read(src)? == fs::read(dst)?)
        {
            fs::remove_file(src)?;
            return Ok(false);
        }
        merge_memory_index(src, dst)?;
    } else if own.is_dir() && shared.is_dir() {
        let mut kept = false;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            kept |= absorb(&entry.path(), &dst.join(entry.file_name()))?;
        }
        if !kept {
            fs::remove_dir(src)?;
        }
        return Ok(kept);
    }
    Ok(true)
}

fn restricts_codex_login(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|info| info.is_file())
        && fs::read(path).is_ok_and(|data| {
            [
                b"forced_login_method".as_slice(),
                b"forced_chatgpt_workspace_id",
            ]
            .into_iter()
            .any(|key| data.windows(key.len()).any(|part| part == key))
        })
}

fn merge_json_file(own: &Path, target: &Path) -> io::Result<()> {
    let own = serde_json::from_slice(&fs::read(own)?).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "profile file is not plain JSON")
    })?;
    let shared: Value = serde_json::from_slice(&fs::read(target)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "shared file is not plain JSON"))?;
    let merged = merge_missing(shared.clone(), own);
    if merged == shared {
        return Ok(());
    }
    let path = target.canonicalize()?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().expect("shared file parent"))?;
    serde_json::to_writer_pretty(&mut temp, &merged)?;
    temp.write_all(b"\n")?;
    temp.as_file()
        .set_permissions(fs::metadata(&path)?.permissions())?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

fn merge_missing(shared: Value, own: Value) -> Value {
    match (shared, own) {
        (Value::Null, own) => own,
        (Value::Object(mut shared), Value::Object(own)) => {
            for (key, value) in own {
                let entry = shared.entry(key).or_insert(Value::Null);
                *entry = merge_missing(std::mem::take(entry), value);
            }
            shared.into()
        }
        (shared, _) => shared,
    }
}

fn merge_memory_index(src: &Path, dst: &Path) -> io::Result<()> {
    if !src.ends_with("memory/MEMORY.md") {
        return Ok(());
    }
    let own = fs::read(src)?;
    let shared = fs::read(dst)?;
    let mut seen: HashSet<_> = shared.split(|byte| *byte == b'\n').collect();
    let mut append = Vec::new();
    for line in own.split(|byte| *byte == b'\n') {
        if !String::from_utf8_lossy(line).trim().is_empty() && seen.insert(line) {
            append.extend_from_slice(line);
            append.push(b'\n');
        }
    }
    if !append.is_empty() {
        let mut file = OpenOptions::new().append(true).open(dst)?;
        if !shared.is_empty() && !shared.ends_with(b"\n") {
            append.insert(0, b'\n');
        }
        file.write_all(&append)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/share.rs"]
mod tests;
