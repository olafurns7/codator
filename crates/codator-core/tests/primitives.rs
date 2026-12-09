use codator_core::account::{Provider, valid_label};
use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailureKind, classify_native_error, probe_failure_reason};
use codator_core::process::{Bounded, WaitResult, probe_command, run_bounded, wait_probe};
use codator_core::state::{Loaded, StateError, StateIo};
use codator_core::store::{AccountLock, LockError, Store};
use rustix::process::Signal;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant, UNIX_EPOCH};

fn tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(Path::new("/tmp").canonicalize().unwrap()).unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o7777
}

#[track_caller]
fn reacquire_lock(store: &Store, provider: Provider, name: &str) -> AccountLock {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match store.lock(provider, name) {
            Ok(lock) => return lock,
            Err(LockError::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("could not reacquire {provider}/{name}: {err}"),
        }
    }
}

#[test]
fn private_account_permissions_sorted_listing_and_label_spelling() {
    let home = tempdir();
    let store = Store::new(home.path()).unwrap();
    assert!(store.accounts(Provider::Codex).unwrap().is_empty());
    let lower = store.ensure_account(Provider::Codex, "personal_a").unwrap();
    let upper = store.ensure_account(Provider::Codex, "Personal_a");
    for path in [
        store.root(),
        &store.root().join("codex"),
        &lower.account_dir,
        &lower.native_dir,
    ] {
        assert_eq!(mode(path), 0o700, "{}", path.display());
    }
    let case_insensitive = lower.account_dir.metadata().unwrap().ino()
        == store
            .root()
            .join("codex/Personal_a")
            .metadata()
            .unwrap()
            .ino();
    assert_eq!(upper.is_err(), case_insensitive);
    fs::create_dir(store.root().join("codex/.ignored")).unwrap();
    symlink(&lower.account_dir, store.root().join("codex/z_unsafe")).unwrap();
    let accounts = store.accounts(Provider::Codex).unwrap();
    let expected = if case_insensitive {
        vec!["personal_a", "z_unsafe"]
    } else {
        vec!["Personal_a", "personal_a", "z_unsafe"]
    };
    assert_eq!(
        accounts.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        accounts[accounts.len() - 2].account.as_ref().unwrap(),
        &lower
    );
    assert!(accounts.last().unwrap().account.is_err());
    for name in ["a", "0", "personal_a-2", &"x".repeat(48)] {
        assert!(valid_label(name));
    }
    for name in ["", "-a", "_a", "has space", "a/b", "é", &"x".repeat(49)] {
        assert!(!valid_label(name));
        assert!(store.ensure_account(Provider::Codex, name).is_err());
    }
}

#[test]
fn refuses_insecure_and_symlink_directories() {
    let home = tempdir();
    let root = home.path().join("codator");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Store::new(home.path()).is_err());
    assert_eq!(mode(&root), 0o755);
    fs::remove_dir(&root).unwrap();
    symlink(home.path(), &root).unwrap();
    assert!(Store::new(home.path()).is_err());
    fs::remove_file(&root).unwrap();

    let data_home = home.path().join("shared");
    fs::create_dir(&data_home).unwrap();
    fs::set_permissions(&data_home, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(Store::new(&data_home).is_err());
    fs::set_permissions(&data_home, fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(Store::new(&data_home).is_ok());
}

#[test]
fn nonblocking_account_lock_and_cancelled_store_lock() {
    let home = tempdir();
    let store = Store::new(home.path()).unwrap();
    let account = store.ensure_account(Provider::Claude, "work").unwrap();
    let first = store.lock(Provider::Claude, "work").unwrap();
    assert_eq!(mode(&account.account_dir.join(".lock")), 0o600);
    assert!(matches!(
        store.lock(Provider::Claude, "work"),
        Err(LockError::Busy)
    ));
    first.release().unwrap();
    drop(reacquire_lock(&store, Provider::Claude, "work"));
    reacquire_lock(&store, Provider::Claude, "work")
        .release()
        .unwrap();

    let name = ".config-share.lock";
    let cancel = Cancel::new();
    let first = store.lock_store_file(name, &cancel).unwrap();
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| store.lock_store_file(name, &cancel));
        cancel.cancel();
        assert_eq!(handle.join().unwrap().unwrap_err(), "operation cancelled");
    });
    drop(first);
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let stop = &cancel;
        scope.spawn(move || {
            if finished
                .recv_timeout(Duration::from_secs(2))
                .is_err_and(|err| err == std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                stop.cancel();
            }
        });
        // The blocking store-lock API already retries only Busy.
        let lock = store.lock_store_file(name, &cancel);
        drop(done);
        lock.unwrap().release().unwrap();
    });
}

