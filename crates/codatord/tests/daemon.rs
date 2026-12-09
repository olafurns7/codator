#![cfg(target_os = "linux")]

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::status::StatusReport;
use codator_core::store::{LockError, Store};
use codator_ipc::{
    Activation, Address, AgyRead, CONNECT_TIMEOUT, Client, DaemonStatus, Hello, Natives,
    REQUEST_TIMEOUT, Reply, Request, STORE_MISMATCH, Wire,
};
use serde_json::{Value, json};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

const DAEMON: &str = env!("CARGO_BIN_EXE_codatord");
const CODEX: &str = r#"#!/bin/sh
for arg in "$@"; do
    [ "$arg" = app-server ] || continue
    if [ -f "$CODEX_HOME/slow" ]; then /bin/sleep 0.035; fi
    printf '%s\n' "${DBUS_SESSION_BUS_ADDRESS:-unavailable}" >> "$CODEX_HOME/probes"
    printf '%s\n' "$PPID" >> "$CODEX_HOME/probe-parents"
    while IFS= read -r line; do
        case "$line" in
            *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
            *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus","email":"codex@example.test"}}}' ;;
            *'"method":"account/rateLimits/read"'*) printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":46.25,"windowDurationMins":300,"resetsAt":4070908800},"spendControlReached":false}}}}' ;;
        esac
    done
    exit 0
done
printf '%s\n' "$@" > "$CODEX_HOME/argv"
exit 42
"#;
const CLAUDE: &str = r#"#!/bin/sh
case "$1" in
    --version) printf '%s\n' '2.1.290 (Claude Code)'; exit 0 ;;
    --print)
        printf '%s\n' "$PPID" >> "$CLAUDE_CONFIG_DIR/probe-parents"
        while IFS= read -r line; do
            case "$line" in
                *'"request_id":"init-1"'*) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"init-1","response":{}}}' ;;
                *'"request_id":"usage-1"'*) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"usage-1","response":{"subscription_type":"max","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":10,"resets_at":"2099-01-01T00:00:00Z"},"seven_day":{"utilization":20,"resets_at":"2099-01-01T00:00:00Z"},"seven_day_sonnet":{"utilization":25,"resets_at":"2099-01-01T00:00:00Z"}}}}}' ;;
            esac
        done
        exit 0 ;;
esac
printf '%s\n' "$@" > "$CLAUDE_CONFIG_DIR/argv"
exit 42
"#;

struct Fixture {
    root: tempfile::TempDir,
    store: Store,
    address: Address,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::new(&root.path().join("data")).unwrap();
        for name in ["home", "runtime", "bin", "config"] {
            let path = root.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let address = Address::new(store.root(), Some(&root.path().join("runtime"))).unwrap();
        Self {
            root,
            store,
            address,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn command(&self, executable: impl AsRef<Path>) -> Command {
        let mut command = Command::new(executable.as_ref());
        command
            .env_clear()
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("PATH", "/nonexistent")
            .stdin(Stdio::null());
        command
    }

    fn cli(&self, binary: &Path) -> Command {
        let mut command = self.command(binary);
        command.env(
            "PATH",
            std::env::join_paths([self.path("bin"), "/usr/bin".into(), "/bin".into()]).unwrap(),
        );
        command.env("DBUS_SESSION_BUS_ADDRESS", "fixture-daemon-probe");
        command
    }

    fn enroll(&self, provider: Provider) -> Account {
        let native = self.path("bin").join(provider.as_str());
        write_executable(
            &native,
            match provider {
                Provider::Codex => CODEX,
                Provider::Claude => CLAUDE,
            },
        );
        self.store.ensure_account(provider, "work").unwrap()
    }

    fn natives(&self) -> Natives {
        let path = |name| Some(self.path("bin").join(name)).filter(|path| path.is_file());
        Natives {
            codex: path("codex"),
            claude: path("claude"),
            base_env: vec![(
                "DBUS_SESSION_BUS_ADDRESS".into(),
                "fixture-daemon-probe".into(),
            )],
        }
    }

    fn start(&self) -> Running {
        let daemon = Running(self.command(DAEMON).spawn().unwrap());
        assert_eq!(self.wait_ready().pid, daemon.0.id());
        daemon
    }

    fn activate(&self) -> (Running, UnixListener) {
        let socket = UnixListener::bind(&self.address.socket).unwrap();
        // The shell passes the owned listener as fd 3 and sets LISTEN_PID to its exec PID.
        let inherited = OwnedFd::from(socket.try_clone().unwrap());
        let daemon = Running(
            self.command("/bin/sh")
                .args([
                    "-c",
                    "LISTEN_PID=$$ LISTEN_FDS=1 exec \"$1\" 3<&0 </dev/null",
                    "activate",
                ])
                .arg(DAEMON)
                .stdin(Stdio::from(inherited))
                .spawn()
                .unwrap(),
        );
        (daemon, socket)
    }

    fn wait_ready(&self) -> DaemonStatus {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(Reply::DaemonStatus(status)) = self.call(&Request::DaemonStatus) {
                return status;
            }
            assert!(Instant::now() < deadline, "codatord never became ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn call(&self, request: &Request) -> Result<Reply, codator_ipc::Error> {
        Client::connect(
            &self.address,
            Instant::now() + CONNECT_TIMEOUT,
            &Cancel::new(),
        )?
        .request(request, REQUEST_TIMEOUT)
    }

    fn status(&self, provider: Provider, refresh: bool) -> codator_core::status::StatusReport {
        let reply = self
            .call(&Request::Status {
                provider: Some(provider),
                model: None,
                refresh,
                natives: self.natives(),
                models: Default::default(),
            })
            .unwrap();
        let Reply::Status { report, .. } = reply else {
            panic!("expected Status, got {reply:?}")
        };
        report
    }
}

struct Running(Child);

impl Running {
    fn wait(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < deadline, "codatord did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_executable(path: &Path, script: &str) {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            "set -C; umask 077; printf '%s' \"$2\" > \"$1\"",
            "fixture",
        ])
        .arg(path)
        .arg(script)
        .status()
        .unwrap();
    assert!(status.success());
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_private(path: &Path, value: &Value) {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    serde_json::to_writer(file, value).unwrap();
}

fn cli_binary() -> PathBuf {
    let path = std::env::var_os("CODATOR_GATE_CLI").map_or_else(
        || Path::new(DAEMON).with_file_name("codator"),
        PathBuf::from,
    );
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut inputs = vec![workspace.join("Cargo.toml"), workspace.join("Cargo.lock")];
    for name in [
        "codator-cli",
        "codator-core",
        "codator-ipc",
        "codator-provider-claude",
        "codator-provider-codex",
    ] {
        let krate = workspace.join("crates").join(name);
        inputs.extend([krate.join("Cargo.toml"), krate.join("src")]);
    }
    check_cli_binary(&path, &inputs).unwrap_or_else(|err| {
        panic!(
            "{}: {err}; build codator-cli for this profile before running the daemon gates",
            path.display()
        );
    });
    path
}

fn check_cli_binary(path: &Path, inputs: &[PathBuf]) -> std::io::Result<()> {
    let metadata = path.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(std::io::Error::other(
            "CLI artifact is not an executable file",
        ));
    }
    let built = metadata.modified()?;
    for input in inputs {
        check_cli_input(input, built)?;
    }
    Ok(())
}

fn check_cli_input(path: &Path, built: SystemTime) -> std::io::Result<()> {
    let metadata = path.metadata()?;
    if metadata.is_dir() {
        for entry in path.read_dir()? {
            check_cli_input(&entry?.path(), built)?;
        }
    } else if metadata.modified()? > built {
        return Err(std::io::Error::other(format!(
            "CLI artifact predates {}",
            path.display()
        )));
    }
    Ok(())
}

#[test]
fn cli_gate_rejects_missing_and_stale_artifacts() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let binary = temp.path().join("codator");
    let input = temp.path().join("app.rs");
    fs::write(&input, "fixture").unwrap();
    let sources = std::slice::from_ref(&input);
    assert_eq!(
        check_cli_binary(&binary, sources).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    write_executable(&binary, "#!/bin/sh\nexit 0\n");
    let binary_file = fs::File::open(&binary).unwrap();
    binary_file
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(60))
        .unwrap();
    assert!(
        check_cli_binary(&binary, sources)
            .unwrap_err()
            .to_string()
            .contains("predates")
    );
    fs::File::open(&input)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    check_cli_binary(&binary, sources).unwrap();
}

fn probe_parents(account: &Account) -> Vec<u32> {
    fs::read_to_string(account.native_dir.join("probe-parents"))
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect()
}

fn assert_code(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
}

fn assert_unlocked(fixture: &Fixture, account: &Account) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match fixture.store.lock(account.provider, &account.name) {
            Ok(lock) => {
                lock.release().unwrap();
                return;
            }
            Err(LockError::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(err) => panic!("account lock: {err}"),
        }
    }
}

