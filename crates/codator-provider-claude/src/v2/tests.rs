use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::thread;

use codator_core::failure::ProbeFailureKind;
use codator_core::quota::can_launch_explicit;
use codator_core::state::{Loaded, MemoryStateIo, StateError};
use serde_json::{Value, json};

use super::*;
use crate::tests::{self as fixtures, executable, wait_for_account_lock, write};
use crate::timestamp;

const ACCESS: &str = "fixture-secret-first-access";
const REFRESH: &str = "fixture-secret-first-refresh";
const NEXT_ACCESS: &str = "fixture-secret-next-access";
const NEXT_REFRESH: &str = "fixture-secret-next-refresh";
// Shape of a live `/api/oauth/profile` body for a Max account (identity values replaced).
const PROFILE: &str = r#"{"account":{"email":"work@example.test","has_claude_max":true,"has_claude_pro":false},"organization":{"uuid":"org-1","organization_type":"claude_max","rate_limit_tier":"default_claude_max_20x","billing_type":"stripe_subscription"}}"#;
const ENABLED: Policy = Policy {
    refresh_enabled: true,
};
const READ_ONLY: Policy = Policy {
    refresh_enabled: false,
};

type Reply = Result<HttpResponse, HttpError>;
type GetHook = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct Mock {
    usage: Mutex<VecDeque<Reply>>,
    tokens: Mutex<VecDeque<Reply>>,
    profiles: Mutex<VecDeque<Reply>>,
    getters: Mutex<Vec<String>>,
    posts: Mutex<usize>,
    on_get: Option<GetHook>,
    on_post: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Mock {
    fn new(
        usage: impl IntoIterator<Item = Reply>,
        tokens: impl IntoIterator<Item = Reply>,
    ) -> Self {
        Self {
            usage: Mutex::new(usage.into_iter().collect()),
            tokens: Mutex::new(tokens.into_iter().collect()),
            ..Self::default()
        }
    }

    fn posts(&self) -> usize {
        *self.posts.lock().unwrap()
    }

    fn gets(&self, suffix: &str) -> usize {
        self.getters
            .lock()
            .unwrap()
            .iter()
            .filter(|url| url.ends_with(suffix))
            .count()
    }
}

impl Http for Mock {
    fn get(&self, url: &str, bearer: &str, _: Instant, _: &Cancel) -> Reply {
        self.getters.lock().unwrap().push(url.to_owned());
        if let Some(callback) = &self.on_get {
            callback(bearer);
        }
        if url.ends_with("/profile") {
            if let Some(reply) = self.profiles.lock().unwrap().pop_front() {
                return reply;
            }
            return Ok(HttpResponse {
                status: 200,
                retry_after: None,
                body: PROFILE.as_bytes().to_vec(),
            });
        }
        self.usage
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected usage GET")
    }

    fn post_form_json(&self, url: &str, body: &Value, deadline: Instant, _: &Cancel) -> Reply {
        assert!(url.ends_with("/v1/oauth/token"));
        assert!(deadline > Instant::now() + Duration::from_secs(25));
        assert_eq!(body["grant_type"], "refresh_token");
        assert_eq!(body["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
        assert!(body["refresh_token"] == REFRESH || body["refresh_token"] == NEXT_REFRESH);
        *self.posts.lock().unwrap() += 1;
        if let Some(callback) = &self.on_post {
            callback();
        }
        self.tokens
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected token POST")
    }
}

fn reply(status: u16, body: Value) -> Reply {
    Ok(HttpResponse {
        status,
        retry_after: None,
        body: serde_json::to_vec(&body).unwrap(),
    })
}

fn issued(refresh: Option<&str>) -> Reply {
    reply(
        200,
        json!({
            "access_token": NEXT_ACCESS, "refresh_token": refresh,
            "expires_in": 3600, "scope":"user:profile user:inference",
            "ignore": "unrecognized-provider-field",
        }),
    )
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    account: Account,
    endpoints: Endpoints,
    now: SystemTime,
}

impl Fixture {
    fn new() -> Self {
        let root = fixtures::tempdir();
        let (store, account) = fixtures::account(root.path());
        let this = Self {
            _root: root,
            store,
            account,
            endpoints: Endpoints::production(),
            now: fixtures::now(),
        };
        this.credentials(ACCESS, REFRESH, 3600);
        write(
            &this.account.native_dir.join(".config.json"),
            r#"{"oauthAccount":{"emailAddress":"work@example.test","organizationUuid":"org-1"}}"#,
            0o600,
        );
        this
    }

    fn path(&self) -> PathBuf {
        self.account.native_dir.join(".credentials.json")
    }

    fn disk(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path()).unwrap()).unwrap()
    }

    fn credentials(&self, access: &str, refresh: &str, lifetime: u64) {
        write(
            &self.path(),
            record(access, refresh, self.now + Duration::from_secs(lifetime)).to_string(),
            0o600,
        );
    }

    fn observe(
        &self,
        state: &dyn StateIo,
        http: &dyn Http,
        policy: Policy,
        after: u64,
        force: bool,
    ) -> ProbeOutcome {
        let _lock = wait_for_account_lock(&self.store, &self.account);
        observe(
            &self.store,
            state,
            &self.account,
            Some(ModelFamily::Opus),
            force,
            &policy,
            http,
            &self.endpoints,
            self.now + Duration::from_secs(after),
            &Cancel::new(),
        )
    }

    fn prepare(&self, state: &dyn StateIo, http: &dyn Http) -> Result<(), String> {
        let _lock = wait_for_account_lock(&self.store, &self.account);
        prepare_launch(
            &self.store,
            state,
            &self.account,
            &ENABLED,
            http,
            &self.endpoints,
            self.now,
            &Cancel::new(),
        )
    }

    fn recover(&self, state: &dyn StateIo) {
        let _lock = wait_for_account_lock(&self.store, &self.account);
        recover(&self.store, state, &self.account, self.now).unwrap();
    }

    fn saved(&self, state: &dyn StateIo) -> StateV2 {
        let Loaded::Valid(saved) = state.load(&self.account).unwrap() else {
            panic!("no state")
        };
        saved
    }

    fn stashes(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.account.account_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|file| {
                file.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".unclaimed-")
            })
            .collect()
    }
}

fn record(access: &str, refresh: &str, expires: SystemTime) -> Value {
    json!({
        "claudeAiOauth": {
            "accessToken":access, "refreshToken":refresh, "expiresAt":timestamp::unix_millis(expires),
            "subscriptionType":"max","scopes":["old"],
            "unknownOauth":{"counter":9007199254740993_u64},
        },
        "unknownOuter":{"items":[null, 4, "keep"]}
    })
}

#[test]
fn direct_and_native_share_quota_decisions_and_snapshots() {
    for native_payload in [
        fixtures::complete(15.0, 20.0),
        fixtures::complete(100.0, 20.0),
        fixtures::complete(15.0, 100.0),
        fixtures::rates(json!({
            "five_hour":{"utilization":0,"resets_at":null},
            "seven_day":{"utilization":20,"resets_at":fixtures::RESET},
            "seven_day_sonnet":{"utilization":"invalid","resets_at":fixtures::RESET}
        })),
    ] {
        let fixture = Fixture::new();
        let native_state = MemoryStateIo::default();
        let direct_state = MemoryStateIo::default();
        let http = Mock::new([reply(200, native_payload["rate_limits"].clone())], []);
        let direct = fixture.observe(&direct_state, &http, READ_ONLY, 0, false);
        let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
        let native = crate::probe_state::run(
            None,
            &native_state,
            &fixture.account,
            Some(ModelFamily::Opus),
            false,
            &Cancel::new(),
            || fixture.now,
            || Ok(native_payload),
        );
        assert_eq!(native.quota, direct.quota);
        assert_eq!(native.details.windows, direct.details.windows);
        assert_eq!(native.details.auth_status, direct.details.auth_status);
        let native = fixture.saved(&native_state).probe.unwrap();
        let direct = fixture.saved(&direct_state).probe.unwrap();
        for field in ["snapshot", "outcome", "allowance_models"] {
            assert_eq!(native[field], direct[field], "field {field}");
        }
    }
}

#[test]
fn incomplete_profile_and_expired_read_only_never_grant_allowance() {
    let fixture = Fixture::new();
    write(
        &fixture.account.native_dir.join(".config.json"),
        r#"{"oauthAccount":{"emailAddress":"work@example.test","organizationUuid":"wrong-org"}}"#,
        0o600,
    );
    let state = fixture.store.state_io();
    let http = Mock::new(
        [reply(
            200,
            fixtures::complete(10.0, 20.0)["rate_limits"].clone(),
        )],
        [],
    );
    let unknown = fixture.observe(&state, &http, READ_ONLY, 0, true);
    assert!(!unknown.quota.known && !unknown.quota.subscription && !unknown.quota.eligible);
    // A foreign organisation is unconfirmed, not "no subscription".
    assert_ne!(fixture.saved(&state).probe.unwrap()["outcome"], "usable");
    assert_eq!(
        fixture.saved(&state).extra["claude_direct"]["identity_unconfirmed"],
        true
    );
    assert_eq!(http.gets("/profile"), 1);

    fixture.credentials(ACCESS, REFRESH, 0);
    let unknown = fixture.observe(&state, &http, READ_ONLY, 11, true);
    assert!(!unknown.quota.subscription && !unknown.quota.eligible);
    assert_ne!(fixture.saved(&state).probe.unwrap()["outcome"], "usable");
    assert_eq!(http.gets("/usage"), 1);
    assert_eq!(http.posts(), 0);
}

