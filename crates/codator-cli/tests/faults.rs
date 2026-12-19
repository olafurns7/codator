use codator_core::account::{Account, Provider};
use codator_core::state::{AuthState, AuthStatus, Loaded, StateIo, StateV2};
use codator_core::store::{LockError, Store};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_codator");

const CAPTURE: &str = r#"
[ -z "$CAPTURE_PREFIX" ] && exit 97
printf '%s\0' "$@" > "$CAPTURE_PREFIX.argv"
env > "$CAPTURE_PREFIX.env"
pwd > "$CAPTURE_PREFIX.cwd"
printf '%s\n' "$$" > "$CAPTURE_PREFIX.pid"
: > "$CAPTURE_PREFIX.fds"
for fd in /proc/$$/fd/*; do
    readlink "$fd" >> "$CAPTURE_PREFIX.fds" 2>/dev/null || :
done
: > "$CAPTURE_PREFIX.ready"
while [ "$HOLD" = 1 ] && [ ! -e "$CAPTURE_PREFIX.release" ]; do
    sleep 0.02
done
if [ "$NATIVE_SIGNAL" = TERM ]; then kill -TERM "$$"; fi
exit "${NATIVE_EXIT:-0}"
"#;

const CODEX: &str = r#"
for arg in "$@"; do
    if [ "$arg" != app-server ]; then continue; fi
    if [ -f "$CODEX_HOME/.hold-probe" ]; then
        sleep 600 &
        printf '%s %s\n' "$$" "$!" > "$CODEX_HOME/.probe-processes.tmp"
        mv "$CODEX_HOME/.probe-processes.tmp" "$CODEX_HOME/.probe-processes"
        wait
    fi
    printf '%s\n' probe >> "$CODEX_HOME/.probe-count"
    used=20
    case "$CODEX_HOME" in
      */better/native) used=10 ;;
      */exhausted/native) used=100 ;;
    esac
    while IFS= read -r line; do
        case "$line" in
            *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
            *'"method":"account/read"'*)
                if [ -f "$CODEX_HOME/.auth-fails" ]; then
                    printf '%s\n' '{"id":2,"error":{"status":401,"message":"synthetic-secret"}}'
                else
                    printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus","email":"codex@example.test"}}}'
                fi
                ;;
            *'"method":"account/rateLimits/read"'*)
                if [ -f "$CODEX_HOME/.on-credits" ]; then
                    printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":false,"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":4070908800},"spendControlReached":false,"credits":{"hasCredits":true,"unlimited":false,"balance":"100"}}}}}'
                else
                    printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimitResetCredits":{"availableCount":2,"credits":[]},"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":'"$used"',"windowDurationMins":300,"resetsAt":4070908800},"secondary":{"usedPercent":'"$used"',"windowDurationMins":10080,"resetsAt":4070908800},"spendControlReached":false,"credits":{"hasCredits":false,"balance":"0"}}}}}'
                fi
                ;;
        esac
    done
    exit 0
done
"#;

const CLAUDE: &str = r#"
if [ "$1" = --version ]; then printf '%s\n' 'unknown'; exit 0; fi
if [ "$1" = --print ]; then
    opus=100
    sonnet=25
    case "$CLAUDE_CONFIG_DIR" in
      */opus/native) opus=10; sonnet=100 ;;
    esac
    printf '%s\n' probe >> "$CLAUDE_CONFIG_DIR/.probe-count"
    while IFS= read -r line; do
        case "$line" in
            *'"request_id":"init-1"'*) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"init-1","response":{}}}' ;;
            *'"request_id":"usage-1"'*)
                if [ -f "$CLAUDE_CONFIG_DIR/.rate-limit" ]; then
                    printf '%s\n' '{"type":"control_response","response":{"subtype":"error","request_id":"usage-1","error":{"status":429,"retry_after":0,"message":"synthetic-secret"}}}'
                else
                    printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"usage-1","response":{"subscription_type":"max","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":10,"resets_at":"2099-01-01T00:00:00Z"},"seven_day":{"utilization":20,"resets_at":"2099-01-01T00:00:00Z"},"seven_day_opus":{"utilization":'"$opus"',"resets_at":"2099-01-01T00:00:00Z"},"seven_day_sonnet":{"utilization":'"$sonnet"',"resets_at":"2099-01-01T00:00:00Z"},"model_scoped":[{"display_name":"Opus","utilization":'"$opus"',"resets_at":"2099-01-01T00:00:00Z"},{"display_name":"Sonnet","utilization":'"$sonnet"',"resets_at":"2099-01-01T00:00:00Z"},{"display_name":"Fable","utilization":15,"resets_at":"2099-01-01T00:00:00Z"}]}}}}'
                fi
                ;;
        esac
    done
    exit 0
fi
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    data: PathBuf,
    caller: PathBuf,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir_in(Path::new("/tmp").canonicalize().unwrap()).unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = temp.path().to_owned();
        let bin = root.join("native-bin");
        let home = root.join("home");
        let data = root.join("data");
        let caller = root.join("caller with spaces");
        for path in [&bin, &home, &caller] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let store = Store::new(&data).unwrap();
        let fixture = Self {
            _temp: temp,
            root,
            bin,
            home,
            data,
            caller,
            store,
        };
        fixture.script("codex", &format!("{CODEX}\n{CAPTURE}"));
        fixture.script("claude", &format!("{CLAUDE}\n{CAPTURE}"));
        fixture
    }

    fn script(&self, name: &str, body: &str) {
        write_executable(
            &self.bin.join(name),
            ExecutableFixture::Script(&format!("#!/bin/sh\n{body}\n")),
        );
    }

    fn account(&self, provider: Provider, name: &str) -> Account {
        self.store.ensure_account(provider, name).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_from(BINARY, args)
    }

    fn command_from(&self, executable: impl AsRef<OsStr>, args: &[&str]) -> Command {
        let mut command = Command::new(executable);
        let path =
            std::env::join_paths([self.bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap();
        command
            .args(args)
            .current_dir(&self.caller)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.data)
            .env("CODATOR_NO_DAEMON", "1")
            .env("CAPTURE_PREFIX", self.root.join("native"));
        command
    }

    fn native_args(&self) -> Vec<OsString> {
        let args = fs::read(self.root.join("native.argv")).unwrap();
        args.strip_suffix(&[0])
            .unwrap()
            .split(|byte| *byte == 0)
            .map(|arg| OsString::from_vec(arg.to_vec()))
            .collect()
    }

    fn captured(&self, field: &str) -> String {
        fs::read_to_string(self.root.join(format!("native.{field}"))).unwrap()
    }

    fn report(&self, args: &[&str]) -> Value {
        let output = self.command(args).output().unwrap();
        assert_code(&output, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

enum ExecutableFixture<'a> {
    Script(&'a str),
    Copy(&'a Path),
}

fn write_executable(path: &Path, fixture: ExecutableFixture<'_>) {
    let staging = tempfile::tempdir_in(path.parent().unwrap()).unwrap();
    let fresh = staging.path().join("executable");
    let (kind, source) = match fixture {
        ExecutableFixture::Script(script) => ("script", OsStr::new(script)),
        ExecutableFixture::Copy(source) => ("copy", source.as_os_str()),
    };
    // The test process never opens the executable for writing. The short-lived
    // writer exits before the fixture becomes visible at its final path.
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"set -C; umask 077
case "$2" in
    script) printf '%s' "$3" ;;
    copy) /bin/cat "$3" ;;
esac > "$1""#,
            "write-native-fixture",
        ])
        .arg(&fresh)
        .arg(kind)
        .arg(source)
        .status()
        .unwrap();
    assert!(status.success(), "writing executable {}", path.display());
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(fresh, path).unwrap();
}

