use super::*;
use crate::test_support::{assert_lock_released, config_editor, executable, fixture, read, write};
use std::io::sink;
use std::os::fd::AsFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;
use std::time::Duration;

const LOGIN_FAILURE_TEST: &str = "CODATOR_TEST_MCP_LOGIN_SHARING_ERROR";

struct TestStore {
    dir: tempfile::TempDir,
    store: Store,
    accounts: Vec<Account>,
    editor: PathBuf,
}

impl TestStore {
    fn new() -> Self {
        let (dir, store, accounts) = fixture(Provider::Codex, &["one", "two", "three"]);
        let editor = config_editor(dir.path());
        for account in &accounts {
            set(
                account,
                json!({"model":account.name,"mcp_oauth_credentials_store":"keyring"}),
            );
            write(
                &account.native_dir.join("auth.json"),
                format!("isolated subscription: {}", account.name),
            );
        }
        Self {
            dir,
            store,
            accounts,
            editor,
        }
    }

    fn sync(&self, enable: bool) -> Result<bool, String> {
        sync_with(&self.store, enable, &mut sink(), &Cancel::new(), || {
            Ok(self.editor.clone())
        })
    }
}

fn set(account: &Account, config: Value) {
    write(&account.native_dir.join(CONFIG), config.to_string());
}

fn get(account: &Account) -> Value {
    serde_json::from_str(&read(&account.native_dir.join(CONFIG))).unwrap()
}

fn add_server(account: &Account, name: &str, url: &str) -> Value {
    let mut config = get(account);
    if !config["mcp_servers"].is_object() {
        config["mcp_servers"] = json!({});
    }
    config["mcp_servers"][name] = json!({"url":url,"http_headers":{"X-Tenant":"same-tenant"}});
    set(account, config.clone());
    config
}

#[test]
fn sync_propagates_updates_deletions_and_new_profiles_without_touching_other_config() {
    let test = TestStore::new();
    let first = &test.accounts[0];
    let last = &test.accounts[2];
    let initial = add_server(first, "example", "https://mcp.example.test/mcp");
    assert_eq!(test.sync(true), Ok(true));
    for account in &test.accounts {
        let config = get(account);
        assert_eq!(config["model"], account.name);
        assert_eq!(config["mcp_servers"], initial["mcp_servers"]);
        assert_eq!(
            read(&account.native_dir.join("auth.json")),
            format!("isolated subscription: {}", account.name)
        );
    }
    assert_eq!(
        sync_with(&test.store, false, &mut sink(), &Cancel::new(), || panic!(
            "hash fast path started a subprocess"
        )),
        Ok(true)
    );
    let mut second = get(&test.accounts[1]);
    second["model"] = "only-two".into();
    second["mcp_servers"]["example"]["url"] = "https://changed.example.test/mcp".into();
    set(&test.accounts[1], second.clone());
    assert_eq!(test.sync(false), Ok(true));
    for account in &test.accounts {
        assert_eq!(get(account)["mcp_servers"], second["mcp_servers"]);
    }
    let mut third = get(last);
    third["mcp_servers"]
        .as_object_mut()
        .unwrap()
        .remove("example");
    set(last, third);
    assert_eq!(test.sync(false), Ok(true));
    for account in &test.accounts {
        assert_eq!(get(account)["mcp_servers"], json!({}));
    }
    assert_eq!(get(&test.accounts[1])["model"], "only-two");
    let fourth = test.store.ensure_account(Provider::Codex, "four").unwrap();
    assert_eq!(test.sync(false), Ok(true));
    assert_eq!(get(&fourth)["mcp_oauth_credentials_store"], "keyring");
    assert!(!fourth.native_dir.join(CONFIG_BACKUP).exists());
}