#[test]
fn lock_until_waits_for_release_and_stops_at_deadline_or_cancel() {
    let home = tempdir();
    let store = Store::new(home.path()).unwrap();
    store.ensure_account(Provider::Codex, "work").unwrap();
    let held = store.lock(Provider::Codex, "work").unwrap();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(200);
    assert!(matches!(
        store.lock_until(Provider::Codex, "work", deadline, &Cancel::new()),
        Err(LockError::Busy)
    ));
    assert!(started.elapsed() >= Duration::from_millis(200));

    let cancel = Cancel::new();
    cancel.cancel();
    let started = Instant::now();
    let far = started + Duration::from_secs(10);
    assert!(matches!(
        store.lock_until(Provider::Codex, "work", far, &cancel),
        Err(LockError::Busy)
    ));
    assert!(started.elapsed() < Duration::from_secs(2));

    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            held.release().unwrap();
        });
        store
            .lock_until(Provider::Codex, "work", far, &Cancel::new())
            .unwrap()
            .release()
            .unwrap();
    });
}

#[test]
fn state_is_atomic_private_and_forward_compatible() {
    let home = tempdir();
    let store = Store::new(home.path()).unwrap();
    let account = store.ensure_account(Provider::Claude, "work").unwrap();
    let io = store.state_io();
    let _lock = store.lock(Provider::Claude, "work").unwrap();
    let path = account.account_dir.join("state-v2.json");
    let temp = account.account_dir.join("state-v2.json.tmp");
    let old = account.account_dir.join(".claude-usage.json");
    fs::write(&old, "go cache").unwrap();
    assert!(matches!(io.load(&account).unwrap(), Loaded::Missing));
    fs::write(&path, br#"{"schema_version":3,"provider":"claude"}"#).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(io.load(&account).unwrap(), Loaded::Invalid));

    let raw = br#"{"schema_version":2,"provider":"claude","future":{"field":42}}"#;
    fs::write(&path, raw).unwrap();
    let Loaded::Valid(state) = io.load(&account).unwrap() else {
        panic!("expected state")
    };
    fs::write(&temp, "abandoned write").unwrap();
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o600)).unwrap();
    let old_inode = path.metadata().unwrap().ino();
    io.store(&account, &state).unwrap();
    assert_ne!(old_inode, path.metadata().unwrap().ino());
    assert!(!temp.exists());
    assert_eq!(mode(&path), 0o600);
    let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(value["future"]["field"], 42);

    symlink(&old, &temp).unwrap();
    assert!(matches!(
        io.store(&account, &state),
        Err(StateError::Unsafe(_))
    ));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        value
    );
    fs::remove_file(&temp).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(io.load(&account), Err(StateError::Unsafe(_))));
    assert!(matches!(
        io.store(&account, &state),
        Err(StateError::Unsafe(_))
    ));
    assert!(matches!(io.remove(&account), Err(StateError::Unsafe(_))));
    assert_eq!(mode(&path), 0o644);
    fs::remove_file(&path).unwrap();
    symlink(&old, &path).unwrap();
    assert!(matches!(io.load(&account), Err(StateError::Unsafe(_))));
    assert!(matches!(io.remove(&account), Err(StateError::Unsafe(_))));
    fs::remove_file(&path).unwrap();
    io.store(&account, &state).unwrap();
    io.remove(&account).unwrap();
    io.remove(&account).unwrap();
    assert!(matches!(io.load(&account).unwrap(), Loaded::Missing));
    assert_eq!(fs::read_to_string(old).unwrap(), "go cache");
}