#[test]
fn refresh_is_single_writer_and_keeps_unreturned_token_fields() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    let original = fixture.disk();
    let state = fixture.store.state_io();
    let http = Mock::new([], [issued(None)]);
    fixture.prepare(&state, &http).unwrap();
    fixture.prepare(&state, &http).unwrap();
    assert_eq!(http.posts(), 1);
    let record = fixture.disk();
    let oauth = &record["claudeAiOauth"];
    assert_eq!(oauth["accessToken"], NEXT_ACCESS);
    assert_eq!(oauth["refreshToken"], REFRESH);
    assert_eq!(oauth["scopes"], json!(["user:profile", "user:inference"]));
    assert_eq!(
        oauth["unknownOauth"],
        original["claudeAiOauth"]["unknownOauth"]
    );
    assert_eq!(record["unknownOuter"], original["unknownOuter"]);
    let backup = fixture.account.native_dir.join(".credentials.json.prev");
    assert_eq!(
        fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(backup).unwrap()).unwrap(),
        original
    );
    assert_eq!(fixture.saved(&state).auth.unwrap().pending_refresh_fp, None);
}

#[test]
fn usage_401_adopts_other_writer_under_native_locks() {
    let fixture = Fixture::new();
    let native_lock = locks::oauth_lock(&fixture.account.native_dir);
    fs::create_dir(&native_lock).unwrap();
    let state = fixture.store.state_io();
    let (wake, ready) = std::sync::mpsc::channel();
    let http = Mock {
        on_get: Some(Box::new(move |bearer| {
            if bearer == ACCESS {
                wake.send(()).unwrap();
            }
        })),
        ..Mock::new(
            [
                reply(401, json!({})),
                reply(200, fixtures::complete(15.0, 20.0)["rate_limits"].clone()),
            ],
            [],
        )
    };
    thread::scope(|scope| {
        let fixture_ref = &fixture;
        scope.spawn(move || {
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            fixture_ref.credentials(NEXT_ACCESS, NEXT_REFRESH, 3600);
            fs::remove_dir(native_lock).unwrap();
        });
        let result = fixture.observe(&state, &http, ENABLED, 0, true);
        assert!(result.quota.eligible, "{result:?}");
    });
    assert_eq!(http.posts(), 0);
    assert_eq!(http.gets("/usage"), 2);
    assert_eq!(fixture.saved(&state).auth.unwrap().status, AuthStatus::Ok);
}

#[test]
fn lost_post_stops_refresh_and_later_usage_allows_explicit_only() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let http = Mock::new(
        [
            reply(401, json!({})),
            reply(200, fixtures::complete(10.0, 20.0)["rate_limits"].clone()),
        ],
        [Err(HttpError::LostAfterSend)],
    );
    let lost = fixture.observe(&state, &http, ENABLED, 0, true);
    assert_eq!(lost.details.auth_status, Some(AuthStatus::FateUnknown));
    assert_eq!(lost.quota.probe_failure, Some(ProbeFailureKind::Auth));
    assert!(!can_launch_explicit(&lost.quota));
    let before = fixture.saved(&state).auth.unwrap();
    assert_eq!(before.credential_fp, before.pending_refresh_fp);
    fixture.recover(&state);
    let proven = fixture.observe(&state, &http, ENABLED, 15, true);
    assert_eq!(proven.details.auth_status, Some(AuthStatus::FateUnknown));
    assert!(!proven.quota.eligible);
    assert!(can_launch_explicit(&proven.quota));
    assert_eq!(
        fixture.saved(&state).auth.unwrap().pending_refresh_fp,
        before.pending_refresh_fp
    );
    assert_eq!(http.posts(), 1);

    let phase1 = crate::probe_state::run(
        Some(&fixture.store),
        &state,
        &fixture.account,
        Some(ModelFamily::Opus),
        true,
        &Cancel::new(),
        || fixture.now + Duration::from_secs(16),
        || panic!("native refresh guard"),
    );
    assert_eq!(phase1.details.auth_status, proven.details.auth_status);
    assert!(can_launch_explicit(&phase1.quota));
    assert_no_secret(&format!("{lost:?} {proven:?} {phase1:?}"));
    assert_no_secret(
        &fs::read_to_string(fixture.account.account_dir.join("state-v2.json")).unwrap(),
    );
}

fn assert_no_secret(output: &str) {
    for secret in [ACCESS, REFRESH, NEXT_ACCESS, NEXT_REFRESH] {
        assert!(!output.contains(secret), "a token was exposed");
    }
}

#[test]
fn restart_unclaimed_pending_generation_becomes_fate_unknown_or_clears_on_relogin() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 60);
    let state = fixture.store.state_io();
    // A real POST with a lost reply writes FateUnknown. Put back the pending
    // reservation to simulate a process ending before it could record the fate.
    let http = Mock::new([], [Err(HttpError::LostAfterSend)]);
    fixture.prepare(&state, &http).unwrap_err();
    let mut pending = fixture.saved(&state);
    pending.auth.as_mut().unwrap().status = AuthStatus::Ok;
    state.store(&fixture.account, &pending).unwrap();
    fixture.recover(&state);
    assert_eq!(
        fixture.saved(&state).auth.unwrap().status,
        AuthStatus::FateUnknown
    );
    fixture.credentials(NEXT_ACCESS, NEXT_REFRESH, 3600);
    fixture.recover(&state);
    let auth = fixture.saved(&state).auth.unwrap();
    assert_eq!(auth.status, AuthStatus::Ok);
    assert!(auth.pending_refresh_fp.is_none());
}

struct FailPending(MemoryStateIo);

impl StateIo for FailPending {
    fn load(&self, account: &Account) -> Result<Loaded, StateError> {
        self.0.load(account)
    }

    fn store(&self, account: &Account, file: &StateV2) -> Result<(), StateError> {
        if file
            .auth
            .as_ref()
            .is_some_and(|auth| auth.pending_refresh_fp.is_some())
        {
            return Err(io::Error::other("fixture storage failure").into());
        }
        self.0.store(account, file)
    }

    fn remove(&self, account: &Account) -> Result<(), StateError> {
        self.0.remove(account)
    }
}

#[test]
fn failed_pending_write_prevents_post_and_leaves_no_spent_guard() {
    let fixture = Fixture::new();
    let state = FailPending(MemoryStateIo::default());
    let http = Mock::new([reply(401, json!({ "error": ACCESS }))], []);
    let result = fixture.observe(&state, &http, ENABLED, 0, true);
    assert_eq!(http.posts(), 0);
    assert_eq!(result.details.auth_status, Some(AuthStatus::AuthExpired));
    assert_eq!(fixture.saved(&state).auth.unwrap().pending_refresh_fp, None);
    assert_no_secret(&format!("{result:?} {:?}", fixture.saved(&state)));
}

