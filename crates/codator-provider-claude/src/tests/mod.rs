mod native;
mod state;
mod usage;

use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use codator_core::account::{Account, Provider};
use codator_core::store::{AccountLock, LockError, Store};
use serde_json::{Value, json};

pub(crate) const RESET: &str = "2099-01-01T00:00:00Z";

pub(crate) fn at(value: &str) -> SystemTime {
    crate::timestamp::parse(value).unwrap()
}

pub(crate) fn now() -> SystemTime {
    at("2026-09-12T12:00:00Z")
}

pub(crate) fn rates(rate_limits: Value) -> Value {
    json!({"subscription_type": "max", "rate_limits_available": true, "rate_limits": rate_limits})
}

pub(crate) fn complete(weekly: f64, fable: f64) -> Value {
    rates(json!({
        "five_hour": {"utilization": 0, "resets_at": null},
        "seven_day": {"utilization": weekly, "resets_at": RESET},
        "model_scoped": [{"display_name": "Fable", "utilization": fable, "resets_at": RESET}],
    }))
}

pub(crate) fn tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(Path::new("/tmp").canonicalize().unwrap()).unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

pub(crate) fn account(root: &Path) -> (Store, Account) {
    let store = Store::new(root).unwrap();
    let account = store.ensure_account(Provider::Claude, "work").unwrap();
    (store, account)
}

pub(crate) fn write(path: &Path, contents: impl AsRef<[u8]>, mode: u32) {
    use std::io::Write;
    fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(mode)
        .open(path)
        .unwrap()
        .write_all(contents.as_ref())
        .unwrap();
}

pub(crate) fn executable(path: &Path, script: &str) {
    // Keep the writable descriptor in the helper so a concurrent test's fork
    // cannot inherit it and make exec return ETXTBSY.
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

pub(crate) fn wait_for_account_lock(store: &Store, account: &Account) -> AccountLock {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match store.lock(account.provider, &account.name) {
            Ok(lock) => return lock,
            // A concurrent fork can retain a copy until it finishes exec.
            Err(LockError::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("could not acquire {}: {err}", account.name),
        }
    }
}

pub(crate) fn assert_stopped(pid_file: &Path) {
    let pid: i32 = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        #[cfg(target_os = "linux")]
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(") ")
                .is_some_and(|(_, status)| status.starts_with('Z'))
        {
            return;
        }
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        if rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "probe child {pid:?} is still running"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
