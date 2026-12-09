use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::*;
use crate::test_support::{assert_lock_released, executable, fixture, wait_for_file, write};
use crate::{AUTH_ENV, args, env, probe_env};
use codator_core::quota::can_launch_explicit;
use codator_core::state::MemoryStateIo;

#[test]
fn env_removes_credential_sources_and_probe_retains_only_its_allowlist() {
    let allowed = [
        "HOME",
        "PATH",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TMPDIR",
        "TMP",
        "TEMP",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "CODEX_CA_CERTIFICATE",
        "SSL_CERT_DIR",
        "NODE_EXTRA_CA_CERTS",
    ];
    let ambient = [
        "GITHUB_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_ACCESS_KEY_ID",
        "XDG_DATA_HOME",
        "NODE_OPTIONS",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    ];
    let base: Vec<_> = allowed
        .iter()
        .chain(ambient.iter())
        .chain(AUTH_ENV)
        .chain(["CODEX_HOME", "CODEX_SQLITE_HOME"].iter())
        .map(|&name| {
            (
                OsString::from(name),
                OsString::from(format!("fixture-{name}")),
            )
        })
        .collect();
    let launch = env(Some(Path::new("/private/profile")), &base)
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let probe = probe_env(Path::new("/private/profile"), &base)
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    for key in AUTH_ENV {
        assert!(!launch.contains_key(std::ffi::OsStr::new(key)));
        assert!(!probe.contains_key(std::ffi::OsStr::new(key)));
    }
    for (key, value) in base {
        if allowed.iter().any(|name| key == *name) {
            assert_eq!(probe.get(&key), Some(&value));
        }
        if ambient.iter().any(|name| key == *name) {
            assert_eq!(launch.get(&key), Some(&value));
            assert!(!probe.contains_key(&key));
        }
    }
    for key in ["CODEX_HOME", "CODEX_SQLITE_HOME"] {
        assert_eq!(
            probe.get(std::ffi::OsStr::new(key)).unwrap(),
            "/private/profile"
        );
        assert_eq!(
            launch.get(std::ffi::OsStr::new(key)).unwrap(),
            "/private/profile"
        );
    }
}

#[test]
fn marketplace_prepend_uses_selected_canonical_home_and_keeps_native_args() {
    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("default/.tmp/bundled-marketplaces");
    let home = dir.path().join("pro\"file\nnext\x07\x7f");
    let market = home.join(".tmp/bundled-marketplaces");
    let alias = dir.path().join("alias");
    fs::create_dir_all(home.join(".tmp")).unwrap();
    std::os::unix::fs::symlink(&shared, &market).unwrap();
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let native = ["exec", "-c", "model=\"o3\"", "hi"].map(OsString::from);
    assert_eq!(args(&alias, &native), native);
    write(&shared.join("openai-bundled"), "not a directory");
    assert_eq!(args(&alias, &native), native);
    fs::remove_file(shared.join("openai-bundled")).unwrap();
    fs::create_dir(shared.join("openai-bundled")).unwrap();
    let actual = args(&alias, &native);
    assert_eq!(actual[0], "-c");
    assert_eq!(
        actual[1].to_string_lossy(),
        format!(
            "marketplaces.openai-bundled.source={}",
            market.join("openai-bundled").display()
        )
    );
    assert_eq!(actual[2..], native);
    assert_eq!(args(&dir.path().join("missing"), &native), native);
}

const PAID_ACCOUNT: &str =
    r#"'{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus","email":null}}}'"#;