#[test]
fn cas_stash_adoption_keeps_current_siblings_and_retires_other_generations() {
    for different_refresh in [false, true] {
        let fixture = Fixture::new();
        fixture.credentials(ACCESS, REFRESH, 120);
        let state = fixture.store.state_io();
        let credential_path = fixture.path();
        let mut edited = fixture.disk();
        edited["unknownOuter"] = json!({"added":"while-refreshing"});
        edited["claudeAiOauth"]["unknownOauth"] = json!({"sibling":true});
        if different_refresh {
            edited["claudeAiOauth"]["refreshToken"] = json!(NEXT_REFRESH);
        }
        let http = Mock {
            on_post: Some(Box::new(move || {
                write(&credential_path, edited.to_string(), 0o600)
            })),
            ..Mock::new([], [issued(Some(NEXT_REFRESH))])
        };
        fixture.prepare(&state, &http).unwrap_err();
        let stashes = fixture.stashes();
        assert_eq!(stashes.len(), 1);
        assert_eq!(
            fs::metadata(&stashes[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let stash: Value = serde_json::from_slice(&fs::read(&stashes[0]).unwrap()).unwrap();
        assert_eq!(stash.as_object().unwrap().len(), 4);
        assert_eq!(stash["account"], "work");
        assert_eq!(stash["oauth_fields"]["accessToken"], NEXT_ACCESS);
        assert!(stash["oauth_fields"].get("unknownOauth").is_none());
        assert!(!stash.to_string().contains(REFRESH));
        assert_eq!(fixture.disk()["claudeAiOauth"]["accessToken"], ACCESS);

        let previous_backup = record("never-replay", REFRESH, fixture.now);
        write(
            &fixture.account.native_dir.join(".credentials.json.prev"),
            previous_backup.to_string(),
            0o600,
        );
        fixture.recover(&state);
        assert!(fixture.stashes().is_empty());
        let disk = fixture.disk();
        assert_eq!(disk["unknownOuter"], json!({"added":"while-refreshing"}));
        assert_eq!(
            disk["claudeAiOauth"]["unknownOauth"],
            json!({"sibling":true})
        );
        assert_eq!(
            disk["claudeAiOauth"]["accessToken"],
            if different_refresh {
                ACCESS
            } else {
                NEXT_ACCESS
            }
        );
        assert_eq!(disk["claudeAiOauth"]["refreshToken"], NEXT_REFRESH);
        assert!(
            fixture
                .saved(&state)
                .auth
                .unwrap()
                .pending_refresh_fp
                .is_none()
        );
    }
}

#[test]
fn unavailable_primary_and_stash_set_fate_unknown() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    for path in [
        fixture.account.native_dir.join(".credentials.json.prev"),
        fixture.account.account_dir.join(".codator-unclaimed.tmp"),
    ] {
        fs::create_dir(path).unwrap();
    }
    let state = fixture.store.state_io();
    let http = Mock::new([], [issued(Some(NEXT_REFRESH))]);
    assert_no_secret(&fixture.prepare(&state, &http).unwrap_err());
    assert_eq!(
        fixture.saved(&state).auth.unwrap().status,
        AuthStatus::FateUnknown
    );
    assert_eq!(fixture.disk()["claudeAiOauth"]["refreshToken"], REFRESH);
    assert_eq!(http.posts(), 1);
    fixture.prepare(&state, &http).unwrap();
    assert_eq!(http.posts(), 1);
}

#[test]
fn only_top_level_invalid_grant_strikes_and_relogin_clears_it() {
    for (response, struck) in [
        (reply(400, json!({"error":"invalid_grant"})), true),
        (
            reply(
                400,
                json!({"error":{"type":"invalid_grant"},"value":ACCESS}),
            ),
            false,
        ),
        (reply(400, json!({"error":"invalid_client"})), false),
        (reply(403, json!({"error":"invalid_grant"})), false),
        (reply(429, json!({"error":"invalid_grant"})), false),
        (reply(503, json!({"error":"invalid_grant"})), false),
        (Err(HttpError::Timeout), false),
        (Err(HttpError::Cancelled), false),
        (Err(HttpError::BeforeSend), false),
    ] {
        let fixture = Fixture::new();
        let state = fixture.store.state_io();
        let http = Mock::new(
            [
                reply(401, json!({})),
                reply(200, fixtures::complete(15.0, 20.0)["rate_limits"].clone()),
            ],
            [response],
        );
        let observed = fixture.observe(&state, &http, ENABLED, 0, true);
        let auth = fixture.saved(&state).auth.unwrap();
        assert_eq!(auth.struck_fp.is_some(), struck);
        assert!(auth.credential_fp.is_some());
        assert!(auth.pending_refresh_fp.is_none());
        assert_eq!(
            observed.details.auth_status,
            Some(if struck {
                AuthStatus::AuthDead
            } else {
                AuthStatus::AuthExpired
            })
        );
        assert_no_secret(&format!("{observed:?} {auth:?}"));
        let status_json = json!({
            "auth_status": observed.details.auth_status.map(AuthStatus::as_str),
            "reason": observed.quota.reason,
            "windows": observed.details.windows,
        });
        assert_no_secret(&status_json.to_string());

        if struck {
            let refused = fixture.observe(&state, &http, ENABLED, 15, true);
            assert_eq!(refused.details.auth_status, Some(AuthStatus::AuthDead));
            assert_eq!(http.gets("/usage"), 1);
            fixture.credentials(NEXT_ACCESS, NEXT_REFRESH, 3600);
            let usable = fixture.observe(&state, &http, ENABLED, 16, false);
            assert!(usable.quota.eligible, "{usable:?}");
            assert_eq!(fixture.saved(&state).auth.unwrap().struck_fp, None);
        }
    }
}

#[test]
fn usage_403_is_auth_expired_and_does_not_refresh() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let http = Mock::new([reply(403, json!({ "message": REFRESH }))], []);
    let observed = fixture.observe(&state, &http, ENABLED, 0, true);
    assert_eq!(observed.details.auth_status, Some(AuthStatus::AuthExpired));
    assert!(!can_launch_explicit(&observed.quota));
    let auth = fixture.saved(&state).auth.unwrap();
    assert!(auth.struck_fp.is_none() && auth.pending_refresh_fp.is_none());
    assert_eq!(http.posts(), 0);
    assert_no_secret(&format!("{observed:?}"));
}

#[test]
fn retry_after_is_final_and_floor_and_fence_bind_force() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let limited = Ok(HttpResponse {
        status: 429,
        retry_after: Some("0".into()),
        body: vec![],
    });
    let payload = fixtures::complete(20.0, 30.0)["rate_limits"].clone();
    let http = Mock::new(
        [limited, reply(200, payload.clone()), reply(200, payload)],
        [],
    );
    let first = fixture.observe(&state, &http, READ_ONLY, 0, true);
    assert_eq!(first.quota.probe_failure, Some(ProbeFailureKind::RateLimit));
    let retry = first.details.next_probe_at.unwrap();
    assert!(retry >= fixture.now + Duration::from_secs(300));
    assert!(retry < fixture.now + Duration::from_secs(301));
    fixture.observe(&state, &http, READ_ONLY, 299, true);
    assert_eq!(http.gets("/usage"), 1);
    let ok = fixture.observe(&state, &http, READ_ONLY, 301, true);
    assert!(ok.quota.eligible);
    assert_eq!(
        ok.details.next_probe_at,
        Some(fixture.now + Duration::from_secs(661))
    );
    fixture.observe(&state, &http, READ_ONLY, 660, true);
    assert_eq!(http.gets("/usage"), 2);
    fixture.observe(&state, &http, READ_ONLY, 661, true);
    assert_eq!(http.gets("/usage"), 3);

    for (header, delta) in [
        (None, 900),
        (Some("0"), 300),
        (Some("42"), 942),
        (Some("31536001"), 900),
        (Some("-1"), 900),
        (Some("Sat, 12 Sep 2026 11:00:00 GMT"), 900),
        (Some("Sat, 12 Sep 2026 12:01:00 GMT"), 960),
    ] {
        assert_eq!(
            rate_limit(header, fixture.now).retry_at,
            Some(fixture.now + Duration::from_secs(delta))
        );
    }
}

#[test]
fn rolling_budget_includes_profile_and_restarts_keep_it() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 7200);
    let state = fixture.store.state_io();
    let http = Mock::new(
        (0..30).map(|_| reply(200, fixtures::complete(10.0, 20.0)["rate_limits"].clone())),
        [],
    );
    fixture.observe(&state, &http, READ_ONLY, 0, true);
    fixture.observe(&state, &http, READ_ONLY, 9, true);
    assert_eq!(http.gets("/usage"), 1);
    for attempt in 1..29 {
        fixture.observe(
            &fixture.store.state_io(),
            &http,
            READ_ONLY,
            attempt * 11,
            true,
        );
    }
    let mut after_login = fixture.saved(&state);
    after_login.probe = None;
    state.store(&fixture.account, &after_login).unwrap();
    fixture.observe(&fixture.store.state_io(), &http, READ_ONLY, 3599, true);
    assert_eq!(http.gets("/usage") + http.gets("/profile"), 30);
    fixture.observe(&fixture.store.state_io(), &http, READ_ONLY, 3601, true);
    assert_eq!(http.gets("/usage"), 30);
    assert_eq!(http.gets("/profile"), 1);
}

#[test]
fn config_lock_is_released_before_profile_request() {
    let fixture = Fixture::new();
    let path = fixture.account.native_dir.join(".config.json.lock");
    let http = Mock {
        on_get: Some(Box::new(move |_| assert!(!path.exists()))),
        ..Mock::new(
            [reply(
                200,
                fixtures::complete(5.0, 0.0)["rate_limits"].clone(),
            )],
            [],
        )
    };
    assert!(
        fixture
            .observe(&fixture.store.state_io(), &http, READ_ONLY, 0, false)
            .quota
            .eligible
    );
    assert_eq!(http.gets("/profile"), 1);
}

#[test]
fn same_uid_live_config_owner_suppresses_prelaunch_rotation() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 90);
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .env_clear()
        .env("CLAUDE_CONFIG_DIR", &fixture.account.native_dir)
        .spawn()
        .unwrap();
    let http = Mock::default();
    let result = fixture.prepare(&fixture.store.state_io(), &http);
    child.kill().unwrap();
    child.wait().unwrap();
    result.unwrap();
    assert_eq!(http.posts(), 0);
}

// live_owner reads /proc, so only Linux can show a live owner.
#[cfg(target_os = "linux")]
#[test]
fn read_only_native_probe_runs_beside_a_live_config_owner() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 0);
    let program = fixture._root.path().join("claude-fixture");
    let payload = fixtures::complete(20.0, 25.0);
    executable(
        &program,
        &format!(
            r#"#!/bin/sh
set -eu
printf 'spawn\n' >> spawned
IFS= read -r line
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"init-1"}}}}'
IFS= read -r line
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"usage-1","response":{payload}}}}}'
"#
        ),
    );
    // A leftover helper that inherited the profile's CLAUDE_CONFIG_DIR (COD-9).
    let mut holder = Command::new("/bin/sleep")
        .arg("30")
        .env_clear()
        .env("CLAUDE_CONFIG_DIR", &fixture.account.native_dir)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !super::refresh::live_owner(&fixture.account.native_dir) {
        assert!(
            Instant::now() < deadline,
            "the holder never became a live owner"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let state = fixture.store.state_io();
    let http = Mock::default();
    let outcome = observe_native(&fixture, &state, &http, READ_ONLY, &program, 0);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(outcome.quota.eligible, "{outcome:?}");
    assert!(fixture.account.native_dir.join("spawned").exists());
    assert_eq!(http.posts(), 0);
}

/// Verifies the account, then observes again two hours later with the credentials `edit`
/// left on disk and no native `claude`.
fn expired_reason(edit: impl FnOnce(&Fixture)) -> (String, Option<String>, bool) {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let http = Mock::new(
        [reply(
            200,
            fixtures::complete(10.0, 20.0)["rate_limits"].clone(),
        )],
        [],
    );
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 0, false)
            .quota
            .eligible
    );
    edit(&fixture);
    let outcome = fixture.observe(&state, &http, READ_ONLY, 7200, false);
    assert_eq!(http.posts(), 0);
    let explicit = can_launch_explicit(&outcome.quota);
    (outcome.quota.reason, outcome.details.unavailable, explicit)
}

fn set_oauth(fixture: &Fixture, field: &str, value: Value) {
    let mut disk = fixture.disk();
    disk["claudeAiOauth"][field] = value;
    write(&fixture.path(), disk.to_string(), 0o600);
}

#[test]
fn expired_access_wording_follows_the_stored_sign_in() {
    const RENEWS: &str = "Claude sign-in is valid; the access token renews at the next launch or status check; usage check skipped: native claude was not found";
    let in_a_day = timestamp::unix_millis(fixtures::now() + Duration::from_secs(86_400));
    let before_the_check = timestamp::unix_millis(fixtures::now() + Duration::from_secs(3_600));
    for (label, edit, expected) in [
        (
            "refresh token, no recorded expiry",
            Box::new(|_: &Fixture| {}) as Box<dyn FnOnce(&Fixture)>,
            RENEWS.to_owned(),
        ),
        (
            "refresh token valid for a day",
            Box::new(move |fixture: &Fixture| {
                set_oauth(fixture, "refreshTokenExpiresAt", json!(in_a_day));
            }),
            RENEWS.to_owned(),
        ),
        (
            "refresh token expired",
            Box::new(move |fixture: &Fixture| {
                set_oauth(fixture, "refreshTokenExpiresAt", json!(before_the_check));
            }),
            "Claude sign-in expired; sign in again: codator login claude work".to_owned(),
        ),
        (
            "refresh token missing",
            Box::new(|fixture: &Fixture| set_oauth(fixture, "refreshToken", Value::Null)),
            "Claude sign-in expired; sign in again: codator login claude work".to_owned(),
        ),
        (
            "no credentials",
            Box::new(|fixture: &Fixture| fs::remove_file(fixture.path()).unwrap()),
            "Claude is not signed in on this account".to_owned(),
        ),
    ] {
        let (reason, unavailable, explicit) = expired_reason(edit);
        assert_eq!(reason, expected, "{label}");
        assert_eq!(unavailable.as_deref(), Some(expected.as_str()), "{label}");
        // Selection is unchanged: an unverified account is not launched.
        assert!(!explicit, "{label}");
    }
}