#[test]
fn rejects_mismatched_store_and_version_and_keeps_stores_separate() {
    let first = Fixture::new();
    let second = Fixture::new();
    second.enroll(Provider::Codex);
    // Put both stores under one runtime root, as they are for a real user.
    let second = Fixture {
        address: Address::new(second.store.root(), Some(&first.path("runtime"))).unwrap(),
        ..second
    };
    let start_second = || {
        let daemon = Running(
            second
                .command(DAEMON)
                .env("XDG_RUNTIME_DIR", first.path("runtime"))
                .spawn()
                .unwrap(),
        );
        assert_eq!(second.wait_ready().pid, daemon.0.id());
        daemon
    };
    let mut first_daemon = first.start();
    let _second_daemon = start_second();
    assert_ne!(first.address.socket, second.address.socket);
    assert!(first.wait_ready().tracked_accounts.is_empty());
    assert_eq!(second.wait_ready().tracked_accounts[0].account, "work");
    for hello in [
        Hello::new(&second.address.store_root),
        Hello {
            protocol_version: 1,
            store_root: first.address.store_root.clone(),
        },
    ] {
        let stream = UnixStream::connect(&first.address.socket).unwrap();
        let mut wire = Wire::new(
            stream,
            Instant::now() + Duration::from_secs(2),
            &Cancel::new(),
        )
        .unwrap();
        wire.send(&hello).unwrap();
        assert_eq!(
            wire.receive::<Hello>().unwrap(),
            Hello::new(&first.address.store_root)
        );
        assert!(
            matches!(wire.receive::<Reply>().unwrap(), Reply::Error { code, .. } if code == STORE_MISMATCH)
        );
        assert!(
            wire.receive::<Reply>().is_err(),
            "server must close a mismatched client"
        );
    }
    assert!(matches!(first.call(&Request::Stop).unwrap(), Reply::Ok));
    first_daemon.wait();
    assert_eq!(second.wait_ready().tracked_accounts.len(), 1);
}

#[test]
fn singleton_recovers_stale_socket_and_socket_activation_retains_listener() {
    let fixture = Fixture::new();
    drop(UnixListener::bind(&fixture.address.socket).unwrap());
    let mut daemon = fixture.start();
    assert!(matches!(
        fixture.wait_ready().activation,
        Activation::Spawned
    ));
    let duplicate = fixture.command(DAEMON).output().unwrap();
    assert_code(&duplicate, 0);
    assert!(duplicate.stdout.is_empty() && duplicate.stderr.is_empty());
    assert_eq!(fixture.wait_ready().pid, daemon.0.id());
    assert!(matches!(fixture.call(&Request::Stop).unwrap(), Reply::Ok));
    daemon.wait();
    assert!(!fixture.address.socket.exists());

    let (mut activated, _listener) = fixture.activate();
    let status = fixture.wait_ready();
    assert_eq!(status.pid, activated.0.id());
    assert!(matches!(status.activation, Activation::SocketActivated));
    assert!(matches!(fixture.call(&Request::Stop).unwrap(), Reply::Ok));
    activated.wait();
    assert!(fixture.address.socket.exists());
}

#[test]
fn codex_probes_use_caller_paths_stay_live_and_observe_busy_profiles() {
    let fixture = Fixture::new();
    let account = fixture.enroll(Provider::Codex);
    write_private(
        &fixture.store.root().join("codatord.json"),
        &json!({"poll":true}),
    );
    let _daemon = fixture.start();
    let _ = fixture.wait_ready();
    assert!(!account.native_dir.join("probes").exists());
    let lock = fixture.store.lock(Provider::Codex, "work").unwrap();
    assert_eq!(
        fixture.status(Provider::Codex, true).accounts[0].state,
        "busy"
    );
    assert!(!account.native_dir.join("probes").exists());
    assert!(matches!(fixture.call(&Request::Select {
        provider: Provider::Codex, model: None, account: None, exclude: vec![], natives: fixture.natives(), models: Default::default(),
    }).unwrap(), Reply::Error { message, .. } if message == "no eligible codex accounts (work: busy)"));
    lock.release().unwrap();
    assert_unlocked(&fixture, &account);
    for _ in 0..2 {
        let report = fixture.status(Provider::Codex, false);
        assert_eq!(report.accounts[0].headroom_percent, Some(53.75));
        assert!(report.accounts[0].launchable);
    }
    assert_eq!(
        fs::read_to_string(account.native_dir.join("probes")).unwrap(),
        "fixture-daemon-probe\nfixture-daemon-probe\n"
    );
    assert_unlocked(&fixture, &account);
    let idle = fixture
        .store
        .ensure_account(Provider::Codex, "alpha")
        .unwrap();
    // The enabled poller scans every 250 ms. A newly enrolled account has no foreground cooldown.
    std::thread::sleep(Duration::from_millis(650));
    assert!(
        !idle.native_dir.join("probes").exists(),
        "background polling probed Codex"
    );
    let select = |exclude| {
        let reply = fixture
            .call(&Request::Select {
                provider: Provider::Codex,
                model: None,
                account: None,
                exclude,
                natives: fixture.natives(),
                models: Default::default(),
            })
            .unwrap();
        let Reply::Select { candidates } = reply else {
            panic!("expected candidates: {reply:?}")
        };
        candidates
            .into_iter()
            .map(|candidate| candidate.account)
            .collect::<Vec<_>>()
    };
    assert_eq!(select(vec![]), ["alpha", "work"]);
    assert_eq!(select(vec!["alpha".into()]), ["work"]);
}