fn write_private(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn assert_code(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
}

#[track_caller]
fn assert_lock_released(store: &Store, provider: Provider, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match store.lock(provider, name) {
            Ok(lock) => return lock.release().unwrap(),
            Err(LockError::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("could not reacquire {provider}/{name}: {err}"),
        }
    }
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "missing {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Running(Child);

impl Running {
    fn start(command: &mut Command) -> Self {
        Self(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "codator process did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.0), signal).unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn native_args_cwd_environment_and_exit_code_are_preserved() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "work");
    let output = fix
        .command(&["codex", "--no-daemon", "-x"])
        .env("CODATOR_NO_DAEMON", "1")
        .env("OPENAI_API_KEY", "synthetic-secret")
        .env("CODEX_HOME", "/incorrect")
        .env("NATIVE_EXIT", "42")
        .output()
        .unwrap();
    assert_code(&output, 42);
    assert_eq!(fix.native_args(), ["--no-daemon", "-x"]);
    let env = fix.captured("env");
    assert!(env.contains("CODATOR_NO_DAEMON=1\n"));
    assert!(env.contains(&format!("CODEX_HOME={}\n", account.native_dir.display())));
    assert!(!env.contains("synthetic-secret"));
    assert_eq!(fix.captured("cwd").trim(), fix.caller.to_str().unwrap());
    assert!(!fix.captured("fds").contains("/.lock"));

    let opaque = OsStr::from_bytes(b"native-\xff");
    let args = [
        "exec",
        "-m",
        "arbitrary",
        "--account",
        "native value",
        "--",
        "with spaces",
        "",
    ];
    let output = fix
        .command(&["codex", "--account", "work"])
        .args(args)
        .arg(opaque)
        .output()
        .unwrap();
    assert_code(&output, 0);
    let mut expected = args.map(OsString::from).to_vec();
    expected.push(opaque.to_owned());
    assert_eq!(fix.native_args(), expected);

    let bundled = account
        .native_dir
        .join(".tmp/bundled-marketplaces/openai-bundled");
    fs::create_dir_all(&bundled).unwrap();
    assert_code(&fix.command(&["codex", "--", "-m"]).output().unwrap(), 0);
    assert_eq!(
        fix.native_args(),
        [
            OsString::from("-c"),
            OsString::from(format!(
                "marketplaces.openai-bundled.source={}",
                bundled.display()
            )),
            OsString::from("--"),
            OsString::from("-m"),
        ]
    );
}

#[test]
fn native_sigterm_is_the_terminating_signal_and_keeps_pid() {
    let fix = Fixture::new();
    fix.account(Provider::Codex, "work");
    let mut child = Running::start(
        fix.command(&["codex", "--account", "work", "resume", "id"])
            .env("NATIVE_SIGNAL", "TERM"),
    );
    wait_for(&fix.root.join("native.ready"));
    assert_eq!(
        fix.captured("pid").trim().parse::<u32>().unwrap(),
        child.0.id()
    );
    assert_eq!(child.wait().signal(), Some(Signal::TERM.as_raw()));
}

#[test]
fn login_changes_cwd_and_only_invalidates_the_probe_and_phase_one_expiry() {
    for (provider, auth_status) in [
        (Provider::Codex, AuthStatus::AuthExpired),
        (Provider::Claude, AuthStatus::AuthDead),
    ] {
        let fix = Fixture::new();
        let account = fix.account(provider, "work");
        let mut state = StateV2::new(provider);
        state.probe = Some(json!({"outcome": "reserved"}));
        state.auth = Some(AuthState {
            status: auth_status,
            credential_fp: None,
            struck_fp: (auth_status == AuthStatus::AuthDead).then(|| "synthetic".into()),
            pending_refresh_fp: None,
            since: "2026-01-01T00:00:00Z".into(),
            extra: [("future_auth_key".into(), json!(true))].into(),
        });
        state.extra.insert("future_envelope_key".into(), json!(42));
        let state_io = fix.store.state_io();
        let lock = fix.store.lock(provider, "work").unwrap();
        state_io.store(&account, &state).unwrap();
        lock.release().unwrap();
        for legacy in [".claude-usage.json", ".codex-probe.json"] {
            fs::write(account.account_dir.join(legacy), "old data").unwrap();
        }
        let mut child = Running::start(
            fix.command(&[
                "login",
                provider.as_str(),
                "work",
                "--",
                "--device",
                "--",
                "value",
            ])
            .env("HOLD", "1"),
        );
        wait_for(&fix.root.join("native.ready"));
        assert!(matches!(
            fix.store.lock(provider, "work"),
            Err(LockError::Busy)
        ));
        assert_eq!(
            fix.captured("cwd").trim(),
            account.native_dir.to_str().unwrap()
        );
        let expected = if provider == Provider::Codex {
            vec!["login", "--device", "--", "value"]
        } else {
            vec!["auth", "login", "--device", "--", "value"]
        };
        assert_eq!(fix.native_args(), expected);
        if cfg!(target_os = "linux") {
            assert!(
                fix.captured("fds")
                    .contains(account.account_dir.join(".lock").to_str().unwrap())
            );
        }
        let Loaded::Valid(updated) = state_io.load(&account).unwrap() else {
            panic!("missing login state")
        };
        assert!(updated.probe.is_none());
        assert_eq!(updated.extra, state.extra);
        let auth = updated.auth.unwrap();
        if auth_status == AuthStatus::AuthExpired {
            assert_eq!(auth.status, AuthStatus::Ok);
            assert_eq!(auth.extra["future_auth_key"], true);
        } else {
            assert_eq!(Some(auth), state.auth);
        }
        for legacy in [".claude-usage.json", ".codex-probe.json"] {
            assert_eq!(
                fs::read_to_string(account.account_dir.join(legacy)).unwrap(),
                "old data"
            );
        }
        fs::write(fix.root.join("native.release"), "").unwrap();
        assert!(child.wait().success());
        assert_lock_released(&fix.store, provider, "work");
    }
}

#[test]
fn launch_inherits_lock_only_for_provider_credential_mutations() {
    for (provider, native, held) in [
        (Provider::Codex, &["login"][..], true),
        (Provider::Codex, &["logout"][..], true),
        (Provider::Codex, &["--", "logout"][..], false),
        (Provider::Codex, &["--", "login"][..], false),
        (Provider::Codex, &["resume", "session"][..], false),
        (Provider::Claude, &["--", "login"][..], true),
        (Provider::Claude, &["--", "logout"][..], true),
        (Provider::Claude, &["setup-token"][..], true),
        (Provider::Claude, &["--", "setup-token"][..], true),
        (Provider::Claude, &["--resume", "session"][..], false),
    ] {
        let fix = Fixture::new();
        let account = fix.account(provider, "work");
        let name = provider.as_str();
        let mut child = Running::start(
            fix.command(&[name, "--account", "work", "--model", "sonnet"])
                .args(native)
                .env("HOLD", "1"),
        );
        wait_for(&fix.root.join("native.ready"));
        if held {
            assert!(
                matches!(fix.store.lock(provider, "work"), Err(LockError::Busy)),
                "{name} {native:?}"
            );
        } else {
            assert_lock_released(&fix.store, provider, "work");
        }
        if cfg!(target_os = "linux") {
            assert_eq!(
                fix.captured("fds")
                    .contains(account.account_dir.join(".lock").to_str().unwrap()),
                held
            );
        }
        assert_eq!(fix.captured("cwd").trim(), fix.caller.to_str().unwrap());
        fs::write(fix.root.join("native.release"), "").unwrap();
        assert!(child.wait().success());
        assert_lock_released(&fix.store, provider, "work");
    }
}

#[test]
fn both_providers_can_resume_while_an_ordinary_session_is_running() {
    for provider in [Provider::Codex, Provider::Claude] {
        let fix = Fixture::new();
        fix.account(provider, "work");
        let resume = if provider == Provider::Codex {
            "resume"
        } else {
            "--resume"
        };
        let mut first = Running::start(
            fix.command(&[
                provider.as_str(),
                "--account",
                "work",
                resume,
                "one",
                "--model",
                "sonnet",
            ])
            .env("HOLD", "1"),
        );
        wait_for(&fix.root.join("native.ready"));
        let mut second = Running::start(
            fix.command(&[
                provider.as_str(),
                "--account",
                "work",
                resume,
                "two",
                "--model",
                "sonnet",
            ])
            .env("CAPTURE_PREFIX", fix.root.join("second"))
            .env("HOLD", "1"),
        );
        wait_for(&fix.root.join("second.ready"));
        assert_lock_released(&fix.store, provider, "work");
        fs::write(fix.root.join("native.release"), "").unwrap();
        fs::write(fix.root.join("second.release"), "").unwrap();
        assert!(first.wait().success());
        assert!(second.wait().success());
    }
}

#[test]
fn busy_accounts_are_visible_and_skipped_without_a_probe() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "work");
    let lock = fix.store.lock(Provider::Codex, "work").unwrap();
    let output = fix
        .command(&["codex", "exec"])
        .env("CODATOR_TEST_LOCK_WAIT_MS", "0")
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no eligible codex accounts (work: busy)")
    );
    let output = fix
        .command(&["codex", "--account", "work", "exec"])
        .env("CODATOR_TEST_LOCK_WAIT_MS", "0")
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("account is busy"));
    let report = fix.report(&["status", "--json", "codex"]);
    let row = &report["accounts"][0];
    assert_eq!(row["state"], "busy");
    assert_eq!(row["auth_status"], "unknown");
    assert_eq!(row["launchable"], false);
    assert!(row["available_at"].is_null());
    assert!(!account.native_dir.join(".probe-count").exists());
    let other = fix.account(Provider::Codex, "other");
    // A free account is taken at once; the busy one is not waited for.
    let started = Instant::now();
    let output = fix
        .command(&["codex", "exec"])
        .env("CODATOR_TEST_LOCK_WAIT_MS", "5000")
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("waiting"));
    assert!(
        fix.captured("env")
            .contains(&format!("CODEX_HOME={}\n", other.native_dir.display()))
    );
    lock.release().unwrap();
}