fn write_probe_fixture(native: &Path, initialize: &str, identity: &str, usage: &str) {
    let script = r#"#!/bin/sh
set -eu
[ "$CODEX_HOME" = "$PWD" ] && [ "$CODEX_SQLITE_HOME" = "$PWD" ]
[ -z "${OPENAI_API_KEY-}" ] && [ -z "${CODEX_REFRESH_TOKEN_URL_OVERRIDE-}" ]
[ "$#" -eq 9 ]
[ "$1" = --config ] && [ "$2" = 'model_provider="openai"' ]
[ "$3" = --config ] && [ "$4" = 'openai_base_url="https://chatgpt.com/backend-api/codex"' ]
[ "$5" = --config ] && [ "$6" = 'chatgpt_base_url="https://chatgpt.com/backend-api"' ]
[ "$7" = app-server ] && [ "$8" = --listen ] && [ "$9" = stdio:// ]
IFS= read -r line
case "$line" in *'"method":"initialize"'*'"experimentalApi":false'*) ;; *) exit 97 ;; esac
printf '%s\n' '{"method":"noise"}' '{"id":"1","result":{"ignored":true}}' __INITIALIZE__
IFS= read -r line
case "$line" in *'"method":"initialized"'*) ;; *) exit 98 ;; esac
IFS= read -r line
case "$line" in *'"method":"account/read"'*'"refreshToken":false'*) ;; *) exit 99 ;; esac
printf '%s\n' '{"id":8,"result":{}}' __IDENTITY__
IFS= read -r line
case "$line" in *'"method":"account/rateLimits/read"'*) ;; *) exit 99 ;; esac
printf '%s\n' '{"method":"event","params":{}}' __USAGE__
"#;
    executable(
        native,
        &script
            .replace("__INITIALIZE__", initialize)
            .replace("__IDENTITY__", identity)
            .replace("__USAGE__", usage),
    );
}