#[test]
fn expired_access_inside_the_probe_fence_has_no_cause() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 30);
    let state = fixture.store.state_io();
    let http = Mock::new(
        [reply(
            200,
            fixtures::complete(10.0, 20.0)["rate_limits"].clone(),
        )],
        [],
    );
    fixture.observe(&state, &http, READ_ONLY, 0, false);
    let outcome = fixture.observe(&state, &http, READ_ONLY, 60, false);
    assert_eq!(http.gets("/usage"), 1);
    assert_eq!(
        outcome.quota.reason,
        "Claude sign-in is valid; the access token renews at the next launch or status check"
    );
}

#[test]
fn fallback_filters_caller_env_and_grants_grace_only_for_a_fresh_lock() {
    for fresh in [true, false] {
        let fixture = Fixture::new();
        let program = fixture._root.path().join("claude-fixture");
        let body = fixtures::complete(20.0, 25.0);
        let lock = if fresh {
            "/bin/mkdir .oauth_refresh.lock"
        } else {
            ":"
        };
        let unlock = if fresh {
            "/bin/rmdir .oauth_refresh.lock"
        } else {
            ":"
        };
        executable(
            &program,
            &format!(
                r#"#!/bin/sh
set -eu
[ "$USER" = fixture-user ] && [ -z "${{ANTHROPIC_API_KEY-}}" ] && [ "$PWD" = "$CLAUDE_CONFIG_DIR" ]
IFS= read -r line
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"init-1"}}}}'
IFS= read -r line
{lock}
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"usage-1","response":{body}}}}}'
/bin/sleep 1
printf finished > refresh-finished
{unlock}
/bin/sleep 30
"#
            ),
        );
        let state = fixture.store.state_io();
        let http = Mock::new([Err(HttpError::BeforeSend)], []);
        let results = {
            let _guard = wait_for_account_lock(&fixture.store, &fixture.account);
            observe_with_native(
                &fixture.store,
                &state,
                &fixture.account,
                Some(ModelFamily::Opus),
                true,
                &ENABLED,
                &http,
                &fixture.endpoints,
                fixture.now,
                &Cancel::new(),
                Some(&program),
                &[
                    ("USER".into(), "fixture-user".into()),
                    ("ANTHROPIC_API_KEY".into(), "fixture-injected".into()),
                ],
            )
        };
        assert!(results.quota.eligible, "{results:?}");
        assert_eq!(
            fixture.account.native_dir.join("refresh-finished").exists(),
            fresh
        );
    }
}

#[test]
fn spent_guard_blocks_native_fallback_in_both_policies() {
    for policy in [ENABLED, READ_ONLY] {
        let fixture = Fixture::new();
        let program = fixture._root.path().join("claude-fixture");
        executable(&program, "#!/bin/sh\nprintf 'started' > spawned\n");
        let state = fixture.store.state_io();
        let http = Mock::new([reply(401, json!({}))], [Err(HttpError::LostAfterSend)]);
        fixture.observe(&state, &http, ENABLED, 0, true);
        fixture.credentials(ACCESS, REFRESH, 0);
        let _guard = wait_for_account_lock(&fixture.store, &fixture.account);
        let http = Mock::default();
        observe_with_native(
            &fixture.store,
            &state,
            &fixture.account,
            None,
            true,
            &policy,
            &http,
            &fixture.endpoints,
            fixture.now + Duration::from_secs(11),
            &Cancel::new(),
            Some(Path::new(&program)),
            &[],
        );
        assert!(!fixture.account.native_dir.join("spawned").exists());
    }
}

#[test]
fn refreshed_usage_keeps_auth_denial_on_partial_data_until_complete() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let partial = json!({
        "five_hour":{"utilization":10,"resets_at":fixtures::RESET},
        "seven_day":{"utilization":20,"resets_at":fixtures::RESET},
        "seven_day_sonnet":{"utilization":25,"resets_at":fixtures::RESET}
    });
    let complete = fixtures::complete(20.0, 25.0)["rate_limits"].clone();
    let http = Mock::new(
        [
            reply(401, json!({})),
            reply(200, partial),
            reply(200, complete),
        ],
        [issued(Some(NEXT_REFRESH))],
    );
    let first = fixture.observe(&state, &http, ENABLED, 0, true);
    assert_eq!(first.details.auth_status, Some(AuthStatus::AuthExpired));
    assert!(!can_launch_explicit(&first.quota));
    let cached = fixture.observe(&state, &http, ENABLED, 5, true);
    assert_eq!(cached.details.auth_status, Some(AuthStatus::Ok));
    assert!(!can_launch_explicit(&cached.quota));
    assert_eq!(fixture.saved(&state).probe.unwrap()["outcome"], "reserved");
    assert_eq!(http.gets("/usage"), 2);
    let completed = fixture.observe(&state, &http, ENABLED, 11, false);
    assert_eq!(completed.details.auth_status, Some(AuthStatus::Ok));
    assert!(completed.quota.eligible);
    assert_eq!(http.posts(), 1);
}

#[test]
fn proactive_429_throttles_forced_usage_and_respects_the_final_deadline() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 600);
    let state = fixture.store.state_io();
    let http = Mock::new(
        [reply(
            200,
            fixtures::complete(20.0, 25.0)["rate_limits"].clone(),
        )],
        [Ok(HttpResponse {
            status: 429,
            retry_after: Some("0".into()),
            body: vec![],
        })],
    );
    fixture.prepare(&state, &http).unwrap_err();
    fixture.prepare(&state, &http).unwrap();
    let waiting = fixture.observe(&state, &http, ENABLED, 299, true);
    assert!(waiting.details.next_probe_at.unwrap() >= fixture.now + Duration::from_secs(300));
    assert_eq!(http.gets("/usage"), 0);
    let completed = fixture.observe(&state, &http, ENABLED, 301, true);
    assert!(completed.quota.eligible);
    assert_eq!(http.gets("/usage"), 1);
    assert_eq!(http.posts(), 1);
}

#[test]
fn prepare_refuses_new_or_changed_guard_and_skips_an_existing_guard() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    let state = fixture.store.state_io();
    let http = Mock::new([], [Err(HttpError::LostAfterSend)]);
    let error = fixture.prepare(&state, &http).unwrap_err();
    assert_eq!(error, "Claude refresh has no confirmed successor");
    fixture.prepare(&state, &http).unwrap();

    let mut pending = fixture.saved(&state);
    pending.auth.as_mut().unwrap().status = AuthStatus::Ok;
    state.store(&fixture.account, &pending).unwrap();
    let error = fixture.prepare(&state, &http).unwrap_err();
    assert_eq!(error, "Claude refresh has no confirmed successor");
    assert_eq!(
        fixture.saved(&state).auth.unwrap().status,
        AuthStatus::FateUnknown
    );
    fixture.prepare(&state, &http).unwrap();
    assert_eq!(http.posts(), 1);
}

fn usable_usage() -> Reply {
    reply(200, fixtures::complete(20.0, 25.0)["rate_limits"].clone())
}

#[test]
fn expired_access_refreshes_before_one_usage_get_without_falling_back() {
    for missing_expiry in [false, true] {
        let fixture = Fixture::new();
        fixture.credentials(ACCESS, REFRESH, 0);
        if missing_expiry {
            let mut record = fixture.disk();
            record["claudeAiOauth"]
                .as_object_mut()
                .unwrap()
                .remove("expiresAt");
            write(&fixture.path(), record.to_string(), 0o600);
        }
        let http = Mock {
            on_get: Some(Box::new(|bearer| assert_eq!(bearer, NEXT_ACCESS))),
            ..Mock::new([usable_usage()], [issued(Some(NEXT_REFRESH))])
        };
        let state = fixture.store.state_io();
        let observed = fixture.observe(&state, &http, ENABLED, 0, false);
        assert!(observed.quota.eligible, "{observed:?}");
        assert_eq!(http.posts(), 1);
        assert_eq!(http.gets("/usage"), 1);
    }
}

#[test]
fn fresh_native_refresh_lock_defers_expired_access_without_posting() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 60);
    let state = fixture.store.state_io();
    let http = Mock::new([usable_usage()], []);
    assert!(
        fixture
            .observe(&state, &http, ENABLED, 0, false)
            .quota
            .eligible
    );
    let before = fixture.saved(&state).probe.unwrap()["snapshot"].clone();
    let native_lock = locks::oauth_lock(&fixture.account.native_dir);
    fs::create_dir(&native_lock).unwrap();
    let result = fixture.observe(&state, &http, ENABLED, 61, false);
    assert!(!result.quota.known && !result.quota.eligible);
    assert_eq!(fixture.saved(&state).probe.unwrap()["snapshot"], before);
    assert_eq!(http.posts(), 0);
    assert_eq!(http.gets("/usage"), 1);
}

#[test]
fn native_owned_client_does_not_spend_its_refresh_token() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    let mut record = fixture.disk();
    record["claudeAiOauth"]["clientId"] = json!("different-fixture-client");
    write(&fixture.path(), record.to_string(), 0o600);
    let state = fixture.store.state_io();
    let http = Mock::default();
    fixture.prepare(&state, &http).unwrap();
    assert_eq!(state.load(&fixture.account).unwrap(), Loaded::Missing);
    assert_eq!(http.posts(), 0);
}