/// Runs `command` and calls `release` once its stderr shows `notice`, so the account is
/// released only after the launch started waiting for it. Returns the output and stderr.
fn release_when_waiting(
    command: &mut Command,
    notice: &str,
    release: impl FnOnce(),
) -> (Output, String) {
    use std::io::{BufRead, BufReader};
    let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut release = Some(release);
    let (mut seen, mut line) = (String::new(), String::new());
    while stderr.read_line(&mut line).unwrap() > 0 {
        if line.contains(notice)
            && let Some(release) = release.take()
        {
            release();
        }
        seen.push_str(&line);
        line.clear();
    }
    let output = child.wait_with_output().unwrap();
    assert!(release.is_none(), "the launch never waited: {seen}");
    (output, seen)
}

#[test]
fn launches_wait_a_bounded_time_for_a_busy_account() {
    let fix = Fixture::new();
    fix.account(Provider::Codex, "work");
    for (args, notice) in [
        (
            &["codex", "--account", "work", "exec"][..],
            "codator: waiting for codex account work (busy)",
        ),
        (
            &["codex", "exec"],
            "codator: waiting for a busy codex account",
        ),
    ] {
        let lock = fix.store.lock(Provider::Codex, "work").unwrap();
        let (output, stderr) = release_when_waiting(
            fix.command(args).env("CODATOR_TEST_LOCK_WAIT_MS", "10000"),
            notice,
            || lock.release().unwrap(),
        );
        assert_code(&output, 0);
        assert!(stderr.contains("using codex account work"), "{stderr}");
    }

    // A lock held past the wait still refuses, with today's message.
    let lock = fix.store.lock(Provider::Codex, "work").unwrap();
    for (args, message) in [
        (
            &["codex", "exec"][..],
            "no eligible codex accounts (work: busy)",
        ),
        (&["codex", "--account", "work", "exec"], "account is busy"),
    ] {
        let started = Instant::now();
        let output = fix
            .command(args)
            .env("CODATOR_TEST_LOCK_WAIT_MS", "300")
            .output()
            .unwrap();
        assert_code(&output, 1);
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
    }
    lock.release().unwrap();
}

#[test]
fn native_info_uses_only_the_provider_flag_in_first_position() {
    let fix = Fixture::new();
    for (provider, flag, other) in [("codex", "-V", "-v"), ("claude", "-v", "-V")] {
        let output = fix
            .command(&[provider, flag, "trailing"])
            .env("XDG_DATA_HOME", "invalid-relative-store")
            .env("OPENAI_API_KEY", "synthetic-codex")
            .env("ANTHROPIC_AUTH_TOKEN", "synthetic-claude")
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert_eq!(fix.native_args(), [flag, "trailing"]);
        assert!(!fix.captured("env").contains(if provider == "codex" {
            "synthetic-codex"
        } else {
            "synthetic-claude"
        }));
        for args in [[provider, "exec", flag], [provider, other, "trailing"]] {
            let output = fix
                .command(&args)
                .env("XDG_DATA_HOME", "invalid-relative-store")
                .output()
                .unwrap();
            assert_code(&output, 1);
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("XDG_DATA_HOME must be absolute")
            );
        }
    }
}

#[test]
fn argv_zero_dispatch_and_native_lookup_skip_shims() {
    let fix = Fixture::new();
    let shims = fix.root.join("shims");
    let previous = fix.root.join("previous");
    fs::create_dir(&shims).unwrap();
    fs::create_dir(&previous).unwrap();
    let local = shims.join("codator");
    write_executable(&local, ExecutableFixture::Copy(Path::new(BINARY)));
    write_executable(
        &previous.join("codator"),
        ExecutableFixture::Copy(Path::new(BINARY)),
    );
    symlink("codator", shims.join("codex")).unwrap();
    symlink("codator", previous.join("codex")).unwrap();
    symlink("codator", shims.join("claude")).unwrap();
    let path = std::env::join_paths([
        Path::new("relative"),
        previous.as_path(),
        shims.as_path(),
        fix.bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .unwrap();
    for (provider, flag) in [("codex", "-V"), ("claude", "-v")] {
        let output = fix
            .command_from(shims.join(provider), &[flag, "tail"])
            .env("PATH", &path)
            .env("XDG_DATA_HOME", "invalid-relative-store")
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert_eq!(fix.native_args(), [flag, "tail"]);
    }
    let hard_link = fix.root.join("claude");
    fs::hard_link(&local, &hard_link).unwrap();
    let output = fix.command_from(hard_link, &["-v"]).output().unwrap();
    assert_code(&output, 0);
    assert_eq!(fix.native_args(), ["-v"]);
}

fn assert_keys(value: &Value, keys: &[&str]) {
    let object = value.as_object().unwrap();
    assert_eq!(object.len(), keys.len(), "{value}");
    for key in keys {
        assert!(object.contains_key(*key), "missing {key}: {value}");
    }
}

#[test]
fn status_schema_two_uses_requested_model_and_retains_every_key() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Claude, "work");
    write_private(
        &account.native_dir.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"claude@example.test","organizationUuid":"org-test"},"hasCompletedOnboarding":true}"#,
    );
    let opus = fix.report(&["status", "--json", "--model", "claude-opus-5-5", "claude"]);
    assert_keys(
        &opus,
        &[
            "schema_version",
            "generated_at",
            "evaluated_model",
            "providers",
            "accounts",
        ],
    );
    assert_eq!(opus["schema_version"], 2);
    assert_eq!(opus["evaluated_model"], "opus");
    let generated = opus["generated_at"].as_str().unwrap();
    assert_eq!(generated.len(), 20);
    assert!(generated.ends_with('Z'));
    assert_keys(&opus["providers"][0], &["provider", "status", "error"]);
    assert!(opus["providers"][0]["error"].is_null());
    let row = &opus["accounts"][0];
    assert_keys(
        row,
        &[
            "provider",
            "account",
            "email",
            "org_uuid",
            "state",
            "launchable",
            "evaluated_model",
            "headroom_percent",
            "reason",
            "available_at",
            "observed_at",
            "next_probe_at",
            "login_expires_at",
            "auth_status",
            "reset_credits",
            "credits_balance",
            "on_credits",
            "windows",
            "last_good_windows",
            "known_exhausted",
        ],
    );
    assert_eq!(row["state"], "exhausted");
    assert_eq!(row["launchable"], false);
    assert_eq!(row["evaluated_model"], "opus");
    assert_eq!(row["available_at"], "2099-01-01T00:00:00Z");
    assert_eq!(row["auth_status"], "ok");
    assert_eq!(row["email"], "claude@example.test");
    assert_eq!(row["org_uuid"], "org-test");
    assert_keys(
        &row["windows"][0],
        &[
            "label",
            "used_percent",
            "remaining_percent",
            "exhausted",
            "resets_at",
            "unavailable",
            "stale_display",
        ],
    );
    assert_eq!(row["last_good_windows"], json!([]));
    let sonnet = fix.report(&["status", "claude", "--model", "sonnet", "--json"]);
    assert_eq!(sonnet["evaluated_model"], "sonnet");
    let row = &sonnet["accounts"][0];
    assert_eq!(row["state"], "available");
    assert_eq!(row["launchable"], true);
    assert_eq!(row["headroom_percent"], 75.0);
    assert!(row["available_at"].is_null());
}

