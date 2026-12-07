use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use codator_core::account::Provider;
use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind};
use codator_core::quota::ModelFamily;
use codator_core::store::{LockError, Store};
use serde_json::Value;

use super::{account, assert_stopped, complete, executable, wait_for_account_lock, write};
use crate::native::{NativeProbeError, probe_usage};
use crate::usage::{MAX_FRAME, parse_quota};

const HANDSHAKE: &str = r#"#!/bin/sh
set -eu
[ "$#" -eq 10 ] && [ "$1" = '--print' ] && [ "$2" = '--input-format' ] && [ "$3" = 'stream-json' ]
[ "$4" = '--output-format' ] && [ "$5" = 'stream-json' ] && [ "$6" = '--verbose' ]
[ "$7" = '--safe-mode' ] && [ "$8" = '--no-session-persistence' ] && [ "$9" = '--tools' ]
shift 9
[ -z "$1" ]
[ "$PWD" = "$CLAUDE_CONFIG_DIR" ] && [ "$PWD" = "$CLAUDE_SECURESTORAGE_CONFIG_DIR" ]
[ -z "${ANTHROPIC_API_KEY-}" ] && [ -z "${CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC-}" ]
[ "$DO_NOT_TRACK" = 1 ] && [ "$DISABLE_AUTOUPDATER" = 1 ] && [ "$DISABLE_ERROR_REPORTING" = 1 ]
[ "$DISABLE_BUG_COMMAND" = 1 ] && [ "$DISABLE_TELEMETRY" = 1 ]
printf 'probe\n' >> "$PWD/count"
IFS= read -r line
printf '%s\n' "$line" >> "$PWD/frames"
case "$line" in *'"subtype":"initialize"'*) ;; *) exit 92 ;; esac
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"other"}}'
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"init-1"}}'
IFS= read -r line
printf '%s\n' "$line" >> "$PWD/frames"
case "$line" in *'"subtype":"get_usage"'*) ;; *) exit 93 ;; esac
case "$line" in *'"skip_behaviors":true'*) ;; *) exit 94 ;; esac
"#;

fn fake(path: &Path, body: &str) {
    executable(path, &format!("{HANDSHAKE}\n{body}\n"));
}

const RESPOND: &str = r#"printf '%s' '{"type":"control_response","response":{"subtype":"success","request_id":"usage-1","response":'
/bin/cat "$PWD/payload"
printf '}}\n'
"#;

#[test]
fn handshake_sends_two_controls_and_kills_the_process_group() {
    let dir = crate::tests::tempdir();
    let (_, account) = account(dir.path());
    let native = dir.path().join("claude");
    fake(
        &native,
        &format!(
            r#"/bin/sleep 30 &
printf '%s\n' "$!" > "$PWD/child.pid"
{RESPOND}
if IFS= read -r extra; then printf '%s\n' "$extra" >> "$PWD/frames"; fi
"#
        ),
    );
    write(
        &account.native_dir.join("payload"),
        complete(15.0, 20.0).to_string(),
        0o600,
    );
    let response = probe_usage(&native, &account.native_dir, &Cancel::new()).unwrap();
    let quota = parse_quota(
        &response,
        std::time::SystemTime::now(),
        Some(ModelFamily::Opus),
    )
    .unwrap();
    assert!(quota.eligible);
    assert_eq!(quota.headroom, 85.0);
    let frames = fs::read_to_string(account.native_dir.join("frames")).unwrap();
    let frames: Vec<Value> = frames
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["request_id"], "init-1");
    assert_eq!(frames[1]["request_id"], "usage-1");
    assert!(
        frames
            .iter()
            .all(|frame| frame["type"] == "control_request")
    );
    assert_eq!(frames[1]["request"]["skip_behaviors"], true);
    assert_stopped(&account.native_dir.join("child.pid"));
}

#[test]
fn oversized_frames_and_early_eof_fail_safely() {
    let dir = crate::tests::tempdir();
    let (_, account) = account(dir.path());
    let native = dir.path().join("claude");
    fake(&native, "exit 2");
    let error = probe_usage(&native, &account.native_dir, &Cancel::new()).unwrap_err();
    assert_eq!(
        error,
        NativeProbeError::Failed(ProbeFailure::new(ProbeFailureKind::Transport))
    );
    let oversized = dir.path().join("claude-oversized");
    fake(&oversized, &format!("printf '%0{}d\\n' 0", MAX_FRAME + 1));
    let error = probe_usage(&oversized, &account.native_dir, &Cancel::new()).unwrap_err();
    assert_eq!(
        error,
        NativeProbeError::Failed(ProbeFailure::new(ProbeFailureKind::Malformed))
    );
}