#[test]
fn warm_launch_uses_live_expiry_after_coordinator_or_native_rotation() {
    for native_rotation in [false, true] {
        let fixture = Fixture::new();
        fixture.credentials(ACCESS, REFRESH, 120);
        let state = fixture.store.state_io();
        let http = Mock::new(
            [usable_usage()],
            if native_rotation {
                vec![]
            } else {
                vec![issued(Some(NEXT_REFRESH))]
            },
        );
        assert!(
            fixture
                .observe(&state, &http, READ_ONLY, 0, false)
                .quota
                .eligible
        );
        if native_rotation {
            fixture.credentials(NEXT_ACCESS, NEXT_REFRESH, 3600);
        } else {
            fixture.prepare(&state, &http).unwrap();
            let expiry = fixture.saved(&state).extra["claude_direct"]["access_until"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(timestamp::parse(&expiry).unwrap() > fixture.now + Duration::from_secs(120));
        }
        let phase1 = crate::probe_state::run(
            Some(&fixture.store),
            &state,
            &fixture.account,
            Some(ModelFamily::Opus),
            false,
            &Cancel::new(),
            || fixture.now + Duration::from_secs(122),
            || panic!("fresh cached snapshot should avoid the native probe"),
        );
        assert!(phase1.quota.eligible);
        let cached = fixture.observe(&state, &http, READ_ONLY, 121, false);
        assert!(cached.quota.eligible, "{cached:?}");
        assert_eq!(http.gets("/usage"), 1);
    }
}

#[test]
fn locally_expired_access_bypasses_the_success_cooldown() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    let state = fixture.store.state_io();
    let http = Mock::new(
        [usable_usage(), usable_usage()],
        [issued(Some(NEXT_REFRESH))],
    );
    assert!(
        fixture
            .observe(&state, &http, ENABLED, 0, false)
            .quota
            .eligible
    );
    let after_expiry = fixture.observe(&state, &http, ENABLED, 121, false);
    assert!(after_expiry.quota.eligible, "{after_expiry:?}");
    assert_eq!(http.posts(), 1);
}

#[test]
fn profile_confirmation_reused_then_expired_or_invalidated() {
    for change in ["timeout", "refresh token", "plan"] {
        let fixture = Fixture::new();
        fixture.credentials(ACCESS, REFRESH, 172_800);
        let state = fixture.store.state_io();
        let http = Mock {
            profiles: Mutex::new(VecDeque::from([
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: PROFILE.as_bytes().to_vec(),
                }),
                reply(503, json!({})),
            ])),
            ..Mock::new(
                [
                    usable_usage(),
                    usable_usage(),
                    usable_usage(),
                    Err(HttpError::BeforeSend),
                ],
                [],
            )
        };
        assert!(
            fixture
                .observe(&state, &http, READ_ONLY, 0, false)
                .quota
                .eligible
        );
        assert!(
            fixture
                .observe(&state, &http, READ_ONLY, 11, true)
                .quota
                .eligible
        );
        assert_eq!(http.gets("/profile"), 1);
        let old = fixture.saved(&state).probe.unwrap();
        let when = match change {
            "timeout" => 86_401,
            "refresh token" => {
                fixture.credentials(NEXT_ACCESS, NEXT_REFRESH, 172_800);
                22
            }
            _ => {
                let mut disk = fixture.disk();
                disk["claudeAiOauth"]["subscriptionType"] = json!("pro");
                write(&fixture.path(), disk.to_string(), 0o600);
                22
            }
        };
        let result = fixture.observe(&state, &http, READ_ONLY, when, true);
        assert!(
            !result.quota.known && !result.quota.subscription && !result.quota.eligible,
            "{result:?}"
        );
        assert_eq!(fixture.saved(&state).probe.unwrap(), old);
        assert_eq!(http.gets("/profile"), 2);
        let cached = fixture.observe(&state, &http, READ_ONLY, when + 2, true);
        assert!(!cached.quota.known && !cached.quota.eligible);
        assert_eq!(http.gets("/profile"), 2);
        let transport = fixture.observe(&state, &http, READ_ONLY, when + 61, false);
        assert!(!transport.quota.subscription && !can_launch_explicit(&transport.quota));
        assert_eq!(
            transport.quota.probe_failure,
            Some(ProbeFailureKind::Transport)
        );
    }
}

#[test]
fn budget_blocked_profile_preserves_the_previous_snapshot() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let http = Mock::new([usable_usage(), usable_usage()], []);
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 0, false)
            .quota
            .eligible
    );
    let mut before = fixture.saved(&state);
    let requests = vec![timestamp::format(fixture.now); 29];
    before.extra.get_mut("claude_direct").unwrap()["requests"] = json!(requests);
    state.store(&fixture.account, &before).unwrap();

    fixture.credentials(NEXT_ACCESS, NEXT_REFRESH, 3600);
    let result = fixture.observe(&state, &http, READ_ONLY, 11, true);
    assert!(!result.quota.known && !result.quota.eligible);
    assert_eq!(fixture.saved(&state).probe, before.probe);
    assert_eq!(http.gets("/usage"), 2);
    assert_eq!(http.gets("/profile"), 1);
    assert_eq!(
        result.details.next_probe_at,
        Some(fixture.now + Duration::from_secs(3600))
    );
}

#[test]
fn partial_http_success_sets_the_post_429_floor() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let partial = json!({
        "five_hour":{"utilization":10,"resets_at":fixtures::RESET},
        "seven_day":{"utilization":20,"resets_at":fixtures::RESET},
    });
    let http = Mock::new(
        [
            Ok(HttpResponse {
                status: 429,
                retry_after: Some("0".into()),
                body: vec![],
            }),
            reply(200, partial),
            usable_usage(),
        ],
        [],
    );
    fixture.observe(&state, &http, READ_ONLY, 0, true);
    let result = fixture.observe(&state, &http, READ_ONLY, 301, true);
    assert_eq!(fixture.saved(&state).probe.unwrap()["outcome"], "unknown");
    assert_eq!(
        result.details.next_probe_at,
        Some(fixture.now + Duration::from_secs(661))
    );
    fixture.observe(&state, &http, READ_ONLY, 600, true);
    assert_eq!(http.gets("/usage"), 2);
    fixture.observe(&state, &http, READ_ONLY, 661, true);
    assert_eq!(http.gets("/usage"), 3);
}

#[test]
fn refresh_waits_for_native_refresh_locks_and_holds_both_during_post() {
    for legacy in [false, true] {
        let fixture = Fixture::new();
        fixture.credentials(ACCESS, REFRESH, 120);
        let native = &fixture.account.native_dir;
        let outer = locks::oauth_lock(native);
        let inner = locks::legacy_refresh_lock(native).unwrap();
        let held = if legacy { &inner } else { &outer };
        fs::create_dir(held).unwrap();
        let owner = native.join(".oauth_refresh.lock.owner");
        if !legacy {
            write(
                &owner,
                json!({
                    "pid":std::process::id(), "procStart":"fixture", "pidSpace":"fixture",
                    "pidDomain":"fixture", "lockBirthtimeMs":1
                })
                .to_string(),
                0o600,
            );
        }
        let storage = native.join(".storage-write.lock");
        let probe_outer = outer.clone();
        let probe_inner = inner.clone();
        let http = Mock {
            on_post: Some(Box::new(move || {
                for lock in [&probe_outer, &probe_inner] {
                    assert_eq!(
                        fs::create_dir(lock).unwrap_err().kind(),
                        io::ErrorKind::AlreadyExists
                    );
                }
                assert!(!storage.exists());
            })),
            ..Mock::new([], [issued(Some(NEXT_REFRESH))])
        };
        let (ready, entered) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let runner = scope.spawn(|| {
                let state = fixture.store.state_io();
                let _guard = wait_for_account_lock(&fixture.store, &fixture.account);
                ready.send(()).unwrap();
                prepare_launch(
                    &fixture.store,
                    &state,
                    &fixture.account,
                    &ENABLED,
                    &http,
                    &fixture.endpoints,
                    fixture.now,
                    &Cancel::new(),
                )
            });
            entered.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(80));
            assert_eq!(http.posts(), 0);
            if !legacy {
                assert!(owner.exists());
                fs::remove_file(owner).unwrap();
            }
            fs::remove_dir(held).unwrap();
            runner.join().unwrap().unwrap();
        });
        assert_eq!(http.posts(), 1);
    }
}

#[test]
fn credential_install_waits_for_a_native_store_writer() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    let lock = fixture.account.native_dir.join(".storage-write.lock");
    fs::create_dir(&lock).unwrap();
    let (posted, receiver) = std::sync::mpsc::channel();
    let (done, completed) = std::sync::mpsc::channel();
    let http = Mock {
        on_post: Some(Box::new(move || posted.send(()).unwrap())),
        ..Mock::new([], [issued(Some(NEXT_REFRESH))])
    };
    thread::scope(|scope| {
        let fixture = &fixture;
        scope.spawn(move || {
            let result = fixture.prepare(&fixture.store.state_io(), &http);
            done.send(result).unwrap();
        });
        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = completed.recv_timeout(Duration::from_millis(100));
        let disk_before_release = fixture.disk();
        fs::remove_dir(&lock).unwrap();
        assert_eq!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        assert_eq!(disk_before_release["claudeAiOauth"]["accessToken"], ACCESS);
        completed
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(fixture.disk()["claudeAiOauth"]["accessToken"], NEXT_ACCESS);
    });
}

#[test]
fn compromised_refresh_keeps_the_pending_guard_and_does_not_strike() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 120);
    let lock = locks::oauth_lock(&fixture.account.native_dir);
    let http = Mock {
        on_post: Some(Box::new(move || {
            fs::remove_dir(&lock).unwrap();
            fs::create_dir(&lock).unwrap();
        })),
        ..Mock::new([], [reply(400, json!({"error":"invalid_grant"}))])
    };
    let state = fixture.store.state_io();
    fixture.prepare(&state, &http).unwrap_err();
    let auth = fixture.saved(&state).auth.unwrap();
    assert_eq!(auth.status, AuthStatus::FateUnknown);
    assert!(auth.pending_refresh_fp.is_some());
    assert!(auth.struck_fp.is_none());
    assert!(locks::oauth_lock(&fixture.account.native_dir).exists());
}