#[test]
fn launch_chooses_highest_headroom_and_status_shows_codex_email() {
    let fix = Fixture::new();
    fix.account(Provider::Codex, "work");
    let best = fix.account(Provider::Codex, "better");
    fix.account(Provider::Codex, "exhausted");
    let output = fix
        .command(&["codex", "resume", "session", "--", "prompt with spaces"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert_eq!(
        fix.native_args(),
        ["resume", "session", "--", "prompt with spaces"]
    );
    assert!(
        fix.captured("env")
            .contains(&format!("CODEX_HOME={}\n", best.native_dir.display()))
    );
    let report = fix.report(&["status", "--json", "codex"]);
    let rows = report["accounts"].as_array().unwrap();
    assert_eq!(rows[0]["email"], "codex@example.test");
    assert_eq!(rows[0]["state"], "available");
    assert_eq!(rows[0]["headroom_percent"], 90.0);
    assert_eq!(rows[1]["state"], "exhausted");
    assert!(rows[1]["available_at"].is_string());
    let output = fix.command(&["status", "codex"]).output().unwrap();
    assert_code(&output, 0);
    let text = String::from_utf8(output.stdout).unwrap();
    for cell in ["codex", "codex@example.test", "WEEKLY", "5H", "90%", "0%"] {
        assert!(text.contains(cell), "{text}");
    }
}

#[test]
fn usage_errors_return_two_before_opening_the_store() {
    let fix = Fixture::new();
    for args in [
        &["doctor", "other"][..],
        &["login", "claude"][..],
        &["login", "codex", "invalid/name"][..],
        &["login", "claude", "work", "--device"][..],
        &["codex", "--account"][..],
        &["status", "--model"][..],
        &["status", "--model", "unknown"][..],
        &["status", "--model", "opus", "--model", "sonnet"][..],
        &["status", "--watch", "--model", "opus"][..],
        &["status", "--watch", "--json"][..],
        &["status", "claude", "--refresh", "--watch"][..],
        &["status", "--watch", "--watch"][..],
        &["status", "--json", "--json"][..],
        &["status", "--unexpected"][..],
        &["status", "claude", "codex"][..],
        &["daemon", "other"][..],
        &["snapshot", "export", "extra"][..],
        &["snapshot", "import"][..],
        &["snapshot", "import", "file", "--hold"][..],
        &["snapshot", "import", "file", "--hold", "-1"][..],
        &["mcp", "login"][..],
        &["unknown"][..],
    ] {
        let output = fix
            .command(args)
            .env("XDG_DATA_HOME", "invalid-relative-store")
            .output()
            .unwrap();
        assert_code(&output, 2);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with("codator: invalid command:"));
        assert!(stderr.contains("Usage:"), "{stderr}");
    }
    for args in [
        &[][..],
        &["--help"][..],
        &["help"][..],
        &["mcp", "login", "-h"][..],
        &["mcp", "login", "server", "--help"][..],
    ] {
        assert_code(&fix.command(args).output().unwrap(), 0);
    }
}

#[test]
fn cdx_mcp_login_rewrites_to_codator_with_the_account() {
    let fix = Fixture::new();
    fix.account(Provider::Codex, "work");
    symlink(BINARY, fix.bin.join("codator")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/cdx");
    let output = fix
        .command_from("/bin/sh", &[])
        .arg(script)
        .args([
            "--account",
            "work",
            "mcp",
            "login",
            "fixture",
            "--timeout",
            "bogus",
        ])
        .output()
        .unwrap();
    assert_code(&output, 2);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid command: invalid MCP login options"),
        "{stderr}"
    );
    assert!(stderr.contains("Usage:"), "{stderr}");
    assert!(!fix.root.join("native.argv").exists());
}

#[test]
fn doctor_checks_local_prerequisites_before_store_setup() {
    let fix = Fixture::new();
    let missing_store = fix.root.join("doctor-store");
    let output = fix
        .command(&["doctor", "claude"])
        .env("XDG_DATA_HOME", &missing_store)
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(!missing_store.exists());
    assert!(String::from_utf8_lossy(&output.stdout).contains("claude: installed"));
    let output = fix
        .command(&["doctor", "codex"])
        .env("PATH", &missing_store)
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stdout).contains("missing native CLI"));
    if cfg!(target_os = "linux") {
        fix.script("bwrap", "exit 0");
        let output = fix
            .command(&["doctor", "codex"])
            .env("PATH", &fix.bin)
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert!(String::from_utf8_lossy(&output.stdout).contains("sandbox ready"));
        fix.script("bwrap", "exit 1");
        let output = fix
            .command(&["doctor", "codex"])
            .env("PATH", &fix.bin)
            .output()
            .unwrap();
        assert_code(&output, 1);
        assert!(String::from_utf8_lossy(&output.stdout).contains("sandbox blocked"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn launch_signals_cancel_the_probe_group_and_release_the_lock() {
    for signal in [Signal::INT, Signal::TERM, Signal::HUP] {
        let fix = Fixture::new();
        let account = fix.account(Provider::Codex, "work");
        fs::write(account.native_dir.join(".hold-probe"), "").unwrap();
        let mut child = Running::start(&mut fix.command(&["codex", "--account", "work", "exec"]));
        let processes = account.native_dir.join(".probe-processes");
        wait_for(&processes);
        child.signal(signal);
        assert_eq!(child.wait().code(), Some(1));
        assert_lock_released(&fix.store, Provider::Codex, "work");
        assert!(!fix.root.join("native.argv").exists());
        assert_processes_stopped(&processes);
    }
}

#[cfg(target_os = "linux")]
fn assert_processes_stopped(processes: &Path) {
    for pid in fs::read_to_string(processes).unwrap().split_whitespace() {
        let deadline = Instant::now() + Duration::from_secs(3);
        while fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, fields)| !fields.starts_with('Z'))
        }) {
            assert!(
                Instant::now() < deadline,
                "probe process {pid} survived cancellation"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn codex_status_reports_credits_only_when_present() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "work");
    fs::write(account.native_dir.join(".on-credits"), "").unwrap();
    let report = fix.report(&["status", "--json", "codex"]);
    let row = &report["accounts"][0];
    assert_eq!(row["state"], "available");
    assert_eq!(row["launchable"], true);
    assert_eq!(row["headroom_percent"], 0.0);
    assert_eq!(row["on_credits"], true);
    assert_eq!(row["credits_balance"], "100.00");
    assert_eq!(row["reset_credits"], 0);
    assert!(row["available_at"].is_null());
    let output = fix.command(&["codex", "exec"]).output().unwrap();
    assert_code(&output, 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("(on credits)"));

    fs::remove_file(account.native_dir.join(".on-credits")).unwrap();
    let report = fix.report(&["status", "--json", "codex"]);
    let row = &report["accounts"][0];
    assert_eq!(row["on_credits"], false);
    assert_eq!(row["reset_credits"], 2);
    assert!(row["credits_balance"].is_null());
}

#[test]
fn claude_status_retains_display_only_windows_after_forced_rate_limit() {
    use time::format_description::well_known::Rfc3339;
    use time::{Duration as SignedDuration, OffsetDateTime};

    let fix = Fixture::new();
    let account = fix.account(Provider::Claude, "work");
    let status = &["status", "--json", "claude", "--model", "sonnet"];
    let result = fix.report(status);
    assert_eq!(result["accounts"][0]["launchable"], true);

    let state_io = fix.store.state_io();
    let lock = fix.store.lock(Provider::Claude, "work").unwrap();
    let Loaded::Valid(mut state) = state_io.load(&account).unwrap() else {
        panic!("missing Claude cache")
    };
    let section = state.probe.as_mut().unwrap();
    for field in ["attempted_at", "subscription_until", "next_probe_at"] {
        let at = OffsetDateTime::parse(section[field].as_str().unwrap(), &Rfc3339).unwrap();
        section[field] = json!((at - SignedDuration::seconds(11)).format(&Rfc3339).unwrap());
    }
    state_io.store(&account, &state).unwrap();
    lock.release().unwrap();

    fs::write(account.native_dir.join(".rate-limit"), "").unwrap();
    let result = fix.report(&[
        "status",
        "--refresh",
        "--json",
        "claude",
        "--model",
        "sonnet",
    ]);
    let row = &result["accounts"][0];
    assert_eq!(row["launchable"], false);
    assert_eq!(row["state"], "unknown");
    assert!(row["available_at"].is_null());
    assert_eq!(row["last_good_windows"][0]["stale_display"], true);
    assert_keys(
        &row["known_exhausted"][0],
        &["scope", "until", "observed_at"],
    );
    assert!(!result.to_string().contains("synthetic-secret"));
}

#[test]
fn auth_rejection_requires_force_past_the_refresh_fence() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "work");
    let fails = account.native_dir.join(".auth-fails");
    fs::write(&fails, "").unwrap();
    let status = &["status", "--json", "codex"];
    let result = fix.report(status);
    let expired = &result["accounts"][0];
    assert_eq!(expired["auth_status"], "auth_expired");
    assert_eq!(expired["launchable"], false);
    assert!(expired["available_at"].is_null());
    assert!(!result.to_string().contains("synthetic-secret"));
    fs::remove_file(fails).unwrap();
    assert_eq!(
        fix.report(status)["accounts"][0]["auth_status"],
        "auth_expired"
    );
    let forced = &["status", "codex", "--refresh", "--json"];
    assert_eq!(
        fix.report(forced)["accounts"][0]["auth_status"],
        "auth_expired"
    );

    let count = account.native_dir.join(".probe-count");
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 1);
    let lock = fix.store.lock(Provider::Codex, "work").unwrap();
    let io = fix.store.state_io();
    let Loaded::Valid(mut state) = io.load(&account).unwrap() else {
        panic!("missing auth state")
    };
    let section = state.probe.as_mut().unwrap();
    section["attempted_at"] = json!("2020-01-01T00:00:00Z");
    section["next_probe_at"] = Value::Null;
    io.store(&account, &state).unwrap();
    lock.release().unwrap();

    let result = fix.report(forced);
    let row = &result["accounts"][0];
    assert_eq!(row["auth_status"], "ok");
    assert_eq!(row["launchable"], true);
    assert_eq!(fs::read_to_string(count).unwrap().lines().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_finishes_or_cancels_the_sandbox_process_group() {
    for cancel in [false, true] {
        let fix = Fixture::new();
        let marker = fix.root.join("sandbox-processes");
        let body = format!(
            "/bin/sleep 600 &\nprintf '%s %s\\n' \"$$\" \"$!\" > '{0}.tmp'\n/bin/mv '{0}.tmp' '{0}'\n{1}",
            marker.display(),
            if cancel { "wait" } else { "exit 0" },
        );
        fix.script("bwrap", &body);
        let mut child = Running::start(&mut fix.command(&["doctor", "codex"]));
        wait_for(&marker);
        if cancel {
            child.signal(Signal::TERM);
        }
        assert_eq!(child.wait().code(), Some(i32::from(cancel)));
        assert_processes_stopped(&marker);
        assert!(!fix.root.join("native.argv").exists());
    }
}

#[test]
fn unsafe_profiles_and_provider_directories_are_reported() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "work");
    fs::set_permissions(&account.native_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let report = fix.report(&["status", "--json"]);
    assert_eq!(report["providers"][0]["status"], "ok");
    assert_eq!(report["providers"][1]["status"], "no_accounts");
    assert_eq!(report["accounts"][0]["state"], "unknown");
    assert_eq!(report["accounts"][0]["reason"], "unsafe profile directory");
    assert!(report["accounts"][0]["available_at"].is_null());
    assert_eq!(report["accounts"][0]["launchable"], false);
    let root = fix.store.root().join("codex");
    fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
    let report = fix.report(&["status", "--json", "codex"]);
    assert_eq!(report["providers"][0]["status"], "unavailable");
    assert!(report["providers"][0]["error"].is_string());
    assert_eq!(report["accounts"], json!([]));
}