#[test]
fn combined_cli_spawn_policy_disconnect_and_native_exec() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    write_executable(&fixture.path("bin/codatord"), "#!/bin/sh\nexit 93\n");
    let account = fixture.enroll(Provider::Codex);
    let status = |key| {
        let mut cmd = fixture.cli(&cli);
        if let Some(key) = key {
            cmd.env(key, "1");
        }
        cmd.args(["status", "--json", "codex"]).output().unwrap()
    };
    for key in ["CODATOR_NO_DAEMON", "CODATOR_NO_SPAWN"] {
        assert_code(&status(Some(key)), 0);
        assert!(
            !fixture.address.socket.exists(),
            "{key} incorrectly started codatord"
        );
    }
    let unit = fixture.path("config/systemd/user/codatord.socket");
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "[Socket]\n").unwrap();
    assert_code(&status(None), 0);
    assert!(
        !fixture.address.socket.exists(),
        "socket unit should suppress auto-spawn"
    );
    fs::remove_file(unit).unwrap();

    let probe_count = probe_parents(&account).len();
    let output = fixture
        .cli(&cli)
        .args(["codex", "--no-daemon", "a b"])
        .output()
        .unwrap();
    assert_code(&output, 42);
    assert_eq!(
        fs::read_to_string(account.native_dir.join("argv")).unwrap(),
        "--no-daemon\na b\n"
    );
    let status = fixture
        .cli(&cli)
        .args(["daemon", "status"])
        .output()
        .unwrap();
    assert_code(&status, 0);
    let status: DaemonStatus = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(&probe_parents(&account)[probe_count..], [status.pid]);
    let pid = rustix::process::Pid::from_raw(i32::try_from(status.pid).unwrap()).unwrap();
    assert_eq!(rustix::process::getpgid(Some(pid)).unwrap(), pid);
    assert_ne!(rustix::process::getpgrp(), pid);
    assert_eq!(status.store_root, fixture.address.store_root);
    assert_eq!(status.tracked_accounts[0].account, "work");
    let output = fixture.cli(&cli).args(["daemon", "stop"]).output().unwrap();
    assert_code(&output, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.address.socket.exists() {
        assert!(
            Instant::now() < deadline,
            "spawned daemon did not release its socket"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn warm_claude(fixture: &Fixture, cli: &Path) -> Account {
    let account = fixture.enroll(Provider::Claude);
    let output = fixture
        .cli(cli)
        .env("CODATOR_NO_DAEMON", "1")
        .args([
            "status",
            "--json",
            "--refresh",
            "--model",
            "sonnet",
            "claude",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["accounts"][0]["launchable"], true, "{report}");
    account
}

#[test]
fn daemon_and_daemonless_status_are_byte_identical_for_fractional_quota() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let script = CODEX.replace("46.25", "68.1");
    write_executable(&fixture.path("bin/codex"), &script);
    let account = fixture
        .store
        .ensure_account(Provider::Codex, "work")
        .unwrap();
    let daemon = fixture.start();
    let run = |daemonless| {
        let child = fixture
            .cli(&cli)
            .env("CODATOR_NO_SPAWN", "1")
            .env("CODATOR_NO_DAEMON", if daemonless { "1" } else { "0" })
            .args(["status", "--json", "codex"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let parent = if daemonless {
            child.id()
        } else {
            daemon.0.id()
        };
        let output = child.wait_with_output().unwrap();
        assert_code(&output, 0);
        (output.stdout, parent)
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut probe_count = 0;
    loop {
        let (remote, remote_parent) = run(false);
        let (local, local_parent) = run(true);
        assert_eq!(
            &probe_parents(&account)[probe_count..],
            [remote_parent, local_parent]
        );
        probe_count += 2;
        let left: Value = serde_json::from_slice(&remote).unwrap();
        let right: Value = serde_json::from_slice(&local).unwrap();
        let same_timestamps = left["generated_at"] == right["generated_at"]
            && left["accounts"][0]["observed_at"] == right["accounts"][0]["observed_at"];
        if same_timestamps || Instant::now() >= deadline {
            assert_eq!(left["accounts"][0]["windows"][0]["used_percent"], 68.1);
            let remote = String::from_utf8_lossy(&remote);
            assert!(remote.contains("31.900000000000006"), "{remote}");
            assert_eq!(remote, String::from_utf8_lossy(&local));
            break;
        }
    }
}

#[test]
fn expired_claude_without_refresh_config_selects_and_launches_in_both_paths() {
    let cli = cli_binary();
    for daemonless in [true, false] {
        let fixture = Fixture::new();
        let account = fixture.enroll(Provider::Claude);
        write_private(
            &account.native_dir.join(".credentials.json"),
            &json!({"claudeAiOauth": {
                "accessToken":"expired-fixture-access", "refreshToken":"fixture-refresh",
                "expiresAt": 1_000_u64, "subscriptionType":"max",
            }}),
        );
        let daemon = (!daemonless).then(|| fixture.start());
        let started = Instant::now();
        for launch in 1..=3 {
            let arg = format!("fixture launch {launch}");
            let child = fixture
                .cli(&cli)
                .env("CODATOR_NO_SPAWN", "1")
                .env("CODATOR_NO_DAEMON", if daemonless { "1" } else { "0" })
                .args(["claude", "--model", "sonnet", &arg])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let expected_probe_parent = daemon
                .as_ref()
                .map_or_else(|| child.id(), |daemon| daemon.0.id());
            let output = child.wait_with_output().unwrap();
            assert_code(&output, 42);
            assert!(String::from_utf8_lossy(&output.stderr).contains("using claude account work"));
            if launch == 1 {
                assert_eq!(probe_parents(&account), [expected_probe_parent]);
            }
            assert_eq!(
                fs::read_to_string(account.native_dir.join("argv")).unwrap(),
                format!("--model\nsonnet\n{arg}\n")
            );
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(probe_parents(&account).len(), 1, "daemonless={daemonless}");
        let credentials: Value = serde_json::from_slice(
            &fs::read(account.native_dir.join(".credentials.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(credentials["claudeAiOauth"]["expiresAt"], 1_000_u64);
    }
}

#[test]
fn prepare_launch_skips_the_lock_only_when_refresh_is_disabled() {
    let fixture = Fixture::new();
    fixture.enroll(Provider::Claude);
    fixture
        .store
        .ensure_account(Provider::Claude, "enabled")
        .unwrap();
    write_private(
        &fixture.store.root().join("codatord.json"),
        &json!({"claude_refresh":["enabled"]}),
    );
    let _daemon = fixture.start();
    let _disabled = fixture.store.lock(Provider::Claude, "work").unwrap();
    let _enabled = fixture.store.lock(Provider::Claude, "enabled").unwrap();
    let prepare = |name: &str| {
        fixture
            .call(&Request::PrepareLaunch {
                account: name.into(),
            })
            .unwrap()
    };
    assert!(matches!(prepare("work"), Reply::Ok));
    assert!(
        matches!(prepare("enabled"), Reply::Error { code, message } if code == "E_PREPARE" && message == "account is busy")
    );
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
fn daemon_launch_repeats_select_while_the_account_is_busy() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let account = fixture.enroll(Provider::Codex);
    let daemon = fixture.start();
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
        let _ = fs::remove_file(account.native_dir.join("argv"));
        let lock = fixture.store.lock(Provider::Codex, "work").unwrap();
        let (output, _) = release_when_waiting(
            fixture
                .cli(&cli)
                .args(args)
                .env("CODATOR_TEST_LOCK_WAIT_MS", "10000"),
            notice,
            || lock.release().unwrap(),
        );
        assert_code(&output, 42);
        assert_eq!(
            fs::read_to_string(account.native_dir.join("argv")).unwrap(),
            "exec\n"
        );
        // The fresh Select after the wait probed the account in the daemon.
        assert_eq!(probe_parents(&account).last(), Some(&daemon.0.id()));
    }

    // A lock held past the wait refuses with the daemon's message.
    let lock = fixture.store.lock(Provider::Codex, "work").unwrap();
    for (args, message) in [
        (
            &["codex", "exec"][..],
            "no eligible codex accounts (work: busy)",
        ),
        (&["codex", "--account", "work", "exec"], "account is busy"),
    ] {
        let started = Instant::now();
        let output = fixture
            .cli(&cli)
            .args(args)
            .env("CODATOR_TEST_LOCK_WAIT_MS", "300")
            .output()
            .unwrap();
        assert_code(&output, 1);
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
    }
    lock.release().unwrap();
}

#[test]
fn daemon_launch_refuses_an_account_made_ineligible_while_busy() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let account = fixture.enroll(Provider::Codex);
    let _daemon = fixture.start();
    let lock = fixture.store.lock(Provider::Codex, "work").unwrap();
    let (output, stderr) = release_when_waiting(
        fixture
            .cli(&cli)
            .args(["codex", "exec"])
            .env("CODATOR_TEST_LOCK_WAIT_MS", "10000"),
        "codator: waiting for a busy codex account",
        || {
            // The holder leaves the account on a plan that is not a subscription.
            fs::remove_file(fixture.path("bin/codex")).unwrap();
            write_executable(
                &fixture.path("bin/codex"),
                &CODEX.replace(r#""planType":"plus""#, r#""planType":"free""#),
            );
            lock.release().unwrap();
        },
    );
    assert_code(&output, 1);
    assert!(
        stderr.contains("codator: no eligible codex accounts (work: usage unknown)"),
        "{stderr}"
    );
    assert!(!account.native_dir.join("argv").exists());
}

fn benchmark(name: &str, samples: usize, mut run: impl FnMut()) {
    let mut metrics: Vec<_> = (0..samples)
        .map(|_| {
            let started = Instant::now();
            run();
            started.elapsed().as_secs_f64() * 1_000.0
        })
        .collect();
    metrics.sort_by(f64::total_cmp);
    eprintln!(
        "{name}: n={samples}, median={:.3} ms, p95={:.3} ms",
        metrics[samples / 2],
        metrics[(samples * 95).div_ceil(100) - 1]
    );
}

#[test]
#[ignore = "release latency benchmark; build the CLI binary first"]
fn bench_warm_status_json() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    warm_claude(&fixture, &cli);
    let _daemon = fixture.start();
    benchmark("warm status --json", 40, || {
        let output = fixture
            .cli(&cli)
            .args(["status", "--json", "--model", "sonnet", "claude"])
            .output()
            .unwrap();
        assert_code(&output, 0);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["accounts"][0]["launchable"], true);
    });
}

#[test]
#[ignore = "release latency benchmark; build the CLI binary first"]
fn bench_warm_launch_to_native() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let account = warm_claude(&fixture, &cli);
    let _daemon = fixture.start();
    benchmark("warm launch through native exit", 40, || {
        let output = fixture
            .cli(&cli)
            .args(["claude", "--model", "sonnet", "hello"])
            .output()
            .unwrap();
        assert_code(&output, 42);
    });
    assert_eq!(
        fs::read_to_string(account.native_dir.join("argv")).unwrap(),
        "--model\nsonnet\nhello\n"
    );
}

#[test]
#[ignore = "release latency benchmark"]
fn bench_cold_socket_activation() {
    let mut children = Vec::new();
    benchmark("cold socket activation through first reply", 20, || {
        let fixture = Fixture::new();
        let (daemon, listener) = fixture.activate();
        assert!(matches!(
            fixture.wait_ready().activation,
            Activation::SocketActivated
        ));
        children.push((fixture, daemon, listener));
    });
    for (fixture, mut daemon, _listener) in children {
        assert!(matches!(fixture.call(&Request::Stop).unwrap(), Reply::Ok));
        daemon.wait();
    }
}

#[test]
#[ignore = "release latency benchmark; build the CLI binary first"]
fn bench_refresh_wait() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let account = fixture.enroll(Provider::Codex);
    fs::write(account.native_dir.join("slow"), "").unwrap();
    let _daemon = fixture.start();
    benchmark("refresh wait (35 ms mock native probe)", 20, || {
        let output = fixture
            .cli(&cli)
            .args(["status", "--json", "--refresh", "codex"])
            .output()
            .unwrap();
        assert_code(&output, 0);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["accounts"][0]["launchable"], true);
    });
}

#[cfg(all(feature = "test-endpoints", debug_assertions))]
#[path = "support/http_gate.rs"]
mod http_gate;

const AGY_GOOD: &str = r#"{"status":"SUCCESS","conversation_id":"","num_turns":0,
"usage":{"total_tokens":0},"response":"MARK-d1","command":{"name":"MARK-d1","data":{"groups":[
{"name":"Gemini MARK-d1","buckets":[{"id":"MARK-d1","name":"Weekly MARK-d1",
"remaining_fraction":0.5,"reset_time":"2099-01-01T00:00:00Z","window":"MARK-d1"}]}]}}}"#;

impl Fixture {
    /// A fake agy that logs `$HOME` and its environment, then prints `agy-reply`.
    fn designate(&self, mode: &str) {
        let agy = self.path("agy");
        if !agy.exists() {
            let script = format!(
                r#"#!/bin/sh
echo $$ > '{root}/agy-pid'
printf '%s %s\n' "$HOME" "$(/usr/bin/env | /usr/bin/tr '\n' ' ')" >> '{root}/agy-log'
printf '%s %s %s\n' "$(/bin/pwd)" "$(/usr/bin/stat -c %a .)" "$(/bin/ls -A | /usr/bin/wc -l)" >> '{root}/agy-cwd'
: > leftover
if [ -f '{root}/agy-break-save' ]; then /bin/rm -f '{state}'; /bin/mkdir '{state}'; fi
if [ -f '{root}/agy-slow' ]; then /bin/sleep 10; fi
if [ -f '{root}/agy-stderr' ]; then /bin/cat '{root}/agy-stderr' >&2; fi
/bin/cat '{root}/agy-reply'
exit "$(/bin/cat '{root}/agy-code' 2>/dev/null || echo 0)"
"#,
                root = self.root.path().display(),
                state = self.store.root().join("codatord-agy-state.json").display()
            );
            write_executable(&agy, &script);
            fs::write(self.path("agy-reply"), AGY_GOOD).unwrap();
            fs::create_dir(self.path("agy-home")).unwrap();
        }
        let home = self.path("agy-home");
        self.designation(Some(json!({"mode": mode, "agy": agy, "home": home})));
    }

    fn designation(&self, value: Option<Value>) {
        let file = self.store.root().join("codatord-agy.json");
        let _ = fs::remove_file(&file);
        if let Some(value) = value {
            write_private(&file, &value);
        }
    }

    fn agy(&self, read: AgyRead) -> Option<StatusReport> {
        match self.call(&Request::AgyStatus { read }) {
            Ok(Reply::Status { report, .. }) => Some(report),
            _ => None,
        }
    }

    fn agy_reads(&self) -> Vec<String> {
        let log = fs::read_to_string(self.path("agy-log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    /// Start with daemon stderr appended to `daemon.err` and one agy second as 5 ms: `poll`
    /// reads every 1.5 s and fences refreshes for 0.3 s.
    fn start_logged(&self) -> Running {
        self.start_scaled("5")
    }

    /// As `start_logged`, with one agy second as `ms` milliseconds.
    fn start_scaled(&self, ms: &str) -> Running {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("daemon.err"))
            .unwrap();
        let mut command = self.command(DAEMON);
        command.env("CODATOR_TEST_AGY_SECOND_MS", ms).stderr(log);
        let daemon = Running(command.spawn().unwrap());
        assert_eq!(self.wait_ready().pid, daemon.0.id());
        daemon
    }

    fn stop(&self, mut daemon: Running) {
        assert!(matches!(self.call(&Request::Stop), Ok(Reply::Ok)));
        daemon.wait();
    }

    fn wait_agy_reads(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.agy_reads().len() < count {
            assert!(Instant::now() < deadline, "agy read {count} never happened");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The fake logs before it replies: wait until a usable reading is saved.
    fn wait_agy_reading(&self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.agy(AgyRead::Cached).unwrap().accounts[0].account != "gemini" {
            assert!(Instant::now() < deadline, "no completed agy reading");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Kill the fake's process group, which a killed daemon leaves running, and wait for it.
    fn stop_fake_group(&self) {
        let pid = fs::read_to_string(self.path("agy-pid")).unwrap();
        let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        let stat = format!("/proc/{}/stat", pid.as_raw_nonzero());
        let deadline = Instant::now() + Duration::from_secs(2);
        while fs::read_to_string(&stat).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, s)| !s.starts_with('Z'))
        }) {
            assert!(
                Instant::now() < deadline,
                "the fake agy group is still running"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn agy_state(&self) -> String {
        fs::read_to_string(self.store.root().join("codatord-agy-state.json")).unwrap()
    }
}

#[test]
fn agy_daemon_once_spends_its_one_read_only_on_an_explicit_read() {
    let fixture = Fixture::new();
    fixture.designate("once");
    let daemon = fixture.start_logged();
    for read in [
        AgyRead::Cached,
        AgyRead::Cached,
        AgyRead::Cached,
        AgyRead::Refresh,
    ] {
        let report = fixture.agy(read).unwrap();
        assert_eq!(report.accounts[0].reason.as_deref(), Some("no reading yet"));
    }
    assert!(fixture.agy_reads().is_empty());
    let first = fixture.agy(AgyRead::Read).unwrap();
    let row = &first.accounts[0];
    assert_eq!((row.account.as_str(), row.state), ("gemini", "available"));
    let home = format!("{} ", fixture.path("agy-home").display());
    assert!(fixture.agy_reads()[0].starts_with(&home));
    fixture.agy(AgyRead::Refresh).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| fixture.agy(AgyRead::Read).unwrap());
        }
    });
    assert_eq!(fixture.agy_reads().len(), 1);
    fixture.stop(daemon);
    let daemon = fixture.start_logged();
    let again = fixture.agy(AgyRead::Read).unwrap();
    assert_eq!(
        (fixture.agy_reads().len(), &again.agy_check),
        (1, &first.agy_check)
    );
    assert_eq!(again.agy_check.unwrap().poll_evidence, "eligible");
    fixture.stop(daemon);
    let journal = fs::read_to_string(fixture.path("daemon.err")).unwrap();
    assert_eq!(
        journal.matches("codatord: agy read {").count(),
        1,
        "{journal}"
    );
    for text in [fixture.agy_state(), journal] {
        assert!(!text.contains("MARK") && !text.contains("Gemini"), "{text}");
    }
    let state = fixture.store.root().join("codatord-agy-state.json");
    assert_eq!(
        state.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn agy_daemon_stop_cancels_a_read_and_the_attempt_stays_spent() {
    let fixture = Fixture::new();
    fixture.designate("once");
    fs::write(fixture.path("agy-slow"), "").unwrap();
    let daemon = fixture.start();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| fixture.agy(AgyRead::Read));
        let deadline = Instant::now() + Duration::from_secs(3);
        while fixture.agy_reads().is_empty() {
            assert!(Instant::now() < deadline, "agy never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        fixture.stop(daemon);
        assert!(reader.join().unwrap().is_none(), "a cancelled read replied");
    });
    let state: Value = serde_json::from_str(&fixture.agy_state()).unwrap();
    assert_eq!(state["agy_check"]["exit"], "cancelled");
    assert!(state["once_attempted_at"].is_string());
    fs::remove_file(fixture.path("agy-slow")).unwrap();
    let daemon = fixture.start();
    let report = fixture.agy(AgyRead::Read).unwrap();
    assert_eq!(
        report.accounts[0].reason.as_deref(),
        Some("single read used")
    );
    assert_eq!(fixture.agy_reads().len(), 1);
    fixture.stop(daemon);
    fixture.designate("poll");
    let _daemon = fixture.start_logged();
    fixture.wait_agy_reads(2);
}

#[test]
fn agy_daemon_poll_reads_once_per_due_time_and_holds_on_verify() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    let daemon = fixture.start_logged();
    let reads = || fixture.agy_reads().len();
    fixture.wait_agy_reads(1);
    let report = fixture.agy(AgyRead::Read).unwrap();
    assert_eq!((report.accounts[0].state, reads()), ("available", 1));
    fixture.wait_agy_reads(2);
    fs::write(fixture.path("agy-code"), "1").unwrap();
    let failed = fixture.agy(AgyRead::Refresh).unwrap();
    let refreshed = Instant::now();
    let reason = failed.accounts[0].reason.clone().unwrap();
    assert!(
        reason.starts_with("stale since") && reads() == 3,
        "{reason}"
    );
    fixture.agy(AgyRead::Refresh).unwrap();
    fixture.agy(AgyRead::Read).unwrap();
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(reads(), 3, "a fenced refresh or an early read ran agy");
    fixture.wait_agy_reads(4);
    assert!(refreshed.elapsed() >= Duration::from_millis(1450));
    fs::write(fixture.path("agy-stderr"), "Verify your account").unwrap();
    std::thread::sleep(Duration::from_millis(350));
    let held = fixture.agy(AgyRead::Refresh).unwrap();
    let reason = held.accounts[0].reason.clone().unwrap();
    assert!(
        reason.starts_with("agy asks to verify") && reads() == 5,
        "{reason}"
    );
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(reads(), 5, "verify did not hold reads");
    fs::remove_file(fixture.path("agy-stderr")).unwrap();
    fs::remove_file(fixture.path("agy-code")).unwrap();
    let report = fixture.agy(AgyRead::Refresh).unwrap();
    assert_eq!((report.accounts[0].state, reads()), ("available", 6));
    fixture.stop(daemon);
}

#[test]
fn agy_daemon_never_reads_when_off_missing_or_invalid() {
    let fixture = Fixture::new();
    fixture.enroll(Provider::Codex);
    fixture.designate("off");
    let (agy, home) = (fixture.path("agy"), fixture.path("agy-home"));
    for designation in [
        None,
        Some(json!({"mode": "off", "agy": agy, "home": home})),
        Some(json!({"mode": "once", "agy": "agy", "home": home})),
        Some(json!({"mode": "once", "agy": agy, "home": home, "extra": 1})),
        Some(json!({"mode": "always", "agy": agy, "home": home})),
    ] {
        fixture.designation(designation);
        let daemon = fixture.start();
        let report = fixture.agy(AgyRead::Read).unwrap();
        assert_eq!(report.providers[0].status, "unavailable");
        assert!(report.accounts.is_empty() && report.agy_check.is_none());
        let codex = fixture.status(Provider::Codex, false);
        assert_eq!(codex.providers.len(), 1);
        assert_eq!(codex.providers[0].provider, "codex");
        let wire = serde_json::to_string(&codex).unwrap();
        assert!(!wire.contains("agy"), "{wire}");
        fixture.stop(daemon);
    }
    assert!(fixture.agy_reads().is_empty());
}

#[test]
fn agy_daemon_status_reply_still_decodes_with_the_old_types() {
    #[derive(serde::Deserialize)]
    #[serde(default, deny_unknown_fields)]
    #[derive(Default)]
    struct OldConfig {
        poll: bool,
        claude_refresh: Vec<String>,
    }
    /// The `DaemonStatus` shape of 182bf65, with its nested types.
    #[derive(serde::Deserialize)]
    struct OldStatus {
        pid: u32,
        started_at: String,
        store_root: PathBuf,
        socket_path: PathBuf,
        activation: OldActivation,
        config: OldConfig,
        tracked_accounts: Vec<OldTracked>,
    }
    #[derive(serde::Deserialize, PartialEq, Debug)]
    #[serde(rename_all = "snake_case")]
    enum OldActivation {
        Spawned,
        SocketActivated,
    }
    #[derive(serde::Deserialize, PartialEq, Debug)]
    struct OldTracked {
        provider: OldProvider,
        account: String,
    }
    #[derive(serde::Deserialize, PartialEq, Debug)]
    #[serde(rename_all = "lowercase")]
    enum OldProvider {
        Codex,
        Claude,
    }
    let fixture = Fixture::new();
    fixture.enroll(Provider::Codex);
    fixture.designate("once");
    let daemon = fixture.start();
    let reply = serde_json::to_value(fixture.call(&Request::DaemonStatus).unwrap()).unwrap();
    let old: OldStatus = serde_json::from_value(reply["daemon_status"].clone()).unwrap();
    assert_eq!(old.pid, daemon.0.id());
    assert!(!old.config.poll && old.config.claude_refresh.is_empty());
    assert!(codator_core::agy::parse_time(&old.started_at).is_some());
    assert_eq!(old.store_root, fixture.store.root());
    assert_eq!(old.socket_path, fixture.address.socket);
    assert_eq!(old.activation, OldActivation::Spawned);
    let codex = OldTracked {
        provider: OldProvider::Codex,
        account: "work".into(),
    };
    assert_eq!(old.tracked_accounts, [codex]);
}

#[test]
fn agy_daemon_poll_restart_keeps_the_due_time_fence_and_hold() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    let reads = || fixture.agy_reads().len();
    // One agy second as 50 ms: reads every 15 s, refreshes fenced for 3 s.
    let daemon = fixture.start_scaled("50");
    fixture.wait_agy_reading();
    fixture.stop(daemon);
    let daemon = fixture.start_scaled("50");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(reads(), 1, "a restart read before the due time");
    fixture.agy(AgyRead::Refresh).unwrap();
    assert_eq!(reads(), 2);
    fixture.stop(daemon);
    let daemon = fixture.start_scaled("50");
    fixture.agy(AgyRead::Refresh).unwrap();
    assert_eq!(reads(), 2, "a restart cleared the refresh fence");
    fixture.stop(daemon);
    // A verification hold survives a restart past the due time; a refresh may lift it.
    fs::write(fixture.path("agy-code"), "1").unwrap();
    fs::write(fixture.path("agy-stderr"), "Verify your account").unwrap();
    let daemon = fixture.start_logged();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !fixture.agy_state().contains("agy asks to verify") {
        assert!(Instant::now() < deadline, "no verify reading");
        std::thread::sleep(Duration::from_millis(5));
    }
    fixture.stop(daemon);
    let daemon = fixture.start_logged();
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(reads(), 3, "a restart lifted the verification hold");
    fs::remove_file(fixture.path("agy-code")).unwrap();
    fs::remove_file(fixture.path("agy-stderr")).unwrap();
    let report = fixture.agy(AgyRead::Refresh).unwrap();
    assert_eq!((report.accounts[0].state, reads()), ("available", 4));
    fixture.stop(daemon);
}

#[test]
fn agy_daemon_poll_refresh_cut_short_keeps_its_fence_or_is_retried() {
    for stop in [false, true] {
        let fixture = Fixture::new();
        fixture.designate("poll");
        // One agy second as 50 ms: reads every 15 s, refreshes fenced for 3 s.
        let daemon = fixture.start_scaled("50");
        fixture.wait_agy_reading();
        fs::write(fixture.path("agy-slow"), "").unwrap();
        std::thread::scope(|scope| {
            let refresh = scope.spawn(|| fixture.agy(AgyRead::Refresh));
            fixture.wait_agy_reads(2);
            if stop {
                fixture.stop(daemon);
            } else {
                drop(daemon); // SIGKILL while agy runs
                fixture.stop_fake_group();
            }
            assert!(refresh.join().unwrap().is_none());
        });
        fs::remove_file(fixture.path("agy-slow")).unwrap();
        let daemon = fixture.start_scaled("50");
        if stop {
            // A poll read cancelled by a stop is retried at the next start.
            fixture.wait_agy_reads(3);
        } else {
            fixture.agy(AgyRead::Refresh).unwrap();
            assert_eq!(
                fixture.agy_reads().len(),
                2,
                "a refresh ran inside the fence"
            );
        }
        fixture.stop(daemon);
    }
}

#[test]
fn agy_daemon_poll_retries_a_verify_refresh_cancelled_by_a_stop() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    fs::write(fixture.path("agy-code"), "1").unwrap();
    fs::write(fixture.path("agy-stderr"), "Verify your account").unwrap();
    let daemon = fixture.start_scaled("50");
    let deadline = Instant::now() + Duration::from_secs(3);
    while fixture.agy(AgyRead::Cached).unwrap().accounts[0]
        .reason
        .as_deref()
        != Some("agy asks to verify the account")
    {
        assert!(Instant::now() < deadline, "no verify reading");
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::write(fixture.path("agy-slow"), "").unwrap();
    std::thread::scope(|scope| {
        let refresh = scope.spawn(|| fixture.agy(AgyRead::Refresh));
        fixture.wait_agy_reads(2);
        fixture.stop(daemon);
        assert!(refresh.join().unwrap().is_none());
    });
    fs::remove_file(fixture.path("agy-slow")).unwrap();
    let daemon = fixture.start_scaled("50");
    fixture.wait_agy_reads(3);
    fixture.stop(daemon);
}

#[test]
fn agy_daemon_poll_keeps_a_verify_hold_whose_read_time_is_missing() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    fs::write(fixture.path("agy-code"), "1").unwrap();
    fs::write(fixture.path("agy-stderr"), "Verify your account").unwrap();
    let daemon = fixture.start_logged();
    let deadline = Instant::now() + Duration::from_secs(3);
    while fixture.agy(AgyRead::Cached).unwrap().accounts[0]
        .reason
        .as_deref()
        != Some("agy asks to verify the account")
    {
        assert!(Instant::now() < deadline, "no verify reading");
        std::thread::sleep(Duration::from_millis(5));
    }
    fixture.stop(daemon);
    let state = fixture.store.root().join("codatord-agy-state.json");
    let mut record: Value = serde_json::from_str(&fixture.agy_state()).unwrap();
    record.as_object_mut().unwrap().remove("read_at");
    fs::remove_file(&state).unwrap();
    write_private(&state, &record);
    // One agy second as 5 ms: a read would be due within 1.5 s without the hold.
    let daemon = fixture.start_logged();
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(
        fixture.agy_reads().len(),
        1,
        "a missing read time lifted the hold"
    );
    fixture.stop(daemon);
}

#[test]
fn agy_daemon_refresh_whose_admission_cannot_be_saved_neither_runs_nor_fences() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    let daemon = fixture.start_scaled("50");
    fixture.wait_agy_reading();
    let state = fixture.store.root().join("codatord-agy-state.json");
    fs::remove_file(&state).unwrap();
    fs::create_dir(&state).unwrap();
    let refresh = || {
        let report = fixture.agy(AgyRead::Refresh).unwrap();
        let error = report.providers[0].error.clone();
        (error, fixture.agy_reads().len())
    };
    assert_eq!(refresh(), (Some("agy reading not saved".into()), 1));
    fs::remove_dir(&state).unwrap();
    assert_eq!(refresh(), (None, 2), "the failed save used up the refresh");
    fixture.stop(daemon);
}

#[test]
fn agy_daemon_once_after_poll_still_has_its_one_read() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    let daemon = fixture.start_scaled("50");
    fixture.wait_agy_reading();
    fixture.stop(daemon);
    fixture.designate("once");
    let daemon = fixture.start();
    fixture.agy(AgyRead::Read).unwrap();
    assert_eq!(
        fixture.agy_reads().len(),
        2,
        "a poll record spent the once read"
    );
    fixture.stop(daemon);
}

