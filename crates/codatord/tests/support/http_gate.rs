use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct FakeHttp {
    listener: TcpListener,
    reject_first: bool,
    lose_token_reply: bool,
    stop: AtomicBool,
    usage: AtomicUsize,
    profile: AtomicUsize,
    token: AtomicUsize,
}

impl FakeHttp {
    fn new(reject_first: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            listener,
            reject_first,
            lose_token_reply: false,
            stop: AtomicBool::new(false),
            usage: AtomicUsize::new(0),
            profile: AtomicUsize::new(0),
            token: AtomicUsize::new(0),
        }
    }

    fn endpoint(&self, path: &str) -> String {
        format!("http://{}{path}", self.listener.local_addr().unwrap())
    }

    fn serve(&self) {
        while !self.stop.load(Ordering::SeqCst) {
            match self.listener.accept() {
                Ok((stream, _)) => self.reply(stream),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(err) => panic!("loopback listener: {err}"),
            }
        }
    }

    fn reply(&self, mut stream: TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            headers.push(line.trim().to_ascii_lowercase());
        }
        let length = headers
            .iter()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map_or(0, |len| len.trim().parse::<usize>().unwrap());
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let request = request.split_whitespace().take(2).collect::<Vec<_>>();
        let (status, response) = match request.as_slice() {
            ["GET", "/usage"] => {
                let request = self.usage.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(100));
                if request == 0 && self.reject_first {
                    assert!(headers.contains(&"authorization: bearer fixture-access".to_owned()));
                    ("401 Unauthorized", r#"{"error":"fixture rejected"}"#)
                } else {
                    let bearer = if self.reject_first {
                        "successor-access"
                    } else {
                        "fixture-access"
                    };
                    assert!(headers.contains(&format!("authorization: bearer {bearer}")));
                    (
                        "200 OK",
                        r#"{"five_hour":{"utilization":10,"resets_at":"2099-01-01T00:00:00Z"},"seven_day":{"utilization":20,"resets_at":"2099-01-01T00:00:00Z"},"seven_day_sonnet":{"utilization":25,"resets_at":"2099-01-01T00:00:00Z"},"model_scoped":[{"display_name":"Fable","utilization":26,"resets_at":"2099-01-01T00:00:00Z"}]}"#,
                    )
                }
            }
            ["GET", "/profile"] => {
                self.profile.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    r#"{"account":{"email":"work@example.test"},"organization":{"uuid":"fixture-org","subscription_type":"max"}}"#,
                )
            }
            ["POST", "/token"] => {
                self.token.fetch_add(1, Ordering::SeqCst);
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["refresh_token"], "fixture-refresh");
                if self.lose_token_reply {
                    return;
                }
                (
                    "200 OK",
                    r#"{"access_token":"successor-access","refresh_token":"successor-refresh","expires_in":7200}"#,
                )
            }
            _ => panic!("unexpected request {request:?}"),
        };
        write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
    }
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn start(fixture: &Fixture, http: &FakeHttp) -> Running {
    let daemon = Running(
        fixture
            .command(DAEMON)
            .env("CODATOR_TEST_USAGE_URL", http.endpoint("/usage"))
            .env("CODATOR_TEST_PROFILE_URL", http.endpoint("/profile"))
            .env("CODATOR_TEST_TOKEN_URL", http.endpoint("/token"))
            .spawn()
            .unwrap(),
    );
    assert_eq!(fixture.wait_ready().pid, daemon.0.id());
    daemon
}

fn enroll(fixture: &Fixture, expires: u64) -> Account {
    let account = fixture.enroll(Provider::Claude);
    write_private(
        &account.native_dir.join(".credentials.json"),
        &json!({"claudeAiOauth": {
            "accessToken": "fixture-access", "refreshToken": "fixture-refresh",
            "expiresAt": expires, "subscriptionType": "max", "scopes": ["user:profile"],
        }}),
    );
    write_private(
        &account.native_dir.join(".config.json"),
        &json!({"oauthAccount": {
            "emailAddress":"work@example.test", "organizationUuid":"fixture-org",
        }}),
    );
    account
}