#[test]
fn broadcast_checkpoint_survives_native_rejection_and_preserves_backup() {
    let test = TestStore::new();
    let configuration = add_server(&test.accounts[0], "new", "https://mcp.example.test/mcp");
    let second = &test.accounts[1];
    let before = read(&second.native_dir.join(CONFIG));
    let reject = second.native_dir.join("reject-write");
    write(&reject, "");
    let err = test.sync(true).unwrap_err();
    assert!(err.contains("RPC -32000"));
    assert!(!err.contains("synthetic credential"));
    assert_eq!(read(&second.native_dir.join(CONFIG_BACKUP)), before);
    assert_eq!(
        second
            .native_dir
            .join(CONFIG_BACKUP)
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let root = open_path_root(test.store.root(), false, true).unwrap();
    let accepted = read_shared(&root).unwrap().unwrap();
    assert!(accepted.servers.contains_key("new"));
    assert!(!accepted.profiles[&second.name].servers.contains_key("new"));
    fs::remove_file(reject).unwrap();
    assert_eq!(test.sync(false), Ok(true));
    for account in &test.accounts {
        assert_eq!(get(account)["mcp_servers"], configuration["mcp_servers"]);
    }
    assert_eq!(read(&second.native_dir.join(CONFIG_BACKUP)), before);
}

#[test]
fn sync_refuses_conflicts_unsafe_configs_and_file_based_credentials() {
    let test = TestStore::new();
    assert_eq!(
        sync_with(&test.store, false, &mut sink(), &Cancel::new(), || panic!(
            "opted in unexpectedly"
        )),
        Ok(false)
    );
    let account = &test.accounts[0];
    let private = account.native_dir.join(CONFIG);
    fs::set_permissions(&private, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        test.sync(true)
            .unwrap_err()
            .contains("private regular file")
    );
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = get(account);
    config["mcp_oauth_credentials_store"] = "file".into();
    set(account, config.clone());
    let credential = account.native_dir.join(".credentials.json");
    write(&credential, "synthetic-private-credentials");
    assert!(test.sync(true).unwrap_err().contains("file-based"));
    assert!(!test.store.root().join(SHARED_FILE).exists());
    assert_eq!(get(account)["mcp_oauth_credentials_store"], "file");
    fs::remove_file(credential).unwrap();
    assert_eq!(test.sync(true), Ok(true));
    for (i, account) in test.accounts[..2].iter().enumerate() {
        add_server(
            account,
            "same-name",
            &format!("https://server{i}.example.test"),
        );
    }
    let before = get(&test.accounts[2]);
    assert!(test.sync(false).unwrap_err().contains("conflicting MCP"));
    assert_eq!(get(&test.accounts[2]), before);
}

#[test]
fn busy_unsafe_and_conflicting_sharing_warn_in_sessions_and_fail_native_mcp() {
    for case in ["busy", "unsafe", "conflict"] {
        let test = TestStore::new();
        assert_eq!(test.sync(true), Ok(true));
        let locked = match case {
            "busy" => {
                add_server(&test.accounts[0], "new", "https://mcp.example.test");
                Some(
                    test.store
                        .lock(Provider::Codex, &test.accounts[1].name)
                        .unwrap(),
                )
            }
            "unsafe" => {
                fs::set_permissions(
                    &test.accounts[1].native_dir,
                    fs::Permissions::from_mode(0o755),
                )
                .unwrap();
                None
            }
            _ => {
                add_server(&test.accounts[0], "new", "https://one.example.test");
                add_server(&test.accounts[1], "new", "https://two.example.test");
                None
            }
        };
        let cancel = Cancel::new();
        let sync = |out: &mut dyn Write| {
            sync_with(&test.store, false, out, &cancel, || Ok(test.editor.clone()))
        };
        let mut out = Vec::new();
        assert_eq!(
            sync_for_session(&["resume".into(), "--last".into()], &mut out, &cancel, sync),
            Ok(())
        );
        assert!(String::from_utf8_lossy(&out).contains("warning: MCP settings were not shared"));
        assert!(
            sync_for_session(
                &["mcp".into(), "logout".into(), "posthog".into()],
                &mut sink(),
                &cancel,
                sync
            )
            .is_err()
        );
        assert_eq!(
            sync_for_session(&["--".into(), "mcp".into()], &mut sink(), &cancel, sync),
            Ok(())
        );
        assert!(test.sync(true).is_err());
        assert_login_stops_at_sharing_error(&test, case);
        cancel.cancel();
        assert_eq!(
            sync_for_session(&[], &mut sink(), &cancel, sync),
            Err("operation cancelled".into())
        );
        drop(locked);
        if case == "busy" {
            assert_lock_released(&test.store, &test.accounts[1]);
            assert_eq!(test.sync(false), Ok(true));
            assert!(get(&test.accounts[1])["mcp_servers"].get("new").is_some());
        }
    }
}

fn assert_login_stops_at_sharing_error(test: &TestStore, case: &str) {
    let expected_error = match case {
        "busy" => "account is busy",
        "unsafe" => "cannot share MCP settings with unsafe profile",
        _ => "conflicting MCP edits",
    };
    let bin = test.dir.path().join("login-bin");
    // Sharing may need the configuration app-server. The login app-server
    // keeps the caller's working directory, so detect an attempted OAuth run.
    executable(
        &bin.join("codex"),
        r#"#!/bin/sh
bin=$(/usr/bin/dirname "$0")
if [ "$PWD" != "$CODEX_HOME" ]; then
    printf 'started\n' > "$bin/oauth-started"
    exit 97
fi
exec "$bin/../bin/codex" "$@"
"#,
    );
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mcp_share::tests::login_mcp_sharing_failure_child",
            "--nocapture",
        ])
        .current_dir(test.dir.path())
        .env("PATH", &bin)
        .env(LOGIN_FAILURE_TEST, expected_error)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{case}: {stdout}\n{}",
        String::from_utf8_lossy(&result.stderr),
    );
    assert!(
        !bin.join("oauth-started").exists(),
        "{case}: started native OAuth"
    );
}