#[test]
fn isolated_app_server_uses_protocol_fixture_and_ignores_other_ids() {
    let (dir, _, accounts) = fixture(Provider::Codex, &["work"]);
    let account = &accounts[0];
    let run = |name: &str, identity: &str, usage: &str| {
        let native = dir.path().join(name);
        write_probe_fixture(&native, r#"'{"id":1,"result":{}}'"#, identity, usage);
        probe_native(
            &native,
            account,
            &codator_core::env::current_env(),
            Instant::now() + Duration::from_secs(2),
            &Cancel::new(),
        )
    };
    let paid = PAID_ACCOUNT;
    let good = run(
        "usable",
        paid,
        r#"'{"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"spendControlReached":false,"primary":{"usedPercent":20,"windowDurationMins":300,"resetsAt":4102444800},"secondary":{"usedPercent":60,"windowDurationMins":10080,"resetsAt":4102444800}}}}'"#,
    );
    assert!(
        good.quota.eligible && good.quota.headroom == 40.0,
        "{good:?}"
    );
    assert_eq!(
        good.quota
            .windows
            .iter()
            .map(|w| w.label.as_str())
            .collect::<Vec<_>>(),
        ["5-hour limit", "Weekly limit"]
    );
    let transport = run(
        "transport",
        paid,
        r#"'{"id":3,"error":{"code":-1,"message":"network error: synthetic outage"}}'"#,
    );
    assert_eq!(
        transport.quota.probe_failure,
        Some(ProbeFailureKind::Transport)
    );
    assert!(can_launch_explicit(&transport.quota));
    assert!(!transport.quota.reason.contains("synthetic outage"));
    let malformed = run("malformed", paid, "'not-json'");
    assert_eq!(
        malformed.quota.probe_failure,
        Some(ProbeFailureKind::Malformed)
    );
    assert!(!can_launch_explicit(&malformed.quota));
    let auth = run(
        "signed-out",
        r#"'{"id":2,"result":{"account":null}}'"#,
        "unused",
    );
    assert_eq!(auth.details.auth_status, Some(AuthStatus::AuthExpired));
    let missing = run("missing-account", r#"'{"id":2,"result":{}}'"#, "unused");
    assert_eq!(
        missing.quota.probe_failure,
        Some(ProbeFailureKind::Malformed)
    );
    let api_key = run(
        "api-key",
        r#"'{"id":2,"result":{"account":{"type":"apiKey"}}}'"#,
        "unused",
    );
    assert!(api_key.quota.known && !api_key.quota.subscription && !api_key.quota.eligible);
    let unknown_plan = run(
        "unknown-plan",
        r#"'{"id":2,"result":{"account":{"type":"chatgpt","planType":"free"}}}'"#,
        "unused",
    );
    assert!(!unknown_plan.quota.subscription && !can_launch_explicit(&unknown_plan.quota));
    assert_eq!(
        unknown_plan.quota.reason,
        r#"account plan "free" is not a verified subscription"#
    );
}

#[test]
fn unverified_plan_names_only_short_plain_plans() {
    assert_eq!(
        unverified_plan(None),
        "account plan is not a verified subscription"
    );
    assert_eq!(
        unverified_plan(Some(" ")),
        "account plan is not a verified subscription"
    );
    assert_eq!(
        unverified_plan(Some("pro_v2")),
        r#"account plan "pro_v2" is not a verified subscription"#
    );
    for odd in ["Pro", "pro plan", "a\"b", &"x".repeat(33)] {
        assert_eq!(
            unverified_plan(Some(odd)),
            "account plan (unrecognised name) is not a verified subscription",
            "{odd:?}"
        );
    }
}

#[test]
fn native_rpc_auth_and_rate_limit_errors_gate_launch_and_redact_details() {
    const INITIALIZED: &str = r#"'{"id":1,"result":{}}'"#;
    let (dir, store, accounts) = fixture(Provider::Codex, &["work"]);
    let account = &accounts[0];
    let cancel = Cancel::new();
    let live = |native: &Path| {
        probe_native(
            native,
            account,
            &codator_core::env::current_env(),
            Instant::now() + Duration::from_secs(2),
            &cancel,
        )
    };
    let assert_auth = |outcome: &ProbeOutcome| {
        assert_eq!(outcome.quota.probe_failure, Some(ProbeFailureKind::Auth));
        assert_eq!(outcome.details.auth_status, Some(AuthStatus::AuthExpired));
        assert!(!outcome.quota.subscription);
        assert!(!can_launch_explicit(&outcome.quota));
        assert!(outcome.quota.reason.contains("codator login codex work"));
        assert!(!outcome.quota.reason.contains("synthetic-secret"));
    };

    for (name, initialize, identity) in [
        (
            "initialize-401",
            r#"'{"id":1,"error":{"code":401,"message":"synthetic-secret"}}'"#,
            PAID_ACCOUNT,
        ),
        (
            "account-401",
            INITIALIZED,
            r#"'{"id":2,"error":{"code":401,"message":"synthetic-secret"}}'"#,
        ),
    ] {
        let native = dir.path().join(name);
        write_probe_fixture(&native, initialize, identity, "unused");
        let outcome = live(&native);
        assert!(outcome.failed);
        assert_auth(&outcome);
    }

    let native = dir.path().join("usage-429");
    write_probe_fixture(
        &native,
        INITIALIZED,
        PAID_ACCOUNT,
        r#"'{"id":3,"error":{"code":429,"message":"synthetic-secret"}}'"#,
    );
    let limited = live(&native);
    assert_eq!(
        limited.quota.probe_failure,
        Some(ProbeFailureKind::RateLimit),
        "{limited:?}"
    );
    assert!(limited.quota.subscription && can_launch_explicit(&limited.quota));
    assert!(!limited.quota.eligible);
    assert!(!limited.quota.reason.contains("synthetic-secret"));

    let native = dir.path().join("usage-401");
    write_probe_fixture(
        &native,
        INITIALIZED,
        PAID_ACCOUNT,
        r#"'{"id":3,"error":{"code":401,"message":"synthetic-secret"}}'"#,
    );
    let _guard = store.lock(Provider::Codex, &account.name).unwrap();
    let state = store.state_io();
    let outcome = probe_with(&state, account, false, &cancel, SystemTime::now(), || {
        live(&native)
    });
    assert!(!outcome.failed);
    assert_auth(&outcome);
    let Loaded::Valid(saved) = state.load(account).unwrap() else {
        panic!("missing auth marker")
    };
    assert_eq!(saved.auth.unwrap().status, AuthStatus::AuthExpired);
    let persisted =
        fs::read_to_string(account.account_dir.join(codator_core::state::STATE_FILE)).unwrap();
    assert!(!persisted.contains("synthetic-secret"));
}

#[test]
fn auth_marker_survives_partial_failure_and_cancel_until_known_forced_probe() {
    let (_dir, _, accounts) = fixture(Provider::Codex, &["auth"]);
    let account = &accounts[0];
    let state = MemoryStateIo::default();
    let now = SystemTime::now();
    let cancel = Cancel::new();
    let run = |elapsed, force, quota: Quota| {
        probe_with(
            &state,
            account,
            force,
            &cancel,
            now + Duration::from_secs(elapsed),
            || ProbeOutcome {
                details: AccountDetails {
                    auth_status: Some(if quota.probe_failure == Some(ProbeFailureKind::Auth) {
                        AuthStatus::AuthExpired
                    } else {
                        AuthStatus::Ok
                    }),
                    ..AccountDetails::default()
                },
                quota,
                ..ProbeOutcome::default()
            },
        )
    };
    let valid = || Quota {
        subscription: true,
        known: true,
        ..Quota::default()
    };
    assert!(run(0, false, valid()).quota.known);
    assert!(state.raw(account).is_none());
    let auth = run(
        0,
        false,
        Quota {
            probe_failure: Some(ProbeFailureKind::Auth),
            ..Quota::default()
        },
    );
    assert_eq!(auth.details.auth_status, Some(AuthStatus::AuthExpired));
    let assert_fenced = |elapsed, force| {
        let got = probe_with(
            &state,
            account,
            force,
            &cancel,
            now + Duration::from_secs(elapsed),
            || panic!("auth fence must prevent a probe"),
        );
        assert_eq!(got.quota.probe_failure, Some(ProbeFailureKind::Auth));
    };
    assert_fenced(60, false);
    assert_fenced(9, true);
    for (index, kind) in [
        Some(ProbeFailureKind::Transport),
        Some(ProbeFailureKind::Malformed),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let got = run(
            10 * (index as u64 + 1),
            true,
            Quota {
                subscription: true,
                probe_failure: kind,
                ..Quota::default()
            },
        );
        assert_eq!(got.details.auth_status, Some(AuthStatus::AuthExpired));
    }
    let stopped = Cancel::new();
    let got = probe_with(
        &state,
        account,
        true,
        &stopped,
        now + Duration::from_secs(40),
        || {
            stopped.cancel();
            ProbeOutcome::default()
        },
    );
    assert!(got.cancelled);
    assert_fenced(49, true);
    let got = run(50, true, valid());
    assert!(got.quota.known && !got.quota.eligible);
    let Loaded::Valid(saved) = state.load(account).unwrap() else {
        panic!("no state")
    };
    assert_eq!(saved.auth.unwrap().status, AuthStatus::Ok);
    assert!(run(50, false, valid()).quota.known);
}

#[test]
fn unsafe_or_invalid_state_and_failed_writes_refuse_allowance() {
    let (_dir, _, accounts) = fixture(Provider::Codex, &["auth"]);
    let account = &accounts[0];
    let state = MemoryStateIo::default();
    let cancel = Cancel::new();
    let now = SystemTime::now();
    let raw = br#"{"schema_version":2,"provider":"codex","future":42,"probe":{"outcome":"auth","attempted_at":"nonsense","future_probe":99}}"#;
    state.put_raw(account, raw.to_vec());
    let invalid = probe_with(&state, account, false, &cancel, now, || {
        panic!("invalid state allowed a probe")
    });
    assert_eq!(invalid.details.next_probe_at, Some(now + RESERVATION));
    let cached: Value = serde_json::from_slice(&state.raw(account).unwrap()).unwrap();
    assert_eq!(cached["future"], 42);
    assert_eq!(cached["probe"]["future_probe"], 99);
    assert_eq!(cached["probe"]["outcome"], "reserved");
    let reserved = probe_with(
        &state,
        account,
        true,
        &cancel,
        now + Duration::from_secs(59),
        || panic!("active reservation allowed a probe"),
    );
    assert_eq!(reserved.details.next_probe_at, Some(now + RESERVATION));
    let later = now + RESERVATION;
    probe_with(&state, account, false, &cancel, later, || {
        failure(account, Quota::default(), ProbeFailureKind::Auth, false)
    });
    let result_write_failure = probe_with(&state, account, true, &cancel, later + FENCE, || {
        *state.fail_store.lock().unwrap() = Some(std::io::ErrorKind::PermissionDenied);
        ProbeOutcome {
            quota: Quota {
                subscription: true,
                known: true,
                eligible: true,
                ..Quota::default()
            },
            details: AccountDetails {
                auth_status: Some(AuthStatus::Ok),
                ..AccountDetails::default()
            },
            ..ProbeOutcome::default()
        }
    });
    assert!(!result_write_failure.quota.eligible && result_write_failure.failed);
    let denied = probe_with(&state, account, false, &cancel, later + 2 * FENCE, || {
        panic!("auth cleared despite failed write")
    });
    assert_eq!(denied.details.auth_status, Some(AuthStatus::AuthExpired));
    let failed = probe_with(&state, account, true, &cancel, later + 2 * FENCE, || {
        panic!("cannot write refresh fence")
    });
    assert!(failed.failed && !failed.quota.eligible);
}

#[test]
fn cancellation_releases_lock_even_when_escaped_descendant_holds_stdout() {
    let (dir, store, accounts) = fixture(Provider::Codex, &["work"]);
    let account = &accounts[0];
    let native = dir.path().join("codex");
    executable(
        &native,
        r#"#!/bin/sh
exec /usr/bin/python3 -c '
import os, time
from pathlib import Path
if os.fork() == 0:
    os.setsid()
    Path("escaped.pid").write_text(str(os.getpid()))
    time.sleep(20)
    os._exit(0)
time.sleep(20)
'
"#,
    );
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let _guard = store.lock(Provider::Codex, &account.name).unwrap();
            probe_with(
                &store.state_io(),
                account,
                false,
                &cancel,
                SystemTime::now(),
                || {
                    probe_native(
                        &native,
                        account,
                        &codator_core::env::current_env(),
                        Instant::now() + PROBE_TIMEOUT,
                        &cancel,
                    )
                },
            )
        });
        let pid = wait_for_file(&account.native_dir.join("escaped.pid"))
            .parse()
            .unwrap();
        assert!(store.lock(Provider::Codex, &account.name).is_err());
        cancel.cancel();
        let result = worker.join().unwrap();
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_raw(pid).unwrap(),
            rustix::process::Signal::KILL,
        );
        assert!(result.cancelled);
        assert_lock_released(&store, account);
    });
}