fn burst(reject_first: bool) {
    let cli = cli_binary();
    let http = FakeHttp::new(reject_first);
    let fixture = Fixture::new();
    let account = enroll(&fixture, 4_070_908_800_000);
    if reject_first {
        write_private(
            &fixture.store.root().join("codatord.json"),
            &json!({"claude_refresh":["work"]}),
        );
    }
    std::thread::scope(|scope| {
        scope.spawn(|| http.serve());
        let _stop = StopOnDrop(&http.stop);
        let mut daemon = start(&fixture, &http);
        let status = fixture.wait_ready();
        assert_eq!(
            status.config.claude_refresh,
            if reject_first {
                vec!["work"]
            } else {
                Vec::new()
            }
        );
        assert_eq!(http.usage.load(Ordering::SeqCst), 0);
        let barrier = Barrier::new(10);
        let reports = std::thread::scope(|scope| {
            let children = (0..10)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let output = fixture
                            .cli(&cli)
                            .args([
                                "status",
                                "--refresh",
                                "--json",
                                "--model",
                                "sonnet",
                                "claude",
                            ])
                            .output()
                            .unwrap();
                        assert_code(&output, 0);
                        assert!(
                            !String::from_utf8_lossy(&output.stdout).contains("fixture-access")
                        );
                        assert!(!String::from_utf8_lossy(&output.stdout).contains("successor-"));
                        serde_json::from_slice::<Value>(&output.stdout).unwrap()
                    })
                })
                .collect::<Vec<_>>();
            children
                .into_iter()
                .map(|child| child.join().unwrap())
                .collect::<Vec<_>>()
        });
        let observed = (
            http.usage.load(Ordering::SeqCst),
            http.profile.load(Ordering::SeqCst),
            http.token.load(Ordering::SeqCst),
        );
        let expected = if reject_first { (2, 1, 1) } else { (1, 1, 0) };
        assert_eq!(observed, expected, "first report: {}", reports[0]);
        for report in reports {
            assert_eq!(report["accounts"][0]["launchable"], true, "{report}");
        }
        assert_unlocked(&fixture, &account);
        assert!(matches!(fixture.call(&Request::Stop).unwrap(), Reply::Ok));
        daemon.wait();
    });
}

#[test]
fn ten_concurrent_cli_refreshes_share_one_usage_get() {
    burst(false);
}

#[test]
fn ten_concurrent_cli_refreshes_on_401_share_one_token_post() {
    burst(true);
}

#[test]
fn a_lost_proactive_token_reply_prevents_native_exec() {
    use codator_core::state::{AuthStatus, Loaded, StateIo};
    use std::time::{SystemTime, UNIX_EPOCH};

    let cli = cli_binary();
    let http = FakeHttp {
        lose_token_reply: true,
        ..FakeHttp::new(false)
    };
    let fixture = Fixture::new();
    let expires = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + Duration::from_secs(300);
    let account = enroll(&fixture, expires.as_millis().try_into().unwrap());
    write_private(
        &fixture.store.root().join("codatord.json"),
        &json!({"claude_refresh":["work"]}),
    );
    std::thread::scope(|scope| {
        scope.spawn(|| http.serve());
        let _stop = StopOnDrop(&http.stop);
        let mut daemon = start(&fixture, &http);
        let output = fixture
            .cli(&cli)
            .args(["claude", "--model", "sonnet", "launch"])
            .output()
            .unwrap();
        assert_code(&output, 1);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("no eligible claude accounts"),
            "{output:?}"
        );
        assert_eq!(http.token.load(Ordering::SeqCst), 1);
        assert!(!account.native_dir.join("argv").exists());
        assert_unlocked(&fixture, &account);
        let Loaded::Valid(state) = fixture.store.state_io().load(&account).unwrap() else {
            panic!("expected refresh guard")
        };
        assert_eq!(state.auth.unwrap().status, AuthStatus::FateUnknown);
        assert!(matches!(fixture.call(&Request::Stop).unwrap(), Reply::Ok));
        daemon.wait();
    });
}

#[test]
fn an_explicit_launch_waits_when_prepare_finds_the_account_busy() {
    use rustix::fs::{FlockOperation, flock};

    let cli = cli_binary();
    let http = FakeHttp::new(false);
    let fixture = Fixture::new();
    let account = enroll(&fixture, 4_070_908_800_000);
    write_private(
        &fixture.store.root().join("codatord.json"),
        &json!({"claude_refresh":["work"]}),
    );
    std::thread::scope(|scope| {
        scope.spawn(|| http.serve());
        let _stop = StopOnDrop(&http.stop);
        let mut daemon = start(&fixture, &http);
        let (send, held) = std::sync::mpsc::channel();
        let (http, lock) = (&http, account.account_dir.join(".lock"));
        scope.spawn(move || {
            // The daemon holds the account lock while its Select probe waits on /usage. Queue
            // behind it, so the lock passes to this thread as Select ends and PrepareLaunch
            // finds it busy.
            while http.usage.load(Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock)
                .unwrap();
            flock(&file, FlockOperation::LockExclusive).unwrap();
            send.send(file).unwrap();
        });
        let (output, _) = release_when_waiting(
            fixture
                .cli(&cli)
                .args(["claude", "--account", "work", "--model", "sonnet", "launch"])
                .env("CODATOR_TEST_LOCK_WAIT_MS", "10000"),
            "codator: waiting for claude account work (busy)",
            || drop(held.recv().unwrap()),
        );
        assert_code(&output, 42);
        assert!(account.native_dir.join("argv").exists());
        assert_unlocked(&fixture, &account);
        assert!(matches!(fixture.call(&Request::Stop).unwrap(), Reply::Ok));
        daemon.wait();
    });
}