#[test]
fn store_home_fallback_and_native_login_unsafe_state_refusal() {
    let fix = Fixture::new();
    let output = fix
        .command(&["status", "--json"])
        .env("XDG_DATA_HOME", "")
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(fix.home.join(".local/share/codator").is_dir());
    let output = fix
        .command(&["status", "--json"])
        .env("XDG_DATA_HOME", "")
        .env("HOME", "relative")
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("HOME must be set to an absolute path")
    );

    let account = fix.account(Provider::Codex, "work");
    let other = fix.root.join("unrelated");
    write_private(&other, "unrelated");
    symlink(&other, account.account_dir.join("state-v2.json")).unwrap();
    let output = fix.command(&["login", "codex", "work"]).output().unwrap();
    assert_code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot safely invalidate"));
    assert!(!fix.root.join("native.argv").exists());
    assert_eq!(fs::read_to_string(other).unwrap(), "unrelated");
    assert_lock_released(&fix.store, Provider::Codex, "work");
}

#[test]
fn claude_auto_selection_uses_the_native_model_flag_and_preserves_args() {
    let fix = Fixture::new();
    let opus = fix.account(Provider::Claude, "opus");
    let sonnet = fix.account(Provider::Claude, "sonnet");
    for (model, selected) in [("opus", opus), ("sonnet", sonnet)] {
        let native = ["--model", model, "--", "prompt with spaces"];
        let output = fix.command(&["claude"]).args(native).output().unwrap();
        assert_code(&output, 0);
        assert!(fix.captured("env").contains(&format!(
            "CLAUDE_CONFIG_DIR={}\n",
            selected.native_dir.display()
        )));
        assert_eq!(fix.native_args(), native);
        assert_eq!(fix.captured("cwd").trim(), fix.caller.to_str().unwrap());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn launch_and_login_preserve_inherited_ignored_signals() {
    for args in [
        ["codex", "--account", "work", "exec"],
        ["login", "codex", "work", "--"],
    ] {
        let fix = Fixture::new();
        fix.account(Provider::Codex, "work");
        let mask_capture = r#"grep '^SigIgn:' /proc/$$/status > "$CAPTURE_PREFIX.ignored""#;
        fix.script("codex", &format!("{CODEX}\n{mask_capture}\n{CAPTURE}"));
        let output = fix
            .command_from(
                "/bin/sh",
                &[
                    "-c",
                    r#"trap '' HUP INT TERM; exec "$@""#,
                    "fixture",
                    BINARY,
                ],
            )
            .args(args)
            .output()
            .unwrap();
        assert_code(&output, 0);
        let disposition = fix.captured("ignored");
        let mask =
            u64::from_str_radix(disposition.strip_prefix("SigIgn:").unwrap().trim(), 16).unwrap();
        for signal in [Signal::HUP, Signal::INT, Signal::TERM] {
            assert_ne!(
                mask & (1 << (signal.as_raw() - 1)),
                0,
                "{args:?}: {disposition}"
            );
        }
    }
}

#[test]
fn login_clears_corrupt_and_unknown_schema_state_before_the_next_probe() {
    for old_state in ["not JSON", r#"{"schema_version":99,"provider":"claude"}"#] {
        let fix = Fixture::new();
        let account = fix.account(Provider::Claude, "work");
        let state_path = account.account_dir.join("state-v2.json");
        write_private(&state_path, old_state);
        assert_code(
            &fix.command(&["login", "claude", "work"]).output().unwrap(),
            0,
        );
        assert!(!state_path.exists());
        assert_code(
            &fix.command(&["claude", "--account", "work", "--model", "sonnet"])
                .output()
                .unwrap(),
            0,
        );
        assert_eq!(
            fs::read_to_string(account.native_dir.join(".probe-count")).unwrap(),
            "probe\n"
        );
    }
}

#[test]
fn native_mcp_launch_warns_and_continues_after_config_sharing_failure() {
    let fix = Fixture::new();
    for provider in [Provider::Codex, Provider::Claude] {
        fix.account(provider, "work");
        let output = fix
            .command(&[provider.as_str(), "--model", "sonnet", "mcp", "list"])
            .env("HOME", "relative")
            .output()
            .unwrap();
        assert_code(&output, 0);
        assert!(String::from_utf8_lossy(&output.stderr).contains(&format!(
            "warning: some {provider} configuration is not shared"
        )));
        assert_eq!(fix.native_args(), ["--model", "sonnet", "mcp", "list"]);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn claude_expiry_uses_native_login_even_with_stale_file() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Claude, "work");
    write_private(
        &account.native_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"refreshTokenExpiresAt":1001}}"#,
    );
    let auth = r#"
if [ "$*" = 'auth status --json' ]; then
    [ "$PWD" = "$CLAUDE_CONFIG_DIR" ] && [ "$PWD" = "$CLAUDE_SECURESTORAGE_CONFIG_DIR" ] || exit 1
    printf '%s\n' '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max","loginExpiresAt":"2099-01-17T12:12:16.736Z"}'
    exit 0
fi
"#;
    fix.script("claude", &format!("{CLAUDE}\n{auth}\n{CAPTURE}"));
    let status = &["status", "--json", "--model", "sonnet", "claude"];
    assert_eq!(
        fix.report(status)["accounts"][0]["login_expires_at"],
        "2099-01-17T12:12:16Z"
    );
    let lock = fix.store.lock(Provider::Claude, "work").unwrap();
    let busy = fix.report(status);
    assert_eq!(busy["accounts"][0]["state"], "busy");
    assert!(busy["accounts"][0]["login_expires_at"].is_null());
    lock.release().unwrap();
    let doctor = fix.command(&["doctor", "claude"]).output().unwrap();
    assert_code(&doctor, 0);
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("login expires in"));
    let launch = fix
        .command(&["claude", "--account", "work", "--model", "sonnet"])
        .output()
        .unwrap();
    assert_code(&launch, 0);
    assert!(!String::from_utf8_lossy(&launch.stderr).contains("login expired"));
    fix.script("claude", &format!("{CLAUDE}\nexit 1"));
    assert!(fix.report(status)["accounts"][0]["login_expires_at"].is_null());
}

#[test]
fn claude_config_json_setup_recovery() {
    assert_claude_setup_recovery(".config.json");
}

#[test]
fn claude_dot_claude_json_setup_recovery() {
    assert_claude_setup_recovery(".claude.json");
}

