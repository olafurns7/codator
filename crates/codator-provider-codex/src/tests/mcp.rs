use super::*;
use crate::test_support::{
    assert_lock_released, assert_stopped, executable, fixture, read, wait_for_file,
};
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc::{Sender, channel};

fn parse(args: &[&str]) -> Result<McpInvocation, String> {
    parse_mcp_invocation(&args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>())
}

#[test]
fn parses_go_mcp_options_and_rejects_bad_timeout_scope_and_profile() {
    assert_eq!(parse(&["share"]), Ok(McpInvocation::Share));
    assert_eq!(
        parse(&["login", "posthog"]),
        Ok(McpInvocation::Login {
            server: "posthog".into(),
            account: None,
            timeout: Duration::from_secs(1800),
            scopes: vec![],
        })
    );
    assert_eq!(
        parse(&[
            "login",
            "posthog",
            "--account",
            "work",
            "--timeout",
            "10m",
            "--scopes",
            "openid,user:read"
        ]),
        Ok(McpInvocation::Login {
            server: "posthog".into(),
            account: Some("work".into()),
            timeout: Duration::from_secs(600),
            scopes: vec!["openid".into(), "user:read".into()]
        })
    );
    for (duration, seconds) in [
        (".5m", 30),
        ("1h30m", 5400),
        ("24h", 86400),
        ("1500ms500ms", 2),
        ("+1000ms", 1),
    ] {
        let McpInvocation::Login { timeout, .. } =
            parse(&["login", "srv", "-timeout", duration, "--"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(timeout, Duration::from_secs(seconds), "{duration}");
    }
    for args in [
        &[][..],
        &["login"],
        &["logout", "posthog"],
        &["share", "unexpected"],
        &["login", "posthog", "--account", "../outside"],
        &["login", "posthog", "--account", ""],
        &["login", "posthog", "--timeout", "0s"],
        &["login", "posthog", "--timeout", "1500ms"],
        &["login", "posthog", "--timeout", "25h"],
        &["login", "posthog", "--scopes", "user:read,,openid"],
        &["login", "posthog", "--scopes", "invalid scope"],
        &["login", "posthog", "unexpected"],
        &["login", "posthog", "--timeout", "-1s"],
        &["login", "posthog", "--timeout", "1d"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
    for args in [
        &["--help"][..],
        &["share", "--help"],
        &["login", "--help"],
        &["login", "posthog", "--help"],
    ] {
        assert_eq!(parse(args), Ok(McpInvocation::Help), "{args:?}");
    }
}

#[test]
fn mcp_account_selection_uses_explicit_or_inherited_profile_without_rotation() {
    let (_dir, store, accounts) = fixture(Provider::Codex, &["first"]);
    assert_eq!(
        login_account(&store, None, None, false).unwrap(),
        accounts[0]
    );
    let second = store.ensure_account(Provider::Codex, "second").unwrap();
    assert_eq!(
        login_account(&store, None, Some(&second.native_dir), false).unwrap(),
        second
    );
    assert_eq!(
        login_account(&store, Some("first"), Some(&second.native_dir), false).unwrap(),
        accounts[0]
    );
    assert!(login_account(&store, None, None, false).is_err());
    assert!(login_account(&store, None, Some(Path::new("/unrelated")), false).is_err());
    assert!(login_account(&store, Some("missing"), Some(&second.native_dir), false).is_err());
    assert_eq!(
        login_account(&store, None, None, true).unwrap(),
        accounts[0]
    );
    fs::set_permissions(&second.native_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        login_account(&store, Some("second"), None, false)
            .unwrap_err()
            .contains("unsafe native directory")
    );
}

struct Output {
    auth: Sender<String>,
    text: Vec<u8>,
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.text.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(url) = String::from_utf8_lossy(&self.text)
            .lines()
            .find(|line| line.starts_with("https://oauth.example.test/"))
        {
            let _ = self.auth.send(url.to_owned());
        }
        Ok(())
    }
}

const LOGIN: &str = r#"#!/bin/sh
exec 3<&0
exec /usr/bin/python3 - "$@" <<'CODATOR_FIXTURE'
import http.server, json, os, sys, threading, urllib.parse
from pathlib import Path
assert sys.argv[1:] == ["app-server", "--listen", "stdio://"]
scenario = "__SCENARIO__"
home = Path(os.environ["CODEX_HOME"])
def respond(id, result):
    print(json.dumps({"id": id, "result": result}), flush=True)
def complete(success):
    print(json.dumps({"method":"mcpServer/oauthLogin/completed","params":{"name":"synthetic","threadId":None,"success":success,"error":"synthetic-callback-code"}}), flush=True)
class Callback(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        assert url.path == "/callback/synthetic"
        assert urllib.parse.parse_qs(url.query) == {"code":["synthetic-callback-code"],"state":["synthetic-state"]}
        if scenario != "oauth-failure":
            (home / "synthetic-credential").write_text("saved by native stub")
        self.send_response(200)
        self.end_headers()
        complete(scenario != "oauth-failure")
with open("/proc/self/fd/3") as rpc:
    for line in rpc:
        req = json.loads(line)
        method = req["method"]
        if method == "initialize":
            respond(req["id"], {"codexHome":str(home / "wrong") if scenario == "wrong-profile" else str(home)})
        elif method == "initialized":
            continue
        elif method == "mcpServer/oauth/login":
            (home / "request.json").write_text(json.dumps({
                "params":req["params"], "cwd":os.getcwd(), "home":str(home),
                "sqliteHome":os.environ["CODEX_SQLITE_HOME"], "apiKey":os.environ.get("OPENAI_API_KEY"),
                "pid":os.getpid()
            }))
            listener = http.server.HTTPServer(("127.0.0.1",0), Callback)
            threading.Thread(target=listener.serve_forever, daemon=True).start()
            if scenario == "early-completion":
                complete(True)
            redirect = "http://127.0.0.1:%s/callback/synthetic" % listener.server_port
            respond(req["id"], {"authorizationUrl":"https://oauth.example.test/authorize?" + urllib.parse.urlencode({"redirect_uri":redirect,"state":"synthetic-state"})})
        else:
            raise RuntimeError(method)
CODATOR_FIXTURE
"#;

#[test]
fn login_oauth_uses_native_process_and_keeps_lock_through_callback_completion() {
    for scenario in [
        "success",
        "shared-no-account",
        "explicit-scopes",
        "oauth-failure",
        "wrong-profile",
        "cancel",
        "early-completion",
    ] {
        let (dir, store, accounts) = fixture(Provider::Codex, &["work"]);
        let work = &accounts[0];
        let shared = scenario == "shared-no-account";
        if shared {
            store.ensure_account(Provider::Codex, "z-other").unwrap();
        }
        let native = dir.path().join("codex");
        executable(&native, &LOGIN.replace("__SCENARIO__", scenario));
        let inv = if scenario == "explicit-scopes" {
            parse(&[
                "login",
                "synthetic",
                "--account",
                "work",
                "--timeout",
                "2m",
                "--scopes",
                "openid,user:read",
            ])
        } else {
            parse(&["login", "synthetic"])
        }
        .unwrap();
        let inherited = if shared {
            None
        } else if scenario == "explicit-scopes" {
            Some(Path::new("/unrelated"))
        } else {
            Some(work.native_dir.as_path())
        };
        let McpInvocation::Login { account, .. } = &inv else {
            panic!()
        };
        let selected = login_account(&store, account.as_deref(), inherited, shared).unwrap();
        let (input, writer) = rustix::pipe::pipe().unwrap();
        let mut writer = std::fs::File::from(writer);
        let cancel = Cancel::new();
        let (auth, seen) = channel();
        let mut out = Output {
            auth,
            text: Vec::new(),
        };
        let (finished, login_outcome) = channel();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let result = login_selected(
                    &store,
                    (&selected, shared),
                    &native,
                    &inv,
                    input.as_fd(),
                    &mut out,
                    &cancel,
                );
                let _ = finished.send(result);
            });
            let finish = || match login_outcome.recv_timeout(Duration::from_secs(3)) {
                Ok(result) => result,
                Err(err) => {
                    cancel.cancel();
                    panic!("{scenario} did not finish: {err}");
                }
            };
            if scenario == "wrong-profile" {
                return finish();
            }
            let auth = match seen.recv_timeout(Duration::from_secs(3)) {
                Ok(auth) => auth,
                Err(err) => {
                    cancel.cancel();
                    let error = finish();
                    panic!("{scenario} did not return authorization URL: {err}; {error:?}");
                }
            };
            let request = wait_for_file(&work.native_dir.join("request.json"));
            let observed: Value = serde_json::from_str(&request).unwrap();
            if scenario != "early-completion" {
                assert!(store.lock(Provider::Codex, "work").is_err());
            }
            match scenario {
                "cancel" => cancel.cancel(),
                "early-completion" => {}
                _ => {
                    let uri: http::Uri = auth.parse().unwrap();
                    let target = uri
                        .query()
                        .unwrap()
                        .split('&')
                        .find_map(|p| p.strip_prefix("redirect_uri="))
                        .unwrap();
                    let redirect = percent_encoding::percent_decode_str(target)
                        .decode_utf8()
                        .unwrap();
                    writeln!(
                        writer,
                        "{redirect}?code=synthetic-callback-code&state=stale-state"
                    )
                    .unwrap();
                    writeln!(
                        writer,
                        "{redirect}?code=synthetic-callback-code&state=synthetic-state"
                    )
                    .unwrap();
                }
            }
            // In particular, cancellation and early completion must return with
            // the stdin pipe still open and silent.
            let result = finish();
            assert_lock_released(&store, work);
            assert_stopped(&observed["pid"].to_string());
            assert_eq!(
                observed["home"].as_str().map(Path::new),
                Some(work.native_dir.as_path())
            );
            assert_eq!(observed["sqliteHome"], observed["home"]);
            assert_eq!(
                observed["cwd"].as_str().map(Path::new),
                Some(std::env::current_dir().unwrap().as_path())
            );
            assert!(observed["apiKey"].is_null());
            if scenario == "explicit-scopes" {
                assert_eq!(observed["params"]["scopes"], json!(["openid", "user:read"]));
                assert_eq!(observed["params"]["timeoutSecs"], 120);
            } else {
                assert!(observed["params"].get("scopes").is_none());
                assert_eq!(observed["params"]["timeoutSecs"], 1800);
            }
            result
        });
        let output = String::from_utf8(out.text).unwrap();
        match scenario {
            "wrong-profile" => {
                assert!(result.unwrap_err().contains("selected profile"));
                assert!(!work.native_dir.join("request.json").exists());
            }
            "cancel" => assert_eq!(result, Err("operation cancelled".into())),
            "oauth-failure" => {
                let error = result.unwrap_err();
                assert!(error.contains("OAuth failure"));
                assert!(!error.contains("synthetic-callback-code"));
            }
            _ => {
                assert_eq!(result, Ok(()), "{scenario}");
                assert!(output.contains("OAuth login completed"));
                if scenario != "early-completion" {
                    assert!(output.contains("Callback not accepted"));
                    assert_eq!(
                        read(&work.native_dir.join("synthetic-credential")),
                        "saved by native stub"
                    );
                }
            }
        }
        assert!(!output.contains("synthetic-callback-code"), "{output}");
    }
}