#[test]
fn agy_daemon_once_counts_an_incomplete_or_unsaved_state_as_spent() {
    for broken in ["incomplete", "unsaved", "damaged"] {
        let fixture = Fixture::new();
        fixture.designate("once");
        let state = fixture.store.root().join("codatord-agy-state.json");
        if broken == "unsaved" {
            fs::write(fixture.path("agy-break-save"), "").unwrap();
        }
        let daemon = fixture.start();
        let first = fixture.agy(AgyRead::Read).unwrap();
        let error = first.providers[0].error.as_deref();
        let expected = (broken == "unsaved").then_some("agy reading not saved");
        assert_eq!(
            (error, first.accounts[0].account.as_str()),
            (expected, "gemini")
        );
        assert_eq!(first.agy_check.unwrap().exit, "zero");
        fixture.stop(daemon);
        if broken == "incomplete" {
            fs::remove_file(&state).unwrap();
            write_private(&state, &json!({}));
        }
        if broken == "damaged" {
            // A complete once record with only its attempt field removed.
            let mut record: Value = serde_json::from_str(&fixture.agy_state()).unwrap();
            record.as_object_mut().unwrap().remove("once_attempted_at");
            fs::remove_file(&state).unwrap();
            write_private(&state, &record);
        }
        let daemon = fixture.start();
        let report = fixture.agy(AgyRead::Read).unwrap();
        let reason = report.accounts[0].reason.as_deref();
        // The damaged record keeps its reading, so its row shows instead of the idle reason.
        let idle = (broken != "damaged").then_some("single read used");
        assert_eq!((reason, fixture.agy_reads().len()), (idle, 1));
        fixture.stop(daemon);
    }
}