fn assert_claude_setup_recovery(name: &str) {
    let fix = Fixture::new();
    let account = fix.account(Provider::Claude, "work");
    let config = json!({"oauthAccount":{"emailAddress":"setup@example.test"},"custom":{"value":7}});
    write_private(&account.native_dir.join(name), &config.to_string());
    let fallback = account.native_dir.join(".claude.json");
    let untouched = r#"{"oauthAccount":{"emailAddress":"fallback@example.test"}}"#;
    if name == ".config.json" {
        write_private(&fallback, untouched);
    }
    let setup = r#"
if [ "$*" = 'auth status --json' ]; then
    printf '%s\n' '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}'
    exit 0
fi
cat "$CLAUDE_CONFIG_DIR/__CONFIG__" > "$CAPTURE_PREFIX.config"
"#.replace("__CONFIG__", name);
    fix.script("claude", &format!("{CLAUDE}\n{setup}\n{CAPTURE}"));
    let output = fix
        .command(&["claude", "--account", "work", "--model", "sonnet"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let mut expected = config;
    expected["hasCompletedOnboarding"] = json!(true);
    let captured: Value = serde_json::from_str(&fix.captured("config")).unwrap();
    assert_eq!(captured, expected);
    if name == ".config.json" {
        assert_eq!(fs::read_to_string(fallback).unwrap(), untouched);
    }
}

#[test]
fn share_config_before_account_lock_and_exec() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Claude, "work");
    let profile = account.native_dir.join("settings.json");
    let shared = fix.home.join(".claude/settings.json");
    fs::create_dir(shared.parent().unwrap()).unwrap();
    write_private(&shared, r#"{"model":"sonnet","shared":true}"#);
    write_private(&profile, r#"{"model":"opus","profile":true}"#);
    let launch = ["claude", "--account", "work", "--model", "sonnet"];
    let lock = fix.store.lock(Provider::Claude, "work").unwrap();
    let output = fix
        .command(&launch)
        .env("CODATOR_TEST_LOCK_WAIT_MS", "0")
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("account is busy"));
    assert_eq!(fs::read_link(&profile).unwrap(), shared);
    assert!(!fix.root.join("native.argv").exists());
    lock.release().unwrap();

    let capture = r#"cat "$CLAUDE_CONFIG_DIR/settings.json" > "$CAPTURE_PREFIX.config""#;
    fix.script("claude", &format!("{CLAUDE}\n{capture}\n{CAPTURE}"));
    assert_code(&fix.command(&launch).output().unwrap(), 0);
    let at_exec: Value = serde_json::from_str(&fix.captured("config")).unwrap();
    assert_eq!(
        at_exec,
        json!({"model":"sonnet","profile":true,"shared":true})
    );
}

#[test]
fn codex_mcp_sharing_before_exec_and_login_holds_account_lock() {
    const INITIAL: &str = r#"{"mcp_oauth_credentials_store":"keyring","mcp_servers":{"fixture":{"url":"https://mcp.example.test/initial"}}}"#;
    const UPDATED: &str = r#"{"mcp_oauth_credentials_store":"keyring","mcp_servers":{"fixture":{"url":"https://mcp.example.test/updated"}}}"#;
    let fix = Fixture::new();
    let source = fix.account(Provider::Codex, "source");
    let work = fix.account(Provider::Codex, "work");
    for account in [&source, &work] {
        write_private(&account.native_dir.join("config.toml"), INITIAL);
    }
    let mcp = r#"
if [ "$1" = app-server ]; then
    config="$CODEX_HOME/config.toml"
    while IFS= read -r line; do
        id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
        case "$line" in
            *'"method":"initialize"'*)
                printf '{"id":%s,"result":{"codexHome":"%s"}}\n' "$id" "$CODEX_HOME"
                ;;
            *'"method":"config/read"'*)
                printf '{"id":%s,"result":{"layers":[{"name":{"type":"user","file":"%s"},"version":"fixture-v1","config":%s}]}}\n' "$id" "$config" "$(cat "$config")"
                ;;
            *'"method":"config/batchWrite"'*)
                case "$line" in
                    *'https://mcp.example.test/updated'*'"expectedVersion":"fixture-v1"'*) ;;
                    *) exit 98 ;;
                esac
                printf '%s' '__UPDATED__' > "$config"
                printf '{"id":%s,"result":{"status":"ok"}}\n' "$id"
                ;;
            *'"method":"mcpServer/oauth/login"'*)
                printf '{"id":%s,"result":{"authorizationUrl":"https://oauth.example.test/authorize"}}\n' "$id"
                touch "$CODEX_HOME/.oauth-ready"
                tries=0
                until [ -e "$CODEX_HOME/.oauth-complete" ]; do
                    tries=$((tries+1))
                    [ "$tries" -lt 250 ] || exit 99
                    sleep 0.02
                done
                printf '%s\n' '{"method":"mcpServer/oauthLogin/completed","params":{"name":"fixture","success":true}}'
                ;;
        esac
    done
    exit 0
fi
"#.replace("__UPDATED__", UPDATED);
    let capture = r#"cat "$CODEX_HOME/config.toml" > "$CAPTURE_PREFIX.config""#;
    fix.script("codex", &format!("{mcp}\n{CODEX}\n{capture}\n{CAPTURE}"));
    assert_code(&fix.command(&["mcp", "share"]).output().unwrap(), 0);
    write_private(&source.native_dir.join("config.toml"), UPDATED);
    let launch = ["codex", "--account", "work", "mcp", "list"];
    // Keep distinct configs in this fixture so MCP must update the selected profile.
    let lock = fix.store.lock(Provider::Codex, "work").unwrap();
    let output = fix
        .command(&launch)
        .env("HOME", "relative")
        .output()
        .unwrap();
    assert_code(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot synchronize MCP settings"));
    assert!(!fix.root.join("native.argv").exists());
    lock.release().unwrap();
    assert_code(
        &fix.command(&launch)
            .env("HOME", "relative")
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(fix.captured("config"), UPDATED);

    let mut login = Running::start(
        fix.command(&[
            "mcp",
            "login",
            "fixture",
            "--account",
            "work",
            "--timeout",
            "5s",
        ])
        .stdin(Stdio::piped()),
    );
    wait_for(&work.native_dir.join(".oauth-ready"));
    assert!(matches!(
        fix.store.lock(Provider::Codex, "work"),
        Err(LockError::Busy)
    ));
    fs::write(work.native_dir.join(".oauth-complete"), "").unwrap();
    assert!(login.wait().success());
    assert_lock_released(&fix.store, Provider::Codex, "work");
}

#[cfg(target_os = "linux")]
#[test]
fn lost_prepare_reply_reconciles_a_spent_token_under_the_account_lock() {
    use codator_core::cancel::Cancel;
    use codator_ipc::{Address, Hello, LaunchCandidate, QuotaSummary, Reply, Request, Wire};
    use std::os::unix::net::UnixListener;

    let fix = Fixture::new();
    let account = fix.account(Provider::Claude, "work");
    let address = Address::new(fix.store.root(), None).unwrap();
    let server = UnixListener::bind(&address.socket).unwrap();
    server.set_nonblocking(true).unwrap();
    let request = || {
        let deadline = Instant::now() + Duration::from_secs(2);
        let stream = loop {
            match server.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(err) => panic!("mock daemon accept: {err}"),
            }
        };
        let mut wire = Wire::new(stream, deadline, &Cancel::new()).unwrap();
        assert_eq!(
            wire.receive::<Hello>().unwrap(),
            Hello::new(&address.store_root)
        );
        wire.send(&Hello::new(&address.store_root)).unwrap();
        (wire.receive::<Request>().unwrap(), wire)
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (select, mut wire) = request();
            assert!(matches!(
                select,
                Request::Select {
                    provider: Provider::Claude,
                    ..
                }
            ));
            wire.send(&Reply::Select {
                candidates: vec![LaunchCandidate {
                    account: account.name.clone(),
                    native_dir: account.native_dir.clone(),
                    quota: QuotaSummary {
                        known: true,
                        on_credits: false,
                        headroom_percent: Some(50.0),
                    },
                }],
            })
            .unwrap();
            drop(wire);
            let (prepare, _wire) = request();
            assert!(matches!(prepare, Request::PrepareLaunch { account } if account == "work"));
            let _lock = fix.store.lock(Provider::Claude, "work").unwrap();
            let mut state = StateV2::new(Provider::Claude);
            state.auth = Some(AuthState {
                status: AuthStatus::Ok,
                since: "2026-01-01T00:00:00Z".into(),
                credential_fp: None,
                struck_fp: None,
                pending_refresh_fp: Some("fixture-pending".into()),
                extra: Default::default(),
            });
            fix.store.state_io().store(&account, &state).unwrap();
            // Drop the flock and disconnect before sending PrepareLaunch's reply.
        });
        let output = fix
            .command(&["claude", "--account", "work", "--model", "sonnet"])
            .env_remove("CODATOR_NO_DAEMON")
            .env("CODATOR_NO_SPAWN", "1")
            .output()
            .unwrap();
        assert_code(&output, 1);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("cannot verify Claude refresh outcome"),
            "{output:?}"
        );
        assert!(!account.native_dir.join(".probe-count").exists());
        assert!(!fix.root.join("native.argv").exists());
    });
    assert_lock_released(&fix.store, Provider::Claude, "work");
}

fn snapshot_time(at: std::time::SystemTime) -> String {
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};
    OffsetDateTime::from(at).format(&Rfc3339).unwrap()
}

fn claude_snapshot_account(fix: &Fixture, name: &str, email: &str, org_uuid: &str) -> Account {
    let account = fix.account(Provider::Claude, name);
    write_private(
        &account.native_dir.join(".config.json"),
        &json!({"hasCompletedOnboarding": true,
                "oauthAccount": {"emailAddress": email, "organizationUuid": org_uuid},
                "fixtureToken": "synthetic-token-never-export"})
        .to_string(),
    );
    account
}

