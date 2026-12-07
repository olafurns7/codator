use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::store::{LockError, Store};

pub(crate) fn fixture(
    provider: Provider,
    names: &[&str],
) -> (tempfile::TempDir, Store, Vec<Account>) {
    let dir = tempfile::tempdir_in(Path::new("/tmp").canonicalize().unwrap()).unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let store = Store::new(&dir.path().join("data")).unwrap();
    let accounts = names
        .iter()
        .map(|name| store.ensure_account(provider, name).unwrap())
        .collect();
    (dir, store, accounts)
}

pub(crate) fn write(path: &Path, data: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    use std::io::Write;
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(data.as_ref())
        .unwrap();
}

pub(crate) fn executable(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Keep the writable descriptor out of the parallel test process so
    // another test's fork cannot retain it and cause ETXTBSY at exec.
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"set -C; umask 077; printf '%s' "$2" > "$1""#,
            "write-native-fixture",
        ])
        .arg(path)
        .arg(script)
        .status()
        .unwrap();
    assert!(status.success(), "writing executable {}", path.display());
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

pub(crate) fn assert_lock_released(store: &Store, account: &Account) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match store.lock(account.provider, &account.name) {
            Ok(lock) => {
                lock.release().unwrap();
                return;
            }
            // A concurrent fork can retain a copy until it finishes exec.
            Err(LockError::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("could not reacquire {}: {err}", account.name),
        }
    }
}

pub(crate) fn set_mtime(path: &Path, stamp: SystemTime) {
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(stamp))
        .unwrap();
}

pub(crate) fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

pub(crate) fn backups(dir: &Path, item: &str) -> Vec<PathBuf> {
    let prefix = format!("{item}.before-sharing-");
    fs::read_dir(dir)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect()
}

pub(crate) fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match fs::read_to_string(path) {
            Ok(value) if !value.is_empty() => return value,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => panic!("{}: {err}", path.display()),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("fixture did not create {}", path.display())
}

pub(crate) fn assert_stopped(pid: &str) {
    let process = PathBuf::from(format!("/proc/{}/stat", pid.trim()));
    let limit = Instant::now() + Duration::from_secs(2);
    while Instant::now() < limit {
        match fs::read_to_string(&process) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Ok(stat)
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with("Z ")) =>
            {
                return;
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("fixture process {pid} is still running")
}

const CONFIG_EDITOR: &str = r#"#!/bin/sh
exec /usr/bin/python3 - "$@" <<'CODATOR_FIXTURE'
import hashlib, json, os, sys
from pathlib import Path
assert sys.argv[1:] == ["app-server", "--listen", "stdio://"]
with open("/proc/self/fd/3") as rpc:
    config = Path(os.environ["CODEX_HOME"]) / "config.toml"
    assert Path.cwd() == config.parent
    for line in rpc:
        req = json.loads(line)
        method = req["method"]
        if method == "initialized":
            continue
        if method == "initialize":
            result = {"codexHome": str(config.parent)}
        else:
            raw = config.read_bytes() if config.exists() else b""
            version = hashlib.sha256(raw).hexdigest()
            current = json.loads(raw or b"{}")
            if method == "config/read":
                assert req["params"] == {"includeLayers": True}
                result = {"layers": [
                    {"name": {"type": "project"}, "version": "project", "config": {"mcp_servers": {"project-only": {}}}},
                    {"name": {"type": "user", "file": str(config), "profile": "other"}, "version": "wrong", "config": {}},
                    {"name": {"type": "user", "file": str(config)}, "version": version, "config": current}
                ]}
            elif method == "config/batchWrite":
                params = req["params"]
                if params["expectedVersion"] != version or (config.parent / "reject-write").exists():
                    print(json.dumps({"id": req["id"], "error": {"code": -32000, "message": "synthetic credential must not be printed"}}), flush=True)
                    continue
                assert params["edits"]
                for edit in params["edits"]:
                    assert edit["mergeStrategy"] == "replace"
                    current[edit["keyPath"]] = edit["value"]
                config.write_text(json.dumps(current))
                config.chmod(0o600)
                result = {"status": "ok"}
            else:
                raise RuntimeError(method)
        print(json.dumps({"id": req["id"], "result": result}), flush=True)
CODATOR_FIXTURE
"#;

pub(crate) fn config_editor(dir: &Path) -> PathBuf {
    let path = dir.join("bin/codex");
    executable(
        &path,
        &CONFIG_EDITOR.replacen("\nexec ", "\nexec 3<&0\nexec ", 1),
    );
    path
}