#[test]
fn file_state_ignores_go_probe_marker_and_refuses_unsafe_v2_state() {
    let (_dir, store, accounts) = fixture(Provider::Codex, &["work"]);
    let account = &accounts[0];
    let _guard = store.lock(Provider::Codex, &account.name).unwrap();
    let state = store.state_io();
    let old_marker = account.account_dir.join(".codex-probe.json");
    let old_temp = account.account_dir.join(".codex-probe.tmp");
    for path in [&old_marker, &old_temp] {
        write(path, "legacy marker must stay untouched");
    }
    let now = SystemTime::now();
    let cancel = Cancel::new();
    let outcome = probe_with(&state, account, false, &cancel, now, || {
        failure(account, Quota::default(), ProbeFailureKind::Auth, false)
    });
    assert_eq!(outcome.details.auth_status, Some(AuthStatus::AuthExpired));
    for path in [&old_marker, &old_temp] {
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "legacy marker must stay untouched"
        );
    }
    let path = account.account_dir.join(codator_core::state::STATE_FILE);
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&old_marker, &path).unwrap();
    let outcome = probe_with(&state, account, true, &cancel, now, || {
        panic!("unsafe state allowed probe")
    });
    assert!(outcome.failed && !outcome.quota.eligible);
    assert_eq!(fs::read_link(path).unwrap(), old_marker);
}