fn snapshot_row(
    email: &str,
    observed: std::time::SystemTime,
    resets: std::time::SystemTime,
) -> Value {
    json!({
        "provider": "claude",
        "identity": {"email": email, "org_uuid": "test-org"},
        "observed_at": snapshot_time(observed),
        "resets_at": snapshot_time(resets),
        "windows": [
            {"kind": "session", "used_percent": 20.0, "resets_at": snapshot_time(resets)},
            {"kind": "fable", "used_percent": 20.0, "resets_at": snapshot_time(resets)}
        ]
    })
}

fn snapshot_file(fix: &Fixture, rows: Vec<Value>) -> PathBuf {
    let path = fix.root.join("snapshot.json");
    fs::write(
        &path,
        json!({"schema_version": 1, "accounts": rows}).to_string(),
    )
    .unwrap();
    path
}

fn snapshot_import(fix: &Fixture, path: &Path, hold: Option<&str>) -> Output {
    let mut command = fix.command(&["snapshot", "import"]);
    command.arg(path);
    if let Some(hold) = hold {
        command.args(["--hold", hold]);
    }
    command.output().unwrap()
}

fn snapshot_state(account: &Account) -> Value {
    serde_json::from_slice(&fs::read(account.account_dir.join("state-v2.json")).unwrap()).unwrap()
}

#[test]
fn snapshot_round_trips_claude_and_codex_by_identity() {
    let source = Fixture::new();
    claude_snapshot_account(
        &source,
        "source-private-label",
        "person@example.test",
        "test-org",
    );
    source.account(Provider::Claude, "no-identity");
    source.account(Provider::Codex, "source-codex-private-label");
    source.report(&["status", "--json", "claude"]);
    claude_snapshot_account(
        &source,
        "no-observation",
        "missing@example.test",
        "test-org",
    );

    let output = source.command(&["snapshot", "export"]).output().unwrap();
    assert_code(&output, 0);
    assert!(output.stderr.is_empty());
    let json = String::from_utf8(output.stdout).unwrap();
    for secret in [
        "source-private-label",
        "source-codex-private-label",
        "synthetic-token-never-export",
        source.root.to_str().unwrap(),
        "no-observation",
        "no-identity",
        "\"label\"",
        "\"auth\"",
        "\"denials\"",
    ] {
        assert!(!json.contains(secret), "{secret} appeared in {json}");
    }
    let payload: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(payload["schema_version"], 1);
    let rows = payload["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]["identity"],
        json!({"email": "codex@example.test", "org_uuid": null})
    );
    assert_eq!(
        rows[1]["identity"],
        json!({"email": "person@example.test", "org_uuid": "test-org"})
    );

    let dest = Fixture::new();
    let claude = claude_snapshot_account(
        &dest,
        "other-local-label",
        "person@example.test",
        "test-org",
    );
    write_private(
        &claude.native_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture-access","refreshToken":"fixture-refresh"}}"#,
    );
    let codex = dest.account(Provider::Codex, "other-codex-local-label");
    let path = dest.root.join("source-snapshot.json");
    fs::write(&path, json).unwrap();
    let imported = snapshot_import(&dest, &path, None);
    assert_code(&imported, 0);
    assert_eq!(String::from_utf8(imported.stdout).unwrap(), "imported 2\n");

    for (account, row) in [(&codex, &rows[0]), (&claude, &rows[1])] {
        let state = snapshot_state(account);
        assert_eq!(state["imported_snapshot"]["row"], *row);
        assert!(state.get("auth").is_none());
        assert!(state.get("probe").is_none());
    }
    let repeated = snapshot_import(&dest, &path, None);
    assert_code(&repeated, 0);
    assert_eq!(
        String::from_utf8(repeated.stdout).unwrap(),
        "imported 0\nskipped:not_newer 2\n"
    );

    let status = dest.report(&["status", "--json", "--model", "sonnet", "claude"]);
    let row = &status["accounts"][0];
    assert_eq!(
        row["windows"][0]["used_percent"],
        rows[1]["windows"][0]["used_percent"]
    );
    assert_eq!(row["launchable"], true);
    assert!(!claude.native_dir.join(".probe-count").exists());
    let launch = dest
        .command(&["claude", "--model", "sonnet"])
        .output()
        .unwrap();
    assert_code(&launch, 0);
    assert_eq!(dest.native_args(), ["--model", "sonnet"]);
    assert!(!claude.native_dir.join(".probe-count").exists());
    assert!(snapshot_state(&claude).get("probe").is_none());
}

fn codex_snapshot_row() -> Value {
    let now = std::time::SystemTime::now();
    json!({
        "provider": "codex",
        "identity": {"email": "codex@example.test", "org_uuid": null},
        "observed_at": snapshot_time(now - Duration::from_secs(1)),
        "resets_at": snapshot_time(now + Duration::from_secs(600)),
        "windows": [
            {"used_percent": 10.0, "resets_at": snapshot_time(now + Duration::from_secs(600))}
        ]
    })
}

#[test]
fn fresh_codex_import_does_not_override_exhausted_live_selection() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "exhausted");
    let path = snapshot_file(&fix, vec![codex_snapshot_row()]);
    assert_code(&snapshot_import(&fix, &path, None), 0);
    assert!(snapshot_state(&account).get("imported_snapshot").is_some());
    let probes = account.native_dir.join(".probe-count");
    write_private(&probes, "");
    let launch = fix.command(&["codex"]).output().unwrap();
    assert_code(&launch, 1);
    assert!(
        String::from_utf8(launch.stderr)
            .unwrap()
            .contains("no eligible codex accounts")
    );
    assert_eq!(fs::read_to_string(probes).unwrap(), "probe\n");
    assert!(!fix.root.join("native.ready").exists());
}

#[test]
fn snapshot_import_skips_busy_codex_before_starting_native() {
    let fix = Fixture::new();
    let account = fix.account(Provider::Codex, "busy");
    let probes = account.native_dir.join(".probe-count");
    write_private(&probes, "prior probe\n");
    let _lock = fix.store.lock(account.provider, &account.name).unwrap();
    let path = snapshot_file(&fix, vec![codex_snapshot_row()]);

    let output = snapshot_import(&fix, &path, None);
    assert_code(&output, 0);
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("skipped:busy 1\n")
    );
    assert_eq!(fs::read_to_string(probes).unwrap(), "prior probe\n");
    assert!(!account.account_dir.join("state-v2.json").exists());
}

#[test]
fn snapshot_import_reports_unmatched_duplicate_older_and_busy_accounts() {
    let fix = Fixture::new();
    claude_snapshot_account(&fix, "duplicate-a", "duplicate@example.test", "test-org");
    claude_snapshot_account(&fix, "duplicate-b", "duplicate@example.test", "test-org");
    let other_org = claude_snapshot_account(&fix, "other-org", "unknown@example.test", "other-org");
    let older =
        claude_snapshot_account(&fix, "has-current-quota", "older@example.test", "test-org");
    let busy = claude_snapshot_account(&fix, "busy-local", "busy@example.test", "test-org");
    let now = std::time::SystemTime::now();
    let before = now - Duration::from_secs(30);
    let resets = now + Duration::from_secs(600);
    fix.report(&["status", "--json", "claude"]);
    let older_state = fs::read(older.account_dir.join("state-v2.json")).unwrap();
    let other_state = fs::read(other_org.account_dir.join("state-v2.json")).unwrap();
    let busy_state = fs::read(busy.account_dir.join("state-v2.json")).unwrap();
    let lock = fix.store.lock(busy.provider, &busy.name).unwrap();

    let rows = ["unknown", "duplicate", "older", "busy"]
        .map(|local| snapshot_row(&format!("{local}@example.test"), before, resets));
    let path = snapshot_file(&fix, rows.into());
    let output = snapshot_import(&fix, &path, None);
    assert_code(&output, 0);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "imported 0\nrejected:duplicate_identity 1\nskipped:busy 1\nskipped:not_newer 1\nskipped:unknown_identity 1\n"
    );
    assert!(matches!(
        fix.store.lock(busy.provider, &busy.name),
        Err(LockError::Busy)
    ));
    drop(lock);
    for (account, original) in [
        (older, older_state),
        (other_org, other_state),
        (busy, busy_state),
    ] {
        assert_eq!(
            fs::read(account.account_dir.join("state-v2.json")).unwrap(),
            original
        );
    }
    assert_eq!(fix.store.accounts(Provider::Claude).unwrap().len(), 5);
}