#[test]
fn budget_blocked_post_refresh_retry_keeps_snapshot_and_auth_denial() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let http = Mock::new(
        [usable_usage(), reply(401, json!({}))],
        [issued(Some(NEXT_REFRESH))],
    );
    assert!(
        fixture
            .observe(&state, &http, ENABLED, 0, false)
            .quota
            .eligible
    );
    let mut before = fixture.saved(&state);
    before.extra.get_mut("claude_direct").unwrap()["requests"] =
        json!(vec![timestamp::format(fixture.now); 29]);
    state.store(&fixture.account, &before).unwrap();

    let result = fixture.observe(&state, &http, ENABLED, 11, true);
    assert_eq!(result.details.auth_status, Some(AuthStatus::AuthExpired));
    assert!(!can_launch_explicit(&result.quota));
    let after = fixture.saved(&state).probe.unwrap();
    assert_eq!(after["snapshot"], before.probe.unwrap()["snapshot"]);
    assert_eq!(after["outcome"], "auth");
    assert_eq!(fixture.disk()["claudeAiOauth"]["accessToken"], NEXT_ACCESS);
    assert_eq!(http.gets("/usage"), 2);
    assert_eq!(http.posts(), 1);
}

fn observe_native(
    fixture: &Fixture,
    state: &dyn StateIo,
    http: &dyn Http,
    policy: Policy,
    program: &Path,
    after: u64,
) -> ProbeOutcome {
    let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
    observe_with_native(
        &fixture.store,
        state,
        &fixture.account,
        Some(ModelFamily::Opus),
        false,
        &policy,
        http,
        &fixture.endpoints,
        fixture.now + Duration::from_secs(after),
        &Cancel::new(),
        Some(program),
        &[],
    )
}

#[test]
fn expired_read_only_access_reuses_the_native_snapshot() {
    let fixture = Fixture::new();
    fixture.credentials(ACCESS, REFRESH, 0);
    let program = fixture._root.path().join("claude-fixture");
    let payload = fixtures::complete(20.0, 25.0);
    executable(
        &program,
        &format!(
            r#"#!/bin/sh
set -eu
printf 'spawn\n' >> spawned
IFS= read -r line
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"init-1"}}}}'
IFS= read -r line
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"usage-1","response":{payload}}}}}'
"#
        ),
    );
    let state = fixture.store.state_io();
    let http = Mock::default();
    let first = observe_native(&fixture, &state, &http, READ_ONLY, &program, 0);
    assert!(first.quota.eligible, "{first:?}");
    for after in [5, 15] {
        let cached = observe_native(&fixture, &state, &http, READ_ONLY, &program, after);
        assert!(cached.quota.eligible, "T+{after}s: {cached:?}");
        assert_eq!(cached.details.observed_at, first.details.observed_at);
    }
    assert_eq!(
        fs::read_to_string(fixture.account.native_dir.join("spawned")).unwrap(),
        "spawn\n"
    );
}

#[test]
fn expired_access_does_not_retry_a_stored_auth_denial() {
    for policy in [ENABLED, READ_ONLY] {
        for with_native in [false, true] {
            let fixture = Fixture::new();
            fixture.credentials(ACCESS, REFRESH, 2);
            let program = fixture._root.path().join("claude-fixture");
            executable(&program, "#!/bin/sh\nprintf 'started' > spawned\n");
            let state = fixture.store.state_io();
            let http = Mock::new([reply(403, json!({}))], [reply(503, json!({}))]);
            let initial = fixture.observe(&state, &http, policy, 0, false);
            assert_eq!(initial.details.auth_status, Some(AuthStatus::AuthExpired));
            let cached = if with_native {
                observe_native(&fixture, &state, &http, policy, &program, 61)
            } else {
                fixture.observe(&state, &http, policy, 61, false)
            };
            assert_eq!(http.posts(), 0, "{policy:?}, native={with_native}");
            assert!(!fixture.account.native_dir.join("spawned").exists());
            assert_eq!(http.gets("/usage"), 1);
            assert_eq!(cached.details.auth_status, Some(AuthStatus::AuthExpired));
            assert!(!can_launch_explicit(&cached.quota));
        }
    }
}

fn with_imported_claude(
    fixture: &Fixture,
    io: &dyn StateIo,
    observed: SystemTime,
    until: SystemTime,
    session_used: f64,
) {
    let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
    let mut state = match io.load(&fixture.account).unwrap() {
        Loaded::Valid(state) => state,
        Loaded::Missing => StateV2::new(Provider::Claude),
        Loaded::Invalid => panic!("invalid test state"),
    };
    state.extra.insert(
        "imported_snapshot".into(),
        json!({
            "row": {
                "provider": "claude",
                "identity": {"email": "work@example.test", "org_uuid": "org-1"},
                "observed_at": timestamp::format(observed),
                "resets_at": fixtures::RESET,
                "windows": [
                    {"kind": "session", "used_percent": session_used, "resets_at": fixtures::RESET},
                    {"kind": "weekly", "used_percent": 25.0, "resets_at": fixtures::RESET},
                    {"kind": "fable", "used_percent": 40.0, "resets_at": fixtures::RESET}
                ]
            },
            "fresh_until": timestamp::format(until)
        }),
    );
    io.store(&fixture.account, &state).unwrap();
}

#[test]
fn fresh_import_supplies_selectable_claude_quota_without_http_or_native() {
    let fixture = Fixture::new();
    let io = fixture.store.state_io();
    let mock = Mock::default();
    let observed = fixture.now - Duration::from_secs(1);
    let deadline = observed + Duration::from_secs(120);
    with_imported_claude(&fixture, &io, observed, deadline, 10.0);

    let marker = fixture.account.native_dir.join("native-invoked");
    let native = fixture.account.account_dir.join("claude-fixture");
    executable(
        &native,
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );
    let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
    for model in [ModelFamily::Opus, ModelFamily::Fable] {
        let outcome = observe_with_native(
            &fixture.store,
            &io,
            &fixture.account,
            Some(model),
            false,
            &READ_ONLY,
            &mock,
            &fixture.endpoints,
            fixture.now,
            &Cancel::new(),
            Some(&native),
            &[],
        );
        assert!(outcome.quota.subscription && outcome.quota.known && outcome.quota.eligible);
        assert!(can_launch_explicit(&outcome.quota));
        assert_eq!(outcome.details.observed_at, Some(observed));
        assert_eq!(outcome.details.next_probe_at, Some(deadline));
        let headroom = if model == ModelFamily::Fable {
            60.0
        } else {
            75.0
        };
        assert_eq!(outcome.quota.headroom, headroom);
    }
    assert!(mock.getters.lock().unwrap().is_empty());
    assert_eq!(mock.posts(), 0);
    assert!(!marker.exists());
    assert!(fixture.saved(&io).probe.is_none());
}

#[test]
fn expired_or_forced_claude_import_observes_directly() {
    for force in [false, true] {
        let fixture = Fixture::new();
        let io = fixture.store.state_io();
        let payload = fixtures::complete(55.0, 20.0);
        let mock = Mock::new([reply(200, payload["rate_limits"].clone())], []);
        let observed = fixture.now - Duration::from_secs(1);
        let until = if force {
            fixture.now + Duration::from_secs(90)
        } else {
            fixture.now
        };
        with_imported_claude(&fixture, &io, observed, until, 10.0);
        let outcome = fixture.observe(&io, &mock, READ_ONLY, 0, force);
        assert!(outcome.quota.eligible);
        assert_ne!(outcome.details.observed_at, Some(observed));
        assert_eq!(outcome.details.windows[1].used_percent, Some(55.0));
        assert_eq!(mock.gets("/usage"), 1);
    }
}

#[test]
fn claude_auth_denial_and_spent_guard_take_precedence_over_fresh_import() {
    for status in [AuthStatus::AuthExpired, AuthStatus::FateUnknown] {
        let fixture = Fixture::new();
        fixture.credentials(ACCESS, REFRESH, 0);
        let io = fixture.store.state_io();
        let mut state = StateV2::new(Provider::Claude);
        state.auth = Some(codator_core::state::AuthState {
            status,
            since: timestamp::format(fixture.now - Duration::from_secs(5)),
            credential_fp: None,
            struck_fp: None,
            pending_refresh_fp: None,
            extra: Default::default(),
        });
        {
            let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
            io.store(&fixture.account, &state).unwrap();
        }
        let observed = fixture.now - Duration::from_secs(1);
        with_imported_claude(
            &fixture,
            &io,
            observed,
            fixture.now + Duration::from_secs(60),
            10.0,
        );
        let mock = Mock::default();
        let outcome = fixture.observe(&io, &mock, READ_ONLY, 0, false);
        assert_eq!(outcome.details.auth_status, Some(status));
        assert!(!outcome.quota.eligible && !can_launch_explicit(&outcome.quota));
        assert_ne!(outcome.details.observed_at, Some(observed));
        assert_eq!(mock.gets("/usage"), 0);
    }
}

#[test]
fn newer_local_claude_observation_wins_over_fresh_import() {
    let fixture = Fixture::new();
    let io = fixture.store.state_io();
    let payload = fixtures::complete(65.0, 20.0);
    let mock = Mock::new([reply(200, payload["rate_limits"].clone())], []);
    let local = fixture.observe(&io, &mock, READ_ONLY, 0, false);
    let observed = fixture.now - Duration::from_secs(10);
    with_imported_claude(
        &fixture,
        &io,
        observed,
        fixture.now + Duration::from_secs(60),
        10.0,
    );
    let outcome = fixture.observe(&io, &mock, READ_ONLY, 1, false);
    assert_eq!(outcome.details.observed_at, local.details.observed_at);
    assert_eq!(outcome.details.windows, local.details.windows);
    assert_eq!(mock.gets("/usage"), 1);
}