#[test]
fn agy_daemon_reads_in_a_new_private_directory_or_not_at_all() {
    let fixture = Fixture::new();
    fixture.designate("poll");
    let daemon = fixture.start_logged();
    // The fake logs its directory after the invocation: wait for both directory records.
    let deadline = Instant::now() + Duration::from_secs(3);
    while fs::read_to_string(fixture.path("agy-cwd")).map_or(0, |cwd| cwd.lines().count()) < 2 {
        assert!(
            Instant::now() < deadline,
            "two directory records never arrived"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let base = |daemon: &Running| {
        let work = fixture.address.socket.with_extension("agy");
        format!("{}-{}-", work.display(), daemon.0.id())
    };
    let poller = base(&daemon);
    fixture.stop(daemon);
    let cwd = fs::read_to_string(fixture.path("agy-cwd")).unwrap();
    for (n, line) in cwd.lines().enumerate() {
        assert_eq!(line, format!("{poller}{n} 700 0"));
        assert!(!Path::new(&format!("{poller}{n}")).exists());
    }
    fs::remove_file(fixture.store.root().join("codatord-agy-state.json")).unwrap();
    fixture.designate("once");
    let daemon = fixture.start();
    let taken = format!("{}0", base(&daemon));
    fs::create_dir(&taken).unwrap();
    let report = fixture.agy(AgyRead::Read).unwrap();
    let reason = report.accounts[0].reason.as_deref();
    assert_eq!(
        (reason, fixture.agy_reads().len()),
        (Some("agy read failed"), cwd.lines().count())
    );
    assert!(Path::new(&taken).is_dir());
    fixture.stop(daemon);
}

impl Fixture {
    /// Synthetic 0600 files at agy's token and state paths, watched for any open.
    fn agy_sentinels(&self) -> (OwnedFd, PathBuf) {
        use rustix::fs::inotify;
        let dir = self.path("home/.gemini/antigravity-cli");
        fs::create_dir_all(&dir).unwrap();
        let watch =
            inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK).unwrap();
        for name in ["antigravity-oauth-token", "jetski_state.pbtxt"] {
            write_private(&dir.join(name), &json!("synthetic sentinel"));
            inotify::add_watch(&watch, dir.join(name), inotify::WatchFlags::OPEN).unwrap();
        }
        (watch, dir.join("antigravity-oauth-token"))
    }

    fn cli_json(&self, cli: &Path, args: &[&str], home: &str) -> Value {
        let output = self
            .cli(cli)
            .env("HOME", self.path(home))
            .args(args)
            .output();
        let output = output.unwrap();
        assert_code(&output, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn opened(watch: &OwnedFd) -> bool {
    matches!(rustix::io::read(watch, &mut [0; 4096]), Ok(read) if read > 0)
}

fn assert_sentinels_unopened(watch: &OwnedFd, sentinel: &Path) {
    assert!(!opened(watch), "an agy token or state file was opened");
    drop(fs::File::open(sentinel).unwrap());
    assert!(opened(watch), "the sentinel watch saw no positive control");
}

#[test]
fn agy_cli_callers_share_one_read_made_with_the_designated_home() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    fixture.designate("once");
    let _daemon = fixture.start();
    for home in ["home-a", "home-b"] {
        fs::create_dir(fixture.path(home)).unwrap();
    }
    let args = ["status", "--json", "agy"];
    let mut command = fixture.cli(&cli);
    command.env("HOME", fixture.path("home-b"));
    let output = command
        .env("HTTPS_PROXY", "http://u:MARK-p@h")
        .args(args)
        .output()
        .unwrap();
    assert_code(&output, 0);
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    let reads = fixture.agy_reads();
    assert_eq!(reads.len(), 1);
    let home = format!("{} ", fixture.path("agy-home").display());
    assert!(reads[0].starts_with(&home), "{}", reads[0]);
    assert!(!reads[0].contains("MARK-p") && !reads[0].contains("home-b"));
    assert_eq!(first["accounts"][0]["account"], "gemini");
    assert_eq!(first["agy_check"]["exit"], "zero");
    let second = fixture.cli_json(&cli, &args, "home-a");
    assert_eq!(
        (second["accounts"].clone(), fixture.agy_reads().len()),
        (first["accounts"].clone(), 1)
    );
}

#[test]
fn agy_cli_plain_table_and_watch_never_read() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    fixture.designate("once");
    let _daemon = fixture.start();
    let output = fixture.cli(&cli).arg("status").output().unwrap();
    assert_code(&output, 0);
    let table = String::from_utf8(output.stdout).unwrap();
    assert!(
        table.contains("╭─ agy") && table.contains("no reading yet"),
        "{table}"
    );
    let plain = fixture.cli_json(&cli, &["status", "--json"], "home");
    assert!(!plain.to_string().contains("agy"), "{plain}");
    for args in [["status", "--watch", "agy"], ["status", "agy", "--watch"]] {
        let mut watch = fixture
            .cli(&cli)
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        watch.kill().unwrap();
        let frame = String::from_utf8(watch.wait_with_output().unwrap().stdout).unwrap();
        assert!(frame.contains("no reading yet"), "{frame}");
    }
    assert!(fixture.agy_reads().is_empty());
    for args in [
        &["status", "--model", "sonnet", "agy"][..],
        &["agy"],
        &["status", "agy", "codex"],
    ] {
        assert_code(&fixture.cli(&cli).args(args).output().unwrap(), 2);
    }
}

#[test]
fn agy_cli_without_a_daemon_prints_unavailable_and_starts_none() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let copy = fixture.path("bin/codator");
    fs::copy(&cli, &copy).unwrap();
    let spawned = fixture.path("spawned");
    let fake = format!("#!/bin/sh\n: > '{}'\n", spawned.display());
    write_executable(&fixture.path("bin/codatord"), &fake);
    fixture.designate("once");
    let (watch, sentinel) = fixture.agy_sentinels();
    let started = Instant::now();
    let output = fixture.cli(&copy).args(["status", "agy"]).output().unwrap();
    assert_code(&output, 0);
    let table = String::from_utf8(output.stdout).unwrap();
    assert!(
        table.contains("│ unavailable (codatord unavailable) │"),
        "{table}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!spawned.exists() && !fixture.address.socket.exists());
    assert_sentinels_unopened(&watch, &sentinel);
}

#[test]
fn agy_cli_with_an_old_daemon_prints_agy_only_unavailable() {
    let cli = cli_binary();
    let fixture = Fixture::new();
    let (watch, sentinel) = fixture.agy_sentinels();
    let listener = UnixListener::bind(&fixture.address.socket).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (stream, _) = listener.accept().unwrap();
            let cancel = Cancel::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut wire = Wire::new(stream, deadline, &cancel).unwrap();
            let hello: Hello = wire.receive().unwrap();
            wire.send(&hello).unwrap();
            // A codatord without AgyStatus cannot decode the request and drops the connection.
            let _ = wire.receive::<Value>();
        });
        let started = Instant::now();
        let report = fixture.cli_json(&cli, &["status", "--json", "agy"], "home");
        let unavailable = json!([{"provider": "agy", "status": "unavailable",
            "error": "codatord unavailable"}]);
        assert_eq!(
            (&report["providers"], &report["accounts"]),
            (&unavailable, &json!([]))
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    });
    assert_sentinels_unopened(&watch, &sentinel);
}