#[test]
fn process_cancellation_kills_usage_child_without_waiting_for_timeout() {
    let dir = crate::tests::tempdir();
    let (_, account) = account(dir.path());
    let native = dir.path().join("claude");
    fake(
        &native,
        r#"/bin/sleep 30 &
printf '%s\n' "$!" > "$PWD/child.pid"
wait"#,
    );
    let cancel = Cancel::new();
    let pid_path = account.native_dir.join("child.pid");
    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !pid_path.metadata().is_ok_and(|info| info.len() > 0)
                && started.elapsed() < Duration::from_secs(2)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel.cancel();
        });
        let error = probe_usage(&native, &account.native_dir, &cancel).unwrap_err();
        assert_eq!(error, NativeProbeError::Cancelled);
    });
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_stopped(&pid_path);
}

fn fixture(dir: &Path, body: &str) -> PathBufFixture {
    let (store, a) = account(dir);
    let bin = dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let native = bin.join("claude");
    fake(&native, body);
    write(
        &a.native_dir.join("payload"),
        complete(10.0, 100.0).to_string(),
        0o600,
    );
    PathBufFixture {
        store,
        account: a,
        bin,
    }
}

struct PathBufFixture {
    store: Store,
    account: codator_core::account::Account,
    bin: std::path::PathBuf,
}

fn subprocess(dir: &Path, bin: &Path, expected: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "tests::native::subprocess_probe"])
        .env_clear()
        .env("XDG_DATA_HOME", dir)
        .env("HOME", dir)
        .env("PATH", bin)
        .env("CLAUDE_PROBE_FIXTURE", expected);
    command
}

#[test]
fn subprocess_probe() {
    let Some(expected) = std::env::var_os("CLAUDE_PROBE_FIXTURE") else {
        return;
    };
    let store = Store::from_env().unwrap();
    let account = store
        .accounts(Provider::Claude)
        .unwrap()
        .remove(0)
        .account
        .unwrap();
    let lock = if expected == "burst" {
        match store.lock(account.provider, &account.name) {
            Ok(lock) => lock,
            Err(LockError::Busy) => return,
            Err(err) => panic!("account lock failed: {err:?}"),
        }
    } else {
        wait_for_account_lock(&store, &account)
    };
    let outcome = crate::probe(
        &store,
        &store.state_io(),
        &account,
        Some(ModelFamily::Opus),
        false,
        &Cancel::new(),
    );
    if expected == "unsafe" {
        assert!(outcome.failed && !outcome.quota.eligible);
    } else {
        assert!(
            outcome.quota.subscription && outcome.quota.eligible,
            "{outcome:?}"
        );
        assert_eq!(outcome.quota.headroom, 90.0);
    }
    lock.release().unwrap();
}

#[test]
fn file_state_reuses_usage_across_processes_and_ignores_go_state() {
    let dir = crate::tests::tempdir();
    let fixture = fixture(dir.path(), RESPOND);
    let old = fixture.account.account_dir.join(".claude-usage.json");
    write(&old, "fixture legacy data", 0o600);
    for _ in 0..2 {
        let result = subprocess(dir.path(), &fixture.bin, "eligible")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }
    assert_eq!(
        fs::read_to_string(fixture.account.native_dir.join("count")).unwrap(),
        "probe\n"
    );
    assert_eq!(fs::read_to_string(old).unwrap(), "fixture legacy data");
    assert!(fixture.account.account_dir.join("state-v2.json").exists());
    assert_eq!(fixture.store.accounts(Provider::Claude).unwrap().len(), 1);
}

#[test]
fn concurrent_wrappers_make_one_native_call_under_account_lock() {
    let dir = crate::tests::tempdir();
    let fixture = fixture(dir.path(), &format!("/bin/sleep .1\n{RESPOND}"));
    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let barrier = Arc::clone(&barrier);
            let root = dir.path();
            let bin = &fixture.bin;
            scope.spawn(move || {
                barrier.wait();
                let status = subprocess(root, bin, "burst")
                    .stdout(Stdio::null())
                    .status()
                    .unwrap();
                assert!(status.success());
            });
        }
    });
    wait_for_account_lock(&fixture.store, &fixture.account)
        .release()
        .unwrap();
    assert_eq!(
        fs::read_to_string(fixture.account.native_dir.join("count")).unwrap(),
        "probe\n"
    );
}

#[test]
fn unsafe_state_never_starts_native_probe() {
    let dir = crate::tests::tempdir();
    let fixture = fixture(dir.path(), RESPOND);
    let file = fixture.account.account_dir.join("state-v2.json");
    let target = dir.path().join("outside");
    write(&target, b"fixture", 0o600);
    std::os::unix::fs::symlink(&target, &file).unwrap();
    let result = subprocess(dir.path(), &fixture.bin, "unsafe")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(!fixture.account.native_dir.join("count").exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), "fixture");
    fs::remove_file(&file).unwrap();
    write(&file, b"fixture", 0o644);
    let result = subprocess(dir.path(), &fixture.bin, "unsafe")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(!fixture.account.native_dir.join("count").exists());
}