#[test]
fn fresh_import_cannot_clear_claude_local_exhaustion_or_reservation() {
    let fixture = Fixture::new();
    let io = fixture.store.state_io();
    let payload = fixtures::complete(100.0, 20.0);
    let mock = Mock::new([reply(200, payload["rate_limits"].clone())], []);
    let local = fixture.observe(&io, &mock, READ_ONLY, 0, false);
    assert!(!local.quota.eligible && local.quota.known);
    let observed = fixture.now + Duration::from_secs(1);
    with_imported_claude(
        &fixture,
        &io,
        observed,
        observed + Duration::from_secs(120),
        10.0,
    );
    let outcome = fixture.observe(&io, &mock, READ_ONLY, 2, false);
    assert_eq!(outcome.details.observed_at, Some(observed));
    assert!(!outcome.quota.eligible && outcome.quota.known);
    assert!(!outcome.details.known_exhausted.is_empty());

    {
        let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
        let mut file = fixture.saved(&io);
        let reserved = ProbeState::reserved(fixture.now + Duration::from_secs(3));
        persist(&io, &fixture.account, &mut file, &reserved).unwrap();
    }
    let outcome = fixture.observe(&io, &mock, READ_ONLY, 4, false);
    assert!(!outcome.quota.eligible && !can_launch_explicit(&outcome.quota));
    assert_ne!(outcome.details.observed_at, Some(observed));
    assert_eq!(mock.gets("/usage"), 1);
}

fn daemonless_import_probe(
    fixture: &Fixture,
    io: &dyn StateIo,
    force: bool,
    native: impl FnOnce() -> Result<Value, NativeProbeError>,
) -> ProbeOutcome {
    let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
    crate::probe_state::run(
        Some(&fixture.store),
        io,
        &fixture.account,
        Some(ModelFamily::Opus),
        force,
        &Cancel::new(),
        || fixture.now,
        native,
    )
}

fn fresh_daemonless_import(fixture: &Fixture, io: &dyn StateIo) -> SystemTime {
    let observed = fixture.now - Duration::from_secs(1);
    with_imported_claude(
        fixture,
        io,
        observed,
        fixture.now + Duration::from_secs(60),
        10.0,
    );
    observed
}

#[test]
fn daemonless_import_cannot_bypass_auth_and_spent_guards() {
    for (status, pending, probe_auth) in [
        (Some(AuthStatus::AuthExpired), false, false),
        (Some(AuthStatus::AuthDead), false, false),
        (Some(AuthStatus::FateUnknown), false, false),
        (Some(AuthStatus::Ok), true, false),
        (None, false, true),
    ] {
        let fixture = Fixture::new();
        let io = fixture.store.state_io();
        let observed = fresh_daemonless_import(&fixture, &io);
        {
            let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
            let mut file = fixture.saved(&io);
            file.auth = status.map(|status| codator_core::state::AuthState {
                status,
                since: timestamp::format(fixture.now - Duration::from_secs(10)),
                credential_fp: None,
                struck_fp: None,
                pending_refresh_fp: pending.then(|| "local-pending-fingerprint".into()),
                extra: Default::default(),
            });
            if probe_auth {
                let mut probe = ProbeState::reserved(fixture.now - Duration::from_secs(10));
                probe.outcome = Outcome::Auth;
                persist(&io, &fixture.account, &mut file, &probe).unwrap();
            } else {
                io.store(&fixture.account, &file).unwrap();
            }
        }

        let outcome = daemonless_import_probe(&fixture, &io, false, || {
            panic!("local auth guard started a native probe");
        });
        assert!(
            !outcome.quota.eligible && !can_launch_explicit(&outcome.quota),
            "status={status:?}, pending={pending}, probe_auth={probe_auth}"
        );
        assert_ne!(outcome.details.observed_at, Some(observed));
        assert_eq!(outcome.quota.probe_failure, Some(ProbeFailureKind::Auth));
    }
}

#[test]
fn daemonless_import_rechecks_email_and_org_at_cache_read() {
    for (email, org) in [
        ("other@example.test", "org-1"),
        ("work@example.test", "org-2"),
    ] {
        let fixture = Fixture::new();
        let io = fixture.store.state_io();
        let observed = fresh_daemonless_import(&fixture, &io);
        write(
            &fixture.account.native_dir.join(".config.json"),
            json!({"oauthAccount":{"emailAddress":email,"organizationUuid":org}}).to_string(),
            0o600,
        );
        let outcome =
            daemonless_import_probe(&fixture, &io, false, || Ok(fixtures::complete(55.0, 20.0)));
        assert_eq!(outcome.details.observed_at, Some(fixture.now));
        assert_ne!(outcome.details.observed_at, Some(observed));
        assert_eq!(outcome.details.windows[1].used_percent, Some(55.0));
    }
}

#[test]
fn forced_daemonless_probe_bypasses_a_fresh_import() {
    let fixture = Fixture::new();
    let io = fixture.store.state_io();
    let observed = fresh_daemonless_import(&fixture, &io);
    let outcome =
        daemonless_import_probe(&fixture, &io, true, || Ok(fixtures::complete(55.0, 20.0)));
    assert_eq!(outcome.details.observed_at, Some(fixture.now));
    assert_ne!(outcome.details.observed_at, Some(observed));
    assert_eq!(outcome.details.windows[1].used_percent, Some(55.0));
}

#[test]
fn daemonless_import_requires_local_credentials_and_verified_identity() {
    for (rotation, unconfirmed, logged_out) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let fixture = Fixture::new();
        let io = fixture.store.state_io();
        let observed = fresh_daemonless_import(&fixture, &io);
        {
            let _lock = wait_for_account_lock(&fixture.store, &fixture.account);
            let mut file = fixture.saved(&io);
            file.extra.insert(
                "claude_direct".into(),
                json!({
                    "verify_after_rotation": rotation, "identity_unconfirmed": unconfirmed
                }),
            );
            io.store(&fixture.account, &file).unwrap();
            if logged_out {
                fs::remove_file(fixture.path()).unwrap();
            }
        }
        let outcome = daemonless_import_probe(&fixture, &io, false, || {
            Err(ProbeFailure::new(ProbeFailureKind::Auth).into())
        });
        assert!(
            !outcome.quota.eligible && !can_launch_explicit(&outcome.quota),
            "rotation={rotation}, unconfirmed={unconfirmed}, logged_out={logged_out}"
        );
        assert_eq!(outcome.quota.probe_failure, Some(ProbeFailureKind::Auth));
        assert_ne!(outcome.details.observed_at, Some(observed));
    }
}

fn profile(account: Value, organization: Value) -> Value {
    let mut account = account;
    account["email"] = json!("work@example.test");
    let mut organization = organization;
    organization["uuid"] = json!("org-1");
    json!({"account": account, "organization": organization})
}

#[test]
fn profile_plan_follows_native_organization_type_table() {
    let plan = |account: Value, organization: Value| {
        direct::profile_plan(
            &profile(account, organization),
            "work@example.test",
            "org-1",
        )
    };
    let max_flags = json!({"has_claude_max": true, "has_claude_pro": false});
    let no_flags = json!({"has_claude_max": false, "has_claude_pro": false});
    for (kind, expected) in [
        ("claude_max", Some("max")),
        ("claude_pro", Some("pro")),
        ("claude_team", Some("team")),
        ("claude_enterprise", Some("enterprise")),
        ("CLAUDE_MAX", Some("max")),
        ("max", Some("max")),
        ("pro", Some("pro")),
        ("team", Some("team")),
        ("enterprise", Some("enterprise")),
        ("free", Some("free")),
        ("claude_free", Some("free")),
        // Native maps any other type to no subscription; Codator stays unconfirmed.
        ("api", None),
        ("", None),
    ] {
        assert_eq!(
            plan(no_flags.clone(), json!({"organization_type": kind})),
            expected,
            "{kind}"
        );
        // Account flags never override a type native recognises or rejects.
        if kind != "claude_max" && kind != "CLAUDE_MAX" && kind != "max" {
            assert_eq!(
                plan(max_flags.clone(), json!({"organization_type": kind})),
                expected,
                "{kind} with has_claude_max"
            );
        }
    }
    // Live Max shape: flags on `account`, type on `organization`, no subscription_type.
    let live: Value = serde_json::from_str(PROFILE).unwrap();
    assert_eq!(
        direct::profile_plan(&live, "WORK@example.test", "org-1"),
        Some("max")
    );
    // Fallbacks only when organization_type is absent.
    assert_eq!(
        plan(no_flags.clone(), json!({"subscription_type": "pro"})),
        Some("pro")
    );
    assert_eq!(plan(max_flags, json!({})), Some("max"));
    assert_eq!(
        plan(
            json!({"has_claude_pro": true}),
            json!({"organization_type": null})
        ),
        Some("pro")
    );
    assert_eq!(plan(no_flags, json!({})), None);
    // A present field decides alone, even unrecognised or malformed.
    for (account, organization) in [
        (
            json!({}),
            json!({"organization_type": "api", "subscription_type": "max"}),
        ),
        (
            json!({}),
            json!({"organization_type": "api", "subscription_type": "free"}),
        ),
        (
            json!({"has_claude_max": true}),
            json!({"organization_type": 5}),
        ),
        (
            json!({"has_claude_max": true}),
            json!({"organization_type": {"kind": "claude_max"}}),
        ),
        (
            json!({"has_claude_max": true}),
            json!({"organization_type": null, "subscription_type": "bogus"}),
        ),
    ] {
        assert_eq!(
            plan(account.clone(), organization.clone()),
            None,
            "{account} {organization}"
        );
    }
    // A different identity never yields a plan.
    for (email, org) in [
        ("other@example.test", "org-1"),
        ("work@example.test", "org-2"),
    ] {
        assert_eq!(
            direct::profile_plan(&live, email, org),
            None,
            "{email} {org}"
        );
    }
    let mut missing = live.clone();
    missing["organization"]
        .as_object_mut()
        .unwrap()
        .remove("uuid");
    assert_eq!(
        direct::profile_plan(&missing, "work@example.test", "org-1"),
        None
    );
}