#[test]
fn native_error_classification_and_sanitization() {
    use ProbeFailureKind::*;
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    for (raw, kind) in [
        (r#"{"status":401,"message":"secret-token"}"#, Auth),
        (r#"{"data":{"http_status":403}}"#, Auth),
        (r#"{"type":"authentication_error"}"#, Auth),
        (r#""Usage API error: 401 unauthorized secret-token""#, Auth),
        (r#"{"code":"token_expired"}"#, Auth),
        (
            r#"{"statusCode":429,"headers":{"retry-after":"120"}}"#,
            RateLimit,
        ),
        (
            r#"{"error":{"type":"rate_limit_error"},"retry_after":120}"#,
            RateLimit,
        ),
        (
            r#"{"code":"ENOTFOUND","message":"secret-token"}"#,
            Transport,
        ),
        (r#""fetch failed: secret-token""#, Transport),
        (r#"{"message":"request timed out"}"#, Transport),
        (r#""network error secret-token""#, Transport),
        (r#"{"message":"secret-token"}"#, Malformed),
        ("[]", Malformed),
        (
            r#"{"code":"ENOTFOUND","message":"DNS lookup failed for proxy-401.internal"}"#,
            Transport,
        ),
        (r#"{"message":"unexpected payload at byte 429"}"#, Malformed),
        (
            r#"{"status":500,"message":"upstream did not return 401 or 429"}"#,
            Transport,
        ),
        (
            r#"{"code":"ENOTFOUND","message":"authentication_error is mentioned in documentation"}"#,
            Transport,
        ),
        (
            r#"{"message":"upstream was not unauthorized or rate limited"}"#,
            Malformed,
        ),
        (
            r#"{"metadata":{"status":401,"code":"rate_limit_error"}}"#,
            Malformed,
        ),
        (
            r#"{"data":{"request":{"status":429}},"message":"unexpected payload"}"#,
            Malformed,
        ),
        (
            r#"{"code":"ENOTFOUND","metadata":{"status":401}}"#,
            Transport,
        ),
        (
            r#"{"status":"4010","message":"unexpected payload"}"#,
            Malformed,
        ),
        (
            r#"{"code":"not_unauthorized","message":"unexpected payload"}"#,
            Malformed,
        ),
        (r#"{"message":"401"}"#, Malformed),
        (
            r#""Usage API error: unexpected payload at byte 429""#,
            Malformed,
        ),
        (r#""Usage API error: proxy-401.internal""#, Malformed),
        (r#""Usage API error: 401.internal""#, Malformed),
        (r#"{"status":"401","message":"secret-token"}"#, Auth),
        (
            r#"{"data":{"httpStatusCode":429},"message":"secret-token"}"#,
            RateLimit,
        ),
        (
            r#"{"message":"HTTP error: 401 Unauthorized secret-token"}"#,
            Auth,
        ),
        (r#""authentication failed: secret-token""#, Auth),
    ] {
        let failure = classify_native_error(&serde_json::from_str(raw).unwrap(), now);
        assert_eq!(failure.kind, kind, "{raw}");
        assert!(!failure.to_string().contains("secret-token"));
    }
    let home = tempdir();
    let account = Store::new(home.path())
        .unwrap()
        .ensure_account(Provider::Claude, "work")
        .unwrap();
    assert_eq!(
        probe_failure_reason(&account, Auth),
        "claude login expired or invalid; run: codator login claude work"
    );
}

#[test]
fn retry_after_has_v2_padding_fallback_and_bounds() {
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let later = httpdate::fmt_http_date(now + Duration::from_secs(3600));
    let past = httpdate::fmt_http_date(now - Duration::from_secs(1));
    let far = httpdate::fmt_http_date(now + Duration::from_secs(366 * 86400));
    for (raw, delay) in [
        (json!({"status":429}), 900),
        (json!({"status":429,"retry_after":"broken"}), 900),
        (json!({"status":429,"retry_after":-1}), 900),
        (json!({"status":429,"retry_after":"NaN"}), 900),
        (json!({"status":429,"retry_after":366 * 86400}), 900),
        (json!({"status":429,"retry_after":far}), 900),
        (json!({"status":429,"retry_after":past}), 900),
        (json!({"status":429,"retry_after":"0"}), 300),
        (json!({"status":429,"retry_after":0}), 300),
        (json!({"status":429,"retry_after":120}), 1020),
        (json!({"status":429,"retry_after":0.00000000001}), 900),
        (json!({"status":429,"headers":{"Retry-After":later}}), 4500),
    ] {
        assert_eq!(
            classify_native_error(&raw, now).retry_at,
            Some(now + Duration::from_secs(delay)),
            "{raw}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn probe_cleanup_on_completion_deadline_and_cancel() {
    use std::os::unix::process::ExitStatusExt;

    for behavior in ["exit", "timeout", "cancel"] {
        let temp = tempdir();
        let marker = temp.path().join("child");
        let body = r#"
            /bin/sh -c 'exec /bin/sleep 600' &
            echo "$!" > "$1.tmp"
            /bin/mv "$1.tmp" "$1"
            if [ "$2" = exit ]; then exit 42; fi
            wait
        "#;
        let mut child = probe_command(
            Path::new("/bin/sh"),
            &[
                "-c".into(),
                body.into(),
                "fixture".into(),
                marker.clone().into_os_string(),
                behavior.into(),
            ],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let wait_until = Instant::now() + Duration::from_secs(3);
        while !marker.exists() && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let cancel = Cancel::new();
        if behavior == "cancel" {
            cancel.cancel();
        }
        let deadline = Instant::now()
            + if behavior == "timeout" {
                Duration::from_millis(50)
            } else {
                Duration::from_secs(3)
            };
        let outcome = wait_probe(&mut child, deadline, &cancel);
        match behavior {
            "exit" => {
                assert!(matches!(outcome, WaitResult::Exited(status) if status.code() == Some(42)))
            }
            "timeout" => assert!(matches!(outcome, WaitResult::TimedOut)),
            _ => assert!(matches!(outcome, WaitResult::Cancelled)),
        }
        if behavior != "exit" {
            assert_eq!(child.wait().unwrap().signal(), Some(Signal::KILL.as_raw()));
        }
        let pid = fs::read_to_string(marker).unwrap();
        let stat = format!("/proc/{}/stat", pid.trim());
        let wait_until = Instant::now() + Duration::from_secs(3);
        loop {
            let alive = fs::read_to_string(&stat).is_ok_and(|data| {
                data.rsplit_once(") ")
                    .is_some_and(|(_, fields)| !fields.starts_with('Z'))
            });
            if !alive {
                break;
            }
            assert!(
                Instant::now() < wait_until,
                "descendant survived {behavior}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn unsafe_account_lock_is_refused_without_changing_the_target() {
    let dir = tempdir();
    let store = Store::new(dir.path()).unwrap();
    let account = store.ensure_account(Provider::Codex, "work").unwrap();
    let lock = account.account_dir.join(".lock");
    let target = dir.path().join("unrelated");
    fs::write(&target, "unrelated").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, &lock).unwrap();
    assert!(matches!(
        store.lock(Provider::Codex, "work"),
        Err(LockError::Other(_))
    ));
    assert_eq!(fs::read_to_string(&target).unwrap(), "unrelated");
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, "wrong permissions").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        store.lock(Provider::Codex, "work"),
        Err(LockError::Other(_))
    ));
    assert_eq!(mode(&lock), 0o644);
}

/// Runs `script` with the temp dir as `$1`; returns the result and how long it took.
fn bounded(script: &str, dir: &Path, timeout: Duration, cancel: &Cancel) -> (Bounded, Duration) {
    let mut command = std::process::Command::new("/bin/sh");
    command.args(["-c", script, "bounded"]).arg(dir);
    let started = Instant::now();
    let result = run_bounded(command, timeout, cancel);
    (result, started.elapsed())
}

/// True once the process in `file` is gone or a zombie, within 2 s.
fn ended(file: &Path) -> bool {
    let pid = fs::read_to_string(file).unwrap();
    let stat = format!("/proc/{}/stat", pid.trim());
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        let alive = fs::read_to_string(&stat).is_ok_and(|data| {
            data.rsplit_once(") ")
                .is_some_and(|(_, f)| !f.starts_with('Z'))
        });
        if !alive {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// True when the process in `file` is no longer in the process table, not even as a zombie.
fn reaped(file: &Path) -> bool {
    let pid = fs::read_to_string(file).unwrap();
    !Path::new(&format!("/proc/{}", pid.trim())).exists()
}

#[test]
fn bounded_run_limits_stdout_and_drains_a_stderr_flood_first() {
    let temp = tempdir();
    let cancel = Cancel::new();
    let second = Duration::from_secs(5);
    let (result, _) = bounded(
        "head -c 1048576 /dev/zero; echo $$ > \"$1/pid\"",
        temp.path(),
        second,
        &cancel,
    );
    assert!(
        matches!(result, Bounded::Exited { code: Some(0), ref stdout, .. } if stdout.len() == 1 << 20)
    );
    assert!(reaped(&temp.path().join("pid")), "child not reaped");
    let (result, took) = bounded(
        "echo $$ > \"$1/pid\"; head -c 1048577 /dev/zero; sleep 30",
        temp.path(),
        second,
        &cancel,
    );
    assert!(
        matches!(result, Bounded::Overflow) && took < second,
        "{took:?}"
    );
    assert!(reaped(&temp.path().join("pid")), "killed child not reaped");
    let flood = "head -c 65000 /dev/zero >&2; head -c 300000 /dev/zero; printf MARK-b7 >&2; exit 3";
    let (result, _) = bounded(flood, temp.path(), second, &cancel);
    let Bounded::Exited {
        code: Some(3),
        stdout,
        stderr,
    } = result
    else {
        panic!("{result:?}")
    };
    assert_eq!((stdout.len(), stderr.len()), (300_000, 65_007));
    let (result, took) = bounded(
        "head -c 70000 /dev/zero >&2; echo MARK-b7; sleep 30",
        temp.path(),
        second,
        &cancel,
    );
    assert!(matches!(result, Bounded::Overflow) && took < second);
    assert!(!format!("{result:?}").contains("MARK"));
}

/// Whether `program` was opened since the last call; `None` where inotify does not exist.
#[cfg(target_os = "linux")]
fn exec_watch(program: &Path) -> impl Fn() -> Option<bool> {
    use rustix::fs::inotify;
    let watch = inotify::init(inotify::CreateFlags::NONBLOCK).unwrap();
    inotify::add_watch(&watch, program, inotify::WatchFlags::OPEN).unwrap();
    move || Some(matches!(rustix::io::read(&watch, &mut [0; 1024]), Ok(n) if n > 0))
}

#[cfg(not(target_os = "linux"))]
fn exec_watch(_: &Path) -> impl Fn() -> Option<bool> {
    || None
}

#[test]
fn bounded_run_kills_the_group_at_the_deadline_and_on_cancel() {
    let temp = tempdir();
    let script = "sleep 30 & echo $! > \"$1/pid\"; echo MARK-b7; wait";
    let (result, took) = bounded(
        script,
        temp.path(),
        Duration::from_millis(300),
        &Cancel::new(),
    );
    assert!(matches!(result, Bounded::TimedOut), "{result:?}");
    assert!(took < Duration::from_millis(1300) && ended(&temp.path().join("pid")));
    let cancel = Cancel::new();
    let (result, took) = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            cancel.cancel();
        });
        bounded(script, temp.path(), Duration::from_secs(20), &cancel)
    });
    assert!(matches!(result, Bounded::Cancelled), "{result:?}");
    assert!(took < Duration::from_millis(1200) && ended(&temp.path().join("pid")));
    // Already cancelled: the command is never executed. An exec opens the file, which the watch
    // sees (Linux only); the second run is the positive control.
    let program = temp.path().join("program");
    fs::write(&program, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let opened = exec_watch(&program);
    let run = |cancel: &Cancel| {
        let command = std::process::Command::new(&program);
        run_bounded(command, Duration::from_secs(5), cancel)
    };
    assert!(matches!(run(&cancel), Bounded::Cancelled) && !opened().unwrap_or(false));
    // A parallel test's fork can briefly hold the new file open for writing (ETXTBSY).
    let fresh = Cancel::new();
    let mut exited = false;
    for _ in 0..40 {
        exited = matches!(run(&fresh), Bounded::Exited { .. });
        if exited {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        exited && opened().unwrap_or(true),
        "the positive control did not run"
    );
    let missing = run_bounded(
        std::process::Command::new(temp.path().join("absent")),
        Duration::from_secs(1),
        &Cancel::new(),
    );
    assert!(matches!(missing, Bounded::SpawnFailed));
}

#[test]
fn bounded_run_returns_while_descendants_hold_the_pipes() {
    let temp = tempdir();
    for (spawn, killed) in [("sleep 30", true), ("setsid sleep 30", false)] {
        let script = format!("{spawn} & echo $! > \"$1/pid\"; echo done");
        let (result, took) = bounded(
            &script,
            temp.path(),
            Duration::from_secs(10),
            &Cancel::new(),
        );
        let Bounded::Exited {
            code: Some(0),
            stdout,
            ..
        } = result
        else {
            panic!("{result:?}")
        };
        assert_eq!(stdout, b"done\n");
        assert!(took < Duration::from_secs(1), "{spawn}: {took:?}");
        let pid = temp.path().join("pid");
        if killed {
            assert!(ended(&pid), "group member survived");
        } else {
            let pid = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
            let pid = rustix::process::Pid::from_raw(pid).unwrap();
            rustix::process::kill_process(pid, Signal::KILL).unwrap();
        }
    }
}