/// Plain `status` stdout with run-dependent timestamps masked.
fn plain_status(fixture: &Fixture, cli: &Path, json: bool) -> String {
    let mut command = fixture.cli(cli);
    command.env("CODATOR_NO_SPAWN", "1").arg("status");
    if json {
        command.arg("--json");
    }
    let output = command.output().unwrap();
    assert_code(&output, 0);
    let mut text = String::from_utf8(output.stdout).unwrap();
    // Mask only the timestamp values; every other byte is compared as printed.
    for key in [r#""generated_at": ""#, r#""observed_at": ""#] {
        let mut from = 0;
        while let Some(at) = text[from..].find(key) {
            let start = from + at + key.len();
            let end = start + text[start..].find('"').unwrap();
            text.replace_range(start..end, "<masked>");
            from = start;
        }
    }
    text
}

#[test]
fn agy_cli_plain_output_matches_the_182bf65_baseline() {
    let fixture = Fixture::new();
    // Without a reset time the Codex table has no age that changes between runs.
    let codex = CODEX.replace(r#","resetsAt":4070908800"#, "");
    write_executable(&fixture.path("bin/codex"), &codex);
    fixture
        .store
        .ensure_account(Provider::Codex, "work")
        .unwrap();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plain-status-golden");
    let (json, txt) = (golden.with_extension("json"), golden.with_extension("txt"));
    if let Some(base) = std::env::var_os("CODATOR_GOLDEN_CLI") {
        // Regenerate from a build of 182bf65; without a daemon it prints what its daemon prints.
        fs::write(&json, plain_status(&fixture, Path::new(&base), true)).unwrap();
        fs::write(&txt, plain_status(&fixture, Path::new(&base), false)).unwrap();
        return;
    }
    let cli = cli_binary();
    let (json, txt) = (
        fs::read_to_string(json).unwrap(),
        fs::read_to_string(txt).unwrap(),
    );
    let daemon = fixture.start();
    assert_eq!(plain_status(&fixture, &cli, true), json);
    assert_eq!(plain_status(&fixture, &cli, false), txt);
    fixture.stop(daemon);
    fixture.designate("poll");
    let _daemon = fixture.start_logged();
    fixture.wait_agy_reading();
    assert_eq!(plain_status(&fixture, &cli, true), json);
    let table = plain_status(&fixture, &cli, false);
    let panel = table
        .strip_prefix(&txt)
        .unwrap_or_else(|| panic!("{table}"));
    assert!(panel.starts_with("╭─ agy · observed") && panel.matches("╭─").count() == 1);
    assert!(
        panel.contains("● gemini") && panel.trim_end().ends_with('╯'),
        "{panel}"
    );
}