#[test]
fn login_mcp_sharing_failure_child() {
    let Ok(expected_error) = std::env::var(LOGIN_FAILURE_TEST) else {
        return;
    };
    let store = Store::new(&std::env::current_dir().unwrap().join("data")).unwrap();
    let (input, _writer) = rustix::pipe::pipe().unwrap();
    let inv = crate::McpInvocation::Login {
        server: "posthog".into(),
        account: Some("one".into()),
        timeout: Duration::from_secs(30),
        scopes: Vec::new(),
    };
    let mut out = Vec::new();
    let err = crate::login_mcp(&store, &inv, input.as_fd(), &mut out, &Cancel::new()).unwrap_err();
    assert!(err.contains(&expected_error), "{err}");
    assert!(
        out.is_empty(),
        "login was announced despite sharing failure"
    );
}

#[test]
fn linking_keeps_servers_and_content_changes_propagate_with_links_unchanged() {
    let test = TestStore::new();
    let server = add_server(&test.accounts[0], "example", "https://mcp.example.test/mcp");
    assert_eq!(test.sync(true), Ok(true));
    let shared = test.dir.path().join(".codex/config.toml");
    write(&shared, r#"{"model":"plain"}"#);
    // shareConfig's regular merge path is tested separately. Here the profiles
    // change from distinct files to one linked config with no server entries.
    for account in &test.accounts {
        fs::remove_file(account.native_dir.join(CONFIG)).unwrap();
        symlink(&shared, account.native_dir.join(CONFIG)).unwrap();
    }
    assert_eq!(test.sync(false), Ok(true));
    let linked = get(&test.accounts[0]);
    assert_eq!(linked["model"], "plain");
    assert_eq!(linked["mcp_oauth_credentials_store"], "keyring");
    assert_eq!(linked["mcp_servers"], server["mcp_servers"]);
    for account in &test.accounts {
        assert_eq!(
            fs::read_link(account.native_dir.join(CONFIG)).unwrap(),
            shared
        );
        assert_eq!(
            read(&account.native_dir.join("auth.json")),
            format!("isolated subscription: {}", account.name)
        );
    }
    let edited = add_server(
        &test.accounts[2],
        "second",
        "https://second.example.test/mcp",
    );
    assert_eq!(test.sync(false), Ok(true));
    let root = open_path_root(test.store.root(), false, true).unwrap();
    let state = read_shared(&root).unwrap().unwrap();
    assert_eq!(state.profiles.len(), 1);
    assert_eq!(state.servers.len(), 2);
    assert_eq!(get(&test.accounts[0])["mcp_servers"], edited["mcp_servers"]);
    assert_eq!(
        fs::read_link(test.accounts[1].native_dir.join(CONFIG)).unwrap(),
        shared
    );
}

#[test]
fn go_shared_state_format_round_trips_and_conflicting_new_profile_is_refused() {
    let (dir, _, _) = fixture(Provider::Codex, &[]);
    let root = open_path_root(dir.path(), false, true).unwrap();
    let go = br#"{
  "version": 1,
  "servers": {
    "example": {
      "url": "https://mcp.example.test/mcp?one=1\u0026two=2"
    }
  },
  "profiles": {
    "work": {
      "fingerprint": "synthetic",
      "servers": {},
      "store": "keyring"
    }
  }
}
"#;
    write(&root.path().join(SHARED_FILE), go);
    let state = read_shared(&root).unwrap().unwrap();
    assert_eq!(state.version, 1);
    write_shared(&root, &state).unwrap();
    assert_eq!(fs::read(root.path().join(SHARED_FILE)).unwrap(), go);
    let current = BTreeMap::from([(
        "new".into(),
        Profile {
            servers: BTreeMap::from([(
                "example".into(),
                json!({"url":"https://other.example.test"}),
            )]),
            ..Profile::default()
        },
    )]);
    assert!(
        merge_shared(&state, current)
            .unwrap_err()
            .contains("new profile")
    );
}