#[test]
fn snapshot_import_preserves_auth_reservations_denials_and_extensions() {
    let fix = Fixture::new();
    let now = std::time::SystemTime::now();
    let observed = now - Duration::from_secs(1);
    let resets = now + Duration::from_secs(600);
    let mut rows = Vec::new();
    let mut before = Vec::new();
    for (name, status) in [
        ("dead", Some(AuthStatus::AuthDead)),
        ("unknown", Some(AuthStatus::FateUnknown)),
        ("reserved", None),
        ("normal", Some(AuthStatus::Ok)),
    ] {
        let email = format!("{name}@example.test");
        let account = claude_snapshot_account(&fix, name, &email, "test-org");
        rows.push(snapshot_row(&email, observed, resets));
        let mut state = StateV2::new(Provider::Claude);
        state.auth = status.map(|status| AuthState {
            status,
            since: snapshot_time(now),
            credential_fp: Some("local-fingerprint".into()),
            struck_fp: (status == AuthStatus::AuthDead).then(|| "local-struck".into()),
            pending_refresh_fp: (status == AuthStatus::FateUnknown).then(|| "local-pending".into()),
            extra: Default::default(),
        });
        state.probe = Some(json!({
            "outcome": if status.is_none() { "reserved" } else { "transport" },
            "attempted_at": snapshot_time(now - Duration::from_secs(2)),
            "next_probe_at": snapshot_time(now + Duration::from_secs(58)),
            "observed_at": null,
            "denials": [{"scope": "all", "until": snapshot_time(resets), "observed_at": snapshot_time(observed)}],
            "provider_extension": {"preserved": true}
        }));
        state
            .extra
            .insert("claude_direct".into(), json!({"local_only": true}));
        let _lock = fix.store.lock(account.provider, &account.name).unwrap();
        fix.store.state_io().store(&account, &state).unwrap();
        before.push((
            account.clone(),
            fs::read(account.account_dir.join("state-v2.json")).unwrap(),
        ));
    }
    let path = snapshot_file(&fix, rows);
    let output = snapshot_import(&fix, &path, None);
    assert_code(&output, 0);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "imported 1\nrejected:auth_guard 2\nskipped:reserved 1\n"
    );
    let (normal, normal_before) = before.pop().unwrap();
    let mut current = snapshot_state(&normal);
    current
        .as_object_mut()
        .unwrap()
        .remove("imported_snapshot")
        .unwrap();
    assert_eq!(
        current,
        serde_json::from_slice::<Value>(&normal_before).unwrap()
    );
    for (account, original) in before {
        assert_eq!(
            fs::read(account.account_dir.join("state-v2.json")).unwrap(),
            original
        );
    }
}

#[test]
fn snapshot_import_validates_every_row_before_writing() {
    let fix = Fixture::new();
    let account = claude_snapshot_account(&fix, "local", "person@example.test", "test-org");
    let now = std::time::SystemTime::now();
    let row = snapshot_row(
        "person@example.test",
        now - Duration::from_secs(1),
        now + Duration::from_secs(600),
    );
    let mut bad = row.clone();
    bad["windows"][0]["used_percent"] = 101.into();
    let path = snapshot_file(&fix, vec![row, bad]);
    let output = snapshot_import(&fix, &path, None);
    assert_code(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("invalid snapshot row 2")
    );
    assert!(!account.account_dir.join("state-v2.json").exists());
    assert!(!account.account_dir.join(".lock").exists());
}

#[test]
fn snapshot_import_accepts_small_clock_skew_and_rejects_far_future_observations() {
    let fix = Fixture::new();
    let account = claude_snapshot_account(&fix, "local", "person@example.test", "test-org");
    let now = std::time::SystemTime::now();
    let resets = now + Duration::from_secs(600);
    let far = snapshot_row(
        "person@example.test",
        now + Duration::from_secs(300),
        resets,
    );
    let path = snapshot_file(&fix, vec![far]);
    let rejected = snapshot_import(&fix, &path, None);
    assert_code(&rejected, 1);
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("unusable observation")
    );
    assert!(!account.account_dir.join("state-v2.json").exists());
    assert!(!account.account_dir.join(".lock").exists());

    let near = snapshot_row("person@example.test", now + Duration::from_secs(60), resets);
    let path = snapshot_file(&fix, vec![near.clone()]);
    let accepted = snapshot_import(&fix, &path, None);
    assert_code(&accepted, 0);
    assert_eq!(String::from_utf8(accepted.stdout).unwrap(), "imported 1\n");
    assert_eq!(snapshot_state(&account)["imported_snapshot"]["row"], near);
}

#[test]
fn snapshot_import_rejects_duplicate_rows_before_writing() {
    let fix = Fixture::new();
    let account = claude_snapshot_account(&fix, "local", "person@example.test", "test-org");
    let now = std::time::SystemTime::now();
    let resets = now + Duration::from_secs(600);
    let first = snapshot_row("person@example.test", now - Duration::from_secs(5), resets);
    let duplicate = snapshot_row("person@example.test", now - Duration::from_secs(1), resets);
    let path = snapshot_file(&fix, vec![first, duplicate]);
    let rejected = snapshot_import(&fix, &path, None);
    assert_code(&rejected, 1);
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("invalid snapshot row 2 (duplicate identity)")
    );
    assert!(!account.account_dir.join("state-v2.json").exists());
    assert!(!account.account_dir.join(".lock").exists());
}

#[test]
fn snapshot_import_bounds_input_at_one_mibibyte() {
    let fix = Fixture::new();
    let account = claude_snapshot_account(&fix, "local", "person@example.test", "test-org");
    let now = std::time::SystemTime::now();
    let row = snapshot_row(
        "person@example.test",
        now - Duration::from_secs(1),
        now + Duration::from_secs(600),
    );
    let path = snapshot_file(&fix, vec![row]);
    let mut bytes = fs::read(&path).unwrap();
    bytes.resize(1024 * 1024 + 1, b' ');
    fs::write(&path, &bytes).unwrap();
    let rejected = snapshot_import(&fix, &path, None);
    assert_code(&rejected, 1);
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("snapshot exceeds 1 MiB")
    );
    assert!(!account.account_dir.join("state-v2.json").exists());
    assert!(!account.account_dir.join(".lock").exists());

    bytes.pop();
    fs::write(&path, &bytes).unwrap();
    assert_code(&snapshot_import(&fix, &path, None), 0);
    assert!(account.account_dir.join("state-v2.json").exists());
}

// rustix exposes mkfifoat on Linux only; the rejection itself is platform-neutral.
#[cfg(target_os = "linux")]
#[test]
fn snapshot_import_rejects_fifo_without_waiting_for_a_writer() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    use std::io::Read;

    let fix = Fixture::new();
    let account = claude_snapshot_account(&fix, "local", "person@example.test", "test-org");
    let pipe = fix.root.join("snapshot.fifo");
    mkfifoat(CWD, &pipe, Mode::RUSR | Mode::WUSR).unwrap();
    let mut child = Running::start(fix.command(&["snapshot", "import"]).arg(pipe));
    assert_eq!(child.wait().code(), Some(1));
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.contains("snapshot must be a regular file"),
        "{stderr}"
    );
    assert!(!account.account_dir.join("state-v2.json").exists());
    assert!(!account.account_dir.join(".lock").exists());
}

#[test]
fn snapshot_import_clamps_freshness_to_observation_hold_and_reset() {
    let fix = Fixture::new();
    let observed = std::time::SystemTime::now() - Duration::from_secs(2);
    for (name, hold, reset, expected) in [
        ("default", None, 1000, 300),
        ("max", Some("18446744073709551615"), 1000, 300),
        ("hold", Some("20"), 1000, 20),
        ("reset", Some("480"), 16, 16),
        ("zero", Some("0"), 1000, 0),
    ] {
        let email = format!("{name}@example.test");
        let account = claude_snapshot_account(&fix, name, &email, "test-org");
        let resets = observed + Duration::from_secs(reset);
        let mut row = snapshot_row(&email, observed, resets);
        row["windows"].as_array_mut().unwrap().insert(
            0,
            json!({
                "kind": "weekly",
                "used_percent": 27.0,
                "resets_at": snapshot_time(observed + Duration::from_secs(1100))
            }),
        );
        let path = snapshot_file(&fix, vec![row.clone()]);
        let output = snapshot_import(&fix, &path, hold);
        assert_code(&output, 0);
        let state = snapshot_state(&account);
        assert_eq!(state["imported_snapshot"]["row"], row);
        assert_eq!(
            state["imported_snapshot"]["fresh_until"],
            snapshot_time(observed + Duration::from_secs(expected))
        );
    }
}

#[test]
fn watch_redraws_without_ansi_when_piped_and_exits_on_signals() {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::channel;

    let fix = Fixture::new();
    for signal in [Signal::INT, Signal::TERM] {
        let start = Instant::now();
        let mut child = Running::start(&mut fix.command(&["status", "--watch", "claude"]));
        let stdout = child.0.stdout.take().unwrap();
        let (lines, output) = channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if lines.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let deadline = start + Duration::from_secs(8);
        let mut panels = 0;
        let expected = if signal == Signal::INT { 2 } else { 1 };
        while panels < expected {
            let line = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            assert!(!line.contains('\x1b'), "watch wrote ANSI to a pipe: {line}");
            if line.contains("no accounts") {
                panels += 1;
            }
        }
        if expected == 2 {
            assert!(start.elapsed() >= Duration::from_secs(5));
        }
        child.signal(signal);
        assert_eq!(child.wait().code(), Some(0));
        reader.join().unwrap();
    }
}