fn profile_reply(body: Value) -> Reply {
    reply(200, body)
}

#[test]
fn live_profile_shapes_verify_every_subscription_plan() {
    for (credential_plan, kind, expected) in [
        ("max", "claude_max", "max"),
        // Live claude1: credentials still say pro, the server says Max.
        ("pro", "claude_max", "max"),
        ("pro", "claude_pro", "pro"),
        ("max", "claude_pro", "pro"),
        ("team", "claude_team", "team"),
        ("enterprise", "claude_enterprise", "enterprise"),
    ] {
        let fixture = Fixture::new();
        let mut disk = fixture.disk();
        disk["claudeAiOauth"]["subscriptionType"] = json!(credential_plan);
        write(&fixture.path(), disk.to_string(), 0o600);
        let state = fixture.store.state_io();
        let body = profile(
            json!({"has_claude_max": kind == "claude_max", "has_claude_pro": kind == "claude_pro"}),
            json!({"organization_type": kind, "billing_type": "stripe_subscription"}),
        );
        let http = Mock {
            profiles: Mutex::new(VecDeque::from([profile_reply(body)])),
            ..Mock::new([usable_usage(), usable_usage()], [])
        };
        let case = format!("{credential_plan} credentials, {kind} profile");
        let first = fixture.observe(&state, &http, READ_ONLY, 0, false);
        assert!(
            first.quota.known && first.quota.subscription && first.quota.eligible,
            "{case}: {first:?}"
        );
        assert!(can_launch_explicit(&first.quota), "{case}");
        let saved = fixture.saved(&state);
        let probe = saved.probe.unwrap();
        // Stored snapshots normalise every subscription plan to "pro" (v1 parity);
        // the verified plan lives in the confirmation cache.
        assert_eq!(probe["snapshot"]["subscription_type"], "pro", "{case}");
        assert_eq!(probe["outcome"], "usable", "{case}");
        assert_eq!(
            saved.extra["claude_direct"]["confirmation"]["plan"], expected,
            "{case}"
        );
        assert_eq!(
            saved.extra["claude_direct"]["confirmation"]["credential_plan"],
            if credential_plan == expected {
                json!(null)
            } else {
                json!(credential_plan)
            },
            "{case}"
        );
        assert_eq!(
            saved.auth.as_ref().map(|auth| auth.status),
            Some(AuthStatus::Ok),
            "{case}"
        );
        assert_eq!(first.details.auth_status, Some(AuthStatus::Ok), "{case}");
        // The confirmation is cached even when the credentials' plan lags the profile.
        let second = fixture.observe(&state, &http, READ_ONLY, 11, true);
        assert!(second.quota.eligible, "{case}: {second:?}");
        assert_eq!(http.gets("/profile"), 1, "{case}");
        assert_eq!(http.gets("/usage"), 2, "{case}");
    }
}

#[test]
fn unrecognised_or_foreign_profiles_stay_unconfirmed_never_ineligible() {
    for body in [
        profile(
            json!({"has_claude_max": true}),
            json!({"organization_type": "api"}),
        ),
        profile(json!({}), json!({})),
        json!({
            "account": {"email": "other@example.test", "has_claude_max": true},
            "organization": {"uuid": "org-1", "organization_type": "claude_max"},
        }),
        json!({
            "account": {"email": "work@example.test", "has_claude_max": true},
            "organization": {"uuid": "org-2", "organization_type": "claude_max"},
        }),
    ] {
        let fixture = Fixture::new();
        let state = fixture.store.state_io();
        let http = Mock {
            profiles: Mutex::new(VecDeque::from([profile_reply(body.clone())])),
            ..Mock::new([usable_usage()], [])
        };
        let outcome = fixture.observe(&state, &http, READ_ONLY, 0, true);
        assert!(
            !outcome.quota.known && !outcome.quota.eligible,
            "{body}: {outcome:?}"
        );
        assert!(!can_launch_explicit(&outcome.quota), "{body}");
        assert_ne!(
            outcome.quota.reason, "ordinary included usage is disallowed",
            "{body}: an unconfirmed profile must not read as no subscription"
        );
        let saved = fixture.saved(&state);
        if let Some(probe) = &saved.probe {
            assert!(
                !(probe["snapshot"]["subscription_type"].is_null()
                    && probe["snapshot"]["rate_limits_available"] == true),
                "{body}: {probe}"
            );
        }
        assert_eq!(saved.extra["claude_direct"]["identity_unconfirmed"], true);
        assert_eq!(http.gets("/profile"), 1);
    }
}

fn set_plan(fixture: &Fixture, plan: &str) {
    let mut disk = fixture.disk();
    disk["claudeAiOauth"]["subscriptionType"] = json!(plan);
    write(&fixture.path(), disk.to_string(), 0o600);
}

fn set_identity(fixture: &Fixture, email: &str, org: &str) {
    write(
        &fixture.account.native_dir.join(".config.json"),
        json!({"oauthAccount":{"emailAddress":email,"organizationUuid":org}}).to_string(),
        0o600,
    );
}

#[test]
fn confirmation_cache_rechecks_local_identity_before_reuse() {
    for (email, org) in [
        ("other@example.test", "org-1"),
        ("work@example.test", "org-2"),
    ] {
        let fixture = Fixture::new();
        set_plan(&fixture, "pro");
        let state = fixture.store.state_io();
        let http = Mock::new([usable_usage(), usable_usage()], []);
        assert!(
            fixture
                .observe(&state, &http, READ_ONLY, 0, false)
                .quota
                .eligible
        );
        set_identity(&fixture, email, org);
        // The profile still names the original identity: not the configured one.
        let changed = fixture.observe(&state, &http, READ_ONLY, 11, true);
        assert!(
            !changed.quota.eligible && !can_launch_explicit(&changed.quota),
            "{email} {org}: {changed:?}"
        );
        assert_eq!(http.gets("/profile"), 2, "{email} {org}");
    }
}

#[test]
fn confirmation_cache_retires_a_lagging_credential_plan() {
    let fixture = Fixture::new();
    set_plan(&fixture, "free");
    let state = fixture.store.state_io();
    let free = profile(json!({}), json!({"organization_type": "claude_free"}));
    let http = Mock {
        profiles: Mutex::new(VecDeque::from([
            Ok(HttpResponse {
                status: 200,
                retry_after: None,
                body: PROFILE.as_bytes().to_vec(),
            }),
            profile_reply(free),
        ])),
        ..Mock::new([usable_usage(), usable_usage(), usable_usage()], [])
    };
    // Credentials lag the server's Max plan: the profile wins and is cached.
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 0, false)
            .quota
            .eligible
    );
    // The credentials catch up: still cached, and the lagging key is retired.
    set_plan(&fixture, "max");
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 11, true)
            .quota
            .eligible
    );
    assert_eq!(http.gets("/profile"), 1);
    assert_eq!(
        fixture.saved(&state).extra["claude_direct"]["confirmation"]["credential_plan"],
        json!(null)
    );
    // Back to free: re-verified, and the server now says Free.
    set_plan(&fixture, "free");
    let downgraded = fixture.observe(&state, &http, READ_ONLY, 22, true);
    assert_eq!(http.gets("/profile"), 2);
    assert!(
        !downgraded.quota.eligible && !can_launch_explicit(&downgraded.quota),
        "{downgraded:?}"
    );
}

#[test]
fn confirmation_cache_matches_plan_case_insensitively() {
    let fixture = Fixture::new();
    set_plan(&fixture, "MAX");
    let state = fixture.store.state_io();
    let http = Mock::new([usable_usage(), usable_usage()], []);
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 0, false)
            .quota
            .eligible
    );
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 11, true)
            .quota
            .eligible
    );
    assert_eq!(http.gets("/profile"), 1);
}

#[test]
fn unconfirmed_identity_never_exports_the_retained_observation() {
    let fixture = Fixture::new();
    let state = fixture.store.state_io();
    let http = Mock::new([usable_usage(), usable_usage()], []);
    assert!(
        fixture
            .observe(&state, &http, READ_ONLY, 0, false)
            .quota
            .eligible
    );
    let at = fixture.now + Duration::from_secs(1);
    assert!(crate::snapshot::snapshot_windows(&fixture.saved(&state), at).is_some());

    // A new login for another identity; the profile still answers for the old one.
    fixture.credentials(NEXT_ACCESS, NEXT_REFRESH, 3600);
    set_identity(&fixture, "other@example.test", "org-2");
    let hidden = fixture.observe(&state, &http, READ_ONLY, 11, true);
    assert!(!hidden.quota.eligible && !can_launch_explicit(&hidden.quota));
    let saved = fixture.saved(&state);
    assert_eq!(saved.extra["claude_direct"]["identity_unconfirmed"], true);
    assert!(
        crate::snapshot::snapshot_windows(&saved, fixture.now + Duration::from_secs(12)).is_none()
    );
}

#[test]
fn changed_identity_stays_hidden_when_reconfirmation_fails() {
    for failure in ["rate limit", "invalid lock"] {
        let fixture = Fixture::new();
        set_plan(&fixture, "pro");
        let state = fixture.store.state_io();
        let http = Mock {
            profiles: Mutex::new(VecDeque::from([
                Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: PROFILE.as_bytes().to_vec(),
                }),
                reply(429, json!({})),
            ])),
            ..Mock::new([usable_usage(), usable_usage()], [])
        };
        assert!(
            fixture
                .observe(&state, &http, READ_ONLY, 0, false)
                .quota
                .eligible
        );
        set_identity(&fixture, "other@example.test", "org-2");
        if failure == "invalid lock" {
            write(
                &fixture.account.native_dir.join(".config.json.lock"),
                "not a lock directory",
                0o600,
            );
        }
        let changed = fixture.observe(&state, &http, READ_ONLY, 11, true);
        assert!(
            !changed.quota.eligible && !can_launch_explicit(&changed.quota),
            "{failure}: {changed:?}"
        );
        assert_eq!(
            fixture.saved(&state).extra["claude_direct"]["identity_unconfirmed"],
            true,
            "{failure}"
        );
    }
}
