use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::fsutil::Dir;
use codator_core::store::Store;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::native::{OutputError, collect_output};
use crate::timestamp;
use crate::usage::{MAX_FRAME, known_subscription};

const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const SETUP_TEMP: &str = ".codator-onboarding.tmp";
const MAX_LOGIN_MILLIS: f64 = 253_402_300_799_999.0;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub email: Option<String>,
    pub org_uuid: Option<String>,
}

type ConfigValues = BTreeMap<String, Box<RawValue>>;

struct Config {
    name: &'static str,
    bytes: Vec<u8>,
    values: ConfigValues,
}

pub(crate) fn native_dir(store: &Store, account: &Account) -> Result<Dir, String> {
    if account.provider != Provider::Claude || !account.native_dir.is_absolute() {
        return Err("Claude account profile is unavailable".into());
    }
    let dir = store
        .native_dir(account)
        .map_err(|_| "Claude account profile is unavailable")?;
    if dir.path() != account.native_dir {
        return Err("Claude account profile is unavailable".into());
    }
    Ok(dir)
}

fn read_config(dir: &Dir) -> Result<Option<Config>, String> {
    for name in [".config.json", ".claude.json"] {
        let bytes = dir
            .read_private_limited(name, 0o600, MAX_FRAME)
            .map_err(|_| "Claude config is unsafe, unreadable or too large")?;
        if let Some(bytes) = bytes {
            let values =
                serde_json::from_slice(&bytes).map_err(|_| "Claude config is malformed")?;
            return Ok(Some(Config {
                name,
                bytes,
                values,
            }));
        }
    }
    Ok(None)
}

fn candidate(dir: &Dir) -> Result<Option<Config>, String> {
    Ok(read_config(dir)?.filter(|config| {
        config
            .values
            .get("oauthAccount")
            .is_some_and(|oauth| oauth.get() != "null")
            && !config.values.contains_key("hasCompletedOnboarding")
    }))
}

pub fn identity(store: &Store, account: &Account) -> Identity {
    let Some(oauth) = native_dir(store, account)
        .ok()
        .and_then(|dir| read_config(&dir).ok().flatten())
        .and_then(|mut config| config.values.remove("oauthAccount"))
    else {
        return Identity::default();
    };
    // Read only the identity keys and leave all other OAuth strings uninterpreted.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct OAuth<'a> {
        #[serde(borrow)]
        email_address: Option<&'a RawValue>,
        #[serde(borrow)]
        organization_uuid: Option<&'a RawValue>,
    }
    let Ok(data) = serde_json::from_str::<OAuth>(oauth.get()) else {
        return Identity::default();
    };
    let get = |field: Option<&RawValue>| {
        field
            .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
            .filter(|value| !value.is_empty())
    };
    Identity {
        email: get(data.email_address),
        org_uuid: get(data.organization_uuid),
    }
}

pub fn login_expiry(store: &Store, account: &Account, cancel: &Cancel) -> Option<SystemTime> {
    // A Keychain login can supersede an old .credentials.json on macOS.
    if cfg!(target_os = "macos") {
        let dir = native_dir(store, account).ok()?;
        let native = codator_core::process::find_native(Provider::Claude).ok()?;
        return auth_status(&native, dir.path(), cancel, SETUP_TIMEOUT)
            .ok()
            .flatten();
    }
    file_login_expiry(store, account)
}

fn file_login_expiry(store: &Store, account: &Account) -> Option<SystemTime> {
    #[derive(Deserialize)]
    struct Credentials {
        #[serde(rename = "claudeAiOauth")]
        oauth: Option<Expiry>,
    }
    #[derive(Deserialize)]
    struct Expiry {
        #[serde(rename = "refreshTokenExpiresAt")]
        expires: Option<f64>,
    }

    let dir = native_dir(store, account).ok()?;
    let bytes = dir
        .read_private_limited(".credentials.json", 0o600, MAX_FRAME)
        .ok()??;
    let millis = serde_json::from_slice::<Credentials>(&bytes)
        .ok()?
        .oauth?
        .expires?;
    if !(1.0..=MAX_LOGIN_MILLIS).contains(&millis) {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_millis(millis as u64))
}

pub fn login_expiry_text(expires: SystemTime, now: SystemTime) -> (String, bool) {
    const DAY_MILLIS: i128 = 86_400_000;
    let millis = timestamp::unix_millis(expires) - timestamp::unix_millis(now);
    let days = (millis + DAY_MILLIS - 1).div_euclid(DAY_MILLIS);
    match days {
        ..=0 => ("login expired".into(), true),
        1 => ("login expires in 1 day".into(), true),
        days => (format!("login expires in {days} days"), days <= 3),
    }
}

pub fn recover_setup(
    store: &Store,
    account: &Account,
    native: &Path,
    cancel: &Cancel,
) -> Result<(), String> {
    recover_with_timeout(store, account, native, cancel, SETUP_TIMEOUT)
}

fn recover_with_timeout(
    store: &Store,
    account: &Account,
    native: &Path,
    cancel: &Cancel,
    timeout: Duration,
) -> Result<(), String> {
    check_cancel(cancel)?;
    let dir = native_dir(store, account)?;
    if candidate(&dir)?.is_none() {
        return Ok(());
    }
    auth_status(native, dir.path(), cancel, timeout)?;
    check_cancel(cancel)?;

    // The native auth command can finish onboarding or rewrite the config itself.
    let dir = native_dir(store, account)?;
    let Some(mut config) = candidate(&dir)? else {
        return Ok(());
    };
    config.values.insert(
        "hasCompletedOnboarding".into(),
        RawValue::from_string("true".into()).expect("valid JSON literal"),
    );
    let data = serde_json::to_vec(&config.values).map_err(|_| "Claude config is malformed")?;
    if data.len() > MAX_FRAME {
        return Err("Claude config is too large to update safely".into());
    }
    replace_setup(&dir, config.name, &config.bytes, &data)
        .map_err(|_| "cannot atomically update Claude setup state")?;
    eprintln!(
        "codator: recovered Claude setup state for account {}",
        account.name
    );
    Ok(())
}

fn check_cancel(cancel: &Cancel) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("Claude setup recovery cancelled".into());
    }
    Ok(())
}

fn replace_setup(dir: &Dir, name: &str, expected: &[u8], data: &[u8]) -> io::Result<()> {
    dir.replace_private_if_unchanged(name, SETUP_TEMP, Some(expected), data, 0o600)
}

fn auth_status(
    native: &Path,
    profile: &Path,
    cancel: &Cancel,
    timeout: Duration,
) -> Result<Option<SystemTime>, &'static str> {
    let output = collect_output(
        native,
        &["auth", "status", "--json"],
        profile,
        Some(profile),
        MAX_FRAME,
        timeout,
        cancel,
    )
    .map_err(|error| match error {
        OutputError::Start => "cannot start isolated Claude auth status",
        OutputError::Io => "isolated Claude auth status output is unreadable",
        OutputError::TooLarge => "isolated Claude auth status is too large",
        OutputError::TimedOut => "isolated Claude auth status timed out",
        OutputError::Cancelled => "Claude setup recovery cancelled",
        OutputError::Exit => "isolated Claude auth status failed",
    })?;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct AuthStatus {
        logged_in: Option<bool>,
        auth_method: Option<String>,
        api_provider: Option<String>,
        subscription_type: Option<String>,
        login_expires_at: Option<serde_json::Value>,
    }

    let status: AuthStatus =
        serde_json::from_slice(&output).map_err(|_| "isolated Claude auth status is malformed")?;
    if status.logged_in == Some(true)
        && status.auth_method.as_deref() == Some("claude.ai")
        && status.api_provider.as_deref() == Some("firstParty")
        && status
            .subscription_type
            .as_deref()
            .is_some_and(known_subscription)
    {
        Ok(status
            .login_expires_at
            .filter(serde_json::Value::is_string)
            .and_then(|value| timestamp::reset(&value).ok().flatten()))
    } else {
        Err("isolated Claude auth status did not confirm a Claude.ai first-party subscription")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Instant;

    use serde_json::{Value, json};

    use crate::tests::{account, assert_stopped, at, executable, wait_for_account_lock, write};

    use super::*;

    const STATUS: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max","unknown":"fixture"}"#;
    const CONFIG: &str = r#"{"oauthAccount":{"emailAddress":"fixture@example.com","organizationUuid":"fixture-org","token":"fixture"},"number":9007199254740993,"other":{"keep":[1,2,3]}}"#;

    fn auth_script(path: &Path, body: &str) {
        let header = r#"#!/bin/sh
set -eu
[ "$#" -eq 3 ] && [ "$1" = auth ] && [ "$2" = status ] && [ "$3" = --json ]
[ "$PWD" = "$CLAUDE_CONFIG_DIR" ] && [ "$PWD" = "$CLAUDE_SECURESTORAGE_CONFIG_DIR" ]
printf 'auth\n' >> "$PWD/auth-count"
"#;
        executable(path, &format!("{header}\n{body}\n"));
    }

    fn output(response: &str) -> String {
        format!("printf '%s\\n' '{response}'")
    }

    #[test]
    fn setup_recovers_only_preferred_config_and_preserves_every_other_value() {
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        let preferred = a.native_dir.join(".config.json");
        let fallback = a.native_dir.join(".claude.json");
        let credential = a.native_dir.join(".credentials.json");
        write(&preferred, CONFIG, 0o600);
        write(
            &fallback,
            r#"{"oauthAccount":{"emailAddress":"legacy@example.com"},"hasCompletedOnboarding":false}"#,
            0o600,
        );
        write(&credential, b"fixture", 0o600);
        let native = dir.path().join("claude");
        auth_script(&native, &output(STATUS));
        let lock = wait_for_account_lock(&store, &a);
        assert_eq!(
            identity(&store, &a),
            Identity {
                email: Some("fixture@example.com".into()),
                org_uuid: Some("fixture-org".into()),
            }
        );
        recover_setup(&store, &a, &native, &Cancel::new()).unwrap();
        recover_setup(&store, &a, &native, &Cancel::new()).unwrap();
        lock.release().unwrap();
        wait_for_account_lock(&store, &a).release().unwrap();
        let mut expected: Value = serde_json::from_str(CONFIG).unwrap();
        expected["hasCompletedOnboarding"] = json!(true);
        let actual: Value = serde_json::from_slice(&fs::read(&preferred).unwrap()).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            fs::metadata(&preferred).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(a.native_dir.join("auth-count")).unwrap(),
            "auth\n"
        );
        assert!(
            fs::read_to_string(&fallback)
                .unwrap()
                .contains("\"hasCompletedOnboarding\":false")
        );
        assert_eq!(fs::read_to_string(credential).unwrap(), "fixture");
        assert!(!a.native_dir.join(SETUP_TEMP).exists());
        fs::remove_file(preferred).unwrap();
        assert_eq!(
            identity(&store, &a).email.as_deref(),
            Some("legacy@example.com")
        );
    }

    #[test]
    fn non_candidates_and_unverified_auth_never_write_config() {
        for (contents, response, want_error, want_auth) in [
            (
                r#"{"oauthAccount":{},"hasCompletedOnboarding":true}"#,
                STATUS,
                false,
                false,
            ),
            (
                r#"{"oauthAccount":{},"hasCompletedOnboarding":false}"#,
                STATUS,
                false,
                false,
            ),
            (
                r#"{"oauthAccount":{},"hasCompletedOnboarding":null}"#,
                STATUS,
                false,
                false,
            ),
            (r#"{"oauthAccount":null}"#, STATUS, false, false),
            (r#"{"other":1}"#, STATUS, false, false),
            ("{", STATUS, true, false),
            (r#"{} {}"#, STATUS, true, false),
            (CONFIG, "{}", true, true),
            (CONFIG, "{", true, true),
            (
                CONFIG,
                r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","subscriptionType":"max"}"#,
                true,
                true,
            ),
            (
                CONFIG,
                r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"free"}"#,
                true,
                true,
            ),
        ] {
            let dir = crate::tests::tempdir();
            let (store, a) = account(dir.path());
            let path = a.native_dir.join(".claude.json");
            write(&path, contents, 0o600);
            let native = dir.path().join("claude");
            auth_script(&native, &output(response));
            assert_eq!(
                recover_setup(&store, &a, &native, &Cancel::new()).is_err(),
                want_error,
                "{contents} / {response}"
            );
            assert_eq!(a.native_dir.join("auth-count").exists(), want_auth);
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
        }
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        recover_setup(&store, &a, &dir.path().join("missing-bin"), &Cancel::new()).unwrap();
        assert!(!a.native_dir.join(".claude.json").exists());
    }

    #[test]
    fn rejects_unsafe_config_without_falling_back_or_starting_auth() {
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        let target = dir.path().join("target");
        let preferred = a.native_dir.join(".config.json");
        let native = dir.path().join("claude");
        let fallback = a.native_dir.join(".claude.json");
        write(&target, CONFIG, 0o600);
        write(&fallback, CONFIG, 0o600);
        symlink(&target, &preferred).unwrap();
        auth_script(&native, &output(STATUS));
        assert!(recover_setup(&store, &a, &native, &Cancel::new()).is_err());
        assert_eq!(identity(&store, &a), Identity::default());
        fs::remove_file(&preferred).unwrap();
        write(&preferred, CONFIG, 0o644);
        assert!(recover_setup(&store, &a, &native, &Cancel::new()).is_err());
        assert_eq!(
            fs::metadata(&preferred).unwrap().permissions().mode() & 0o777,
            0o644
        );
        if rustix::process::geteuid().is_root() {
            use rustix::fs::chown;
            use rustix::process::Uid;
            fs::set_permissions(&preferred, fs::Permissions::from_mode(0o600)).unwrap();
            chown(&preferred, Some(Uid::from_raw(1)), None).unwrap();
            assert!(recover_setup(&store, &a, &native, &Cancel::new()).is_err());
        }
        assert_eq!(fs::read_to_string(target).unwrap(), CONFIG);
        assert_eq!(fs::read_to_string(fallback).unwrap(), CONFIG);
        assert!(!a.native_dir.join("auth-count").exists());
    }

    #[test]
    fn native_config_updates_win_and_replacement_refuses_changed_or_absent_destination() {
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        let path = a.native_dir.join(".claude.json");
        let native = dir.path().join("claude");
        let replacement = r#"{"oauthAccount":{"emailAddress":"updated@example.com"},"hasCompletedOnboarding":false}"#;
        write(&path, CONFIG, 0o600);
        auth_script(
            &native,
            &format!(
                "printf '%s' '{replacement}' > .claude.json\n{}",
                output(STATUS)
            ),
        );
        recover_setup(&store, &a, &native, &Cancel::new()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
        let dir = store.native_dir(&a).unwrap();
        assert!(replace_setup(&dir, ".claude.json", CONFIG.as_bytes(), b"{}").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
        fs::remove_file(&path).unwrap();
        assert!(replace_setup(&dir, ".claude.json", CONFIG.as_bytes(), b"{}").is_err());
        assert!(!path.exists());
    }

    #[test]
    fn auth_group_is_killed_after_cancellation_or_parent_exit() {
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        let path = a.native_dir.join(".claude.json");
        let native = dir.path().join("claude");
        let pid = a.native_dir.join("child.pid");
        let child = "/bin/sleep 30 &\nprintf '%s\\n' \"$!\" > child.pid";
        write(&path, CONFIG, 0o600);
        auth_script(&native, &format!("{child}\nwait"));
        let cancel = Cancel::new();
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !pid.metadata().is_ok_and(|info| info.len() > 0)
                    && started.elapsed() < Duration::from_secs(2)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel.cancel();
            });
            assert_eq!(
                recover_setup(&store, &a, &native, &cancel),
                Err("Claude setup recovery cancelled".into())
            );
        });
        assert_stopped(&pid);
        assert_eq!(fs::read_to_string(&path).unwrap(), CONFIG);
        let exited = dir.path().join("claude-exit");
        auth_script(&exited, &format!("{child}\n{}\nexit 0", output(STATUS)));
        recover_setup(&store, &a, &exited, &Cancel::new()).unwrap();
        assert_stopped(&pid);
        assert!(
            fs::read_to_string(path)
                .unwrap()
                .contains("\"hasCompletedOnboarding\":true")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_stdout_is_bounded_even_after_auth_parent_exits() {
        use rustix::process::{Pid, Signal, kill_process};

        if !Path::new("/usr/bin/setsid").is_file() {
            return;
        }
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        let path = a.native_dir.join(".claude.json");
        let native = dir.path().join("claude");
        write(&path, CONFIG, 0o600);
        auth_script(
            &native,
            &format!(
                r#"/usr/bin/setsid /bin/sh -c 'printf "%s" "$$" > detached.pid; exec /bin/sleep 30' &
while [ ! -s detached.pid ]; do :; done
{}
exit 0"#,
                output(STATUS)
            ),
        );
        let started = Instant::now();
        let actual = recover_with_timeout(
            &store,
            &a,
            &native,
            &Cancel::new(),
            Duration::from_millis(250),
        );
        let pid_file = a.native_dir.join("detached.pid");
        let pid = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = kill_process(Pid::from_raw(pid).unwrap(), Signal::KILL);
        assert_stopped(&pid_file);
        assert_eq!(actual, Err("isolated Claude auth status timed out".into()));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(fs::read_to_string(path).unwrap(), CONFIG);
    }

    #[test]
    fn login_expiry_only_decodes_refresh_expiry_even_if_account_is_locked() {
        let dir = crate::tests::tempdir();
        let (store, a) = account(dir.path());
        let credentials = a.native_dir.join(".credentials.json");
        let lock = wait_for_account_lock(&store, &a);
        assert_eq!(file_login_expiry(&store, &a), None);
        for (data, expected) in [
            (
                r#"{"claudeAiOauth":{"expiresAt":1,"accessToken":"fixture","refreshToken":"fixture"}}"#,
                None,
            ),
            (
                r#"{"claudeAiOauth":{"refreshTokenExpiresAt":"1001"}}"#,
                None,
            ),
            (r#"{"claudeAiOauth":{"refreshTokenExpiresAt":null}}"#, None),
            (r#"{"claudeAiOauth":{"refreshTokenExpiresAt":-1}}"#, None),
            (r#"{"claudeAiOauth":{"refreshTokenExpiresAt":1e300}}"#, None),
            (r#"{"claudeAiOauth":{"refreshTokenExpiresAt":1e999}}"#, None),
            (
                r#"{"claudeAiOauth":{},"mcpOAuth":{"fixture":{"accessToken":"fixture"}}}"#,
                None,
            ),
            (r#"{"claudeAiOauth":{"refreshToken":"fixture""#, None),
            (r#"{"claudeAiOauth":{"refreshTokenExpiresAt":0}}"#, None),
            (
                r#"{"claudeAiOauth":{"refreshTokenExpiresAt":253402300800000}}"#,
                None,
            ),
            (
                r#"{"claudeAiOauth":{"refreshTokenExpiresAt":253402300799999}}"#,
                Some(at("9999-12-31T23:59:59.999Z")),
            ),
            (
                r#"{"claudeAiOauth":{"refreshTokenExpiresAt":1001.8,"expiresAt":999,"accessToken":{"opaque":1},"refreshToken":"fixture"}}"#,
                Some(UNIX_EPOCH + Duration::from_millis(1001)),
            ),
            (r#"{} {}"#, None),
        ] {
            write(&credentials, data, 0o600);
            assert_eq!(file_login_expiry(&store, &a), expected);
        }
        write(
            &credentials,
            r#"{"claudeAiOauth":{"refreshTokenExpiresAt":10123}}"#,
            0o600,
        );
        fs::set_permissions(&credentials, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(file_login_expiry(&store, &a), None);
        let target = dir.path().join("credentials");
        fs::rename(&credentials, &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(target, credentials).unwrap();
        assert_eq!(file_login_expiry(&store, &a), None);
        lock.release().unwrap();
        wait_for_account_lock(&store, &a).release().unwrap();
    }

    #[test]
    fn login_expiry_rounds_up_by_milliseconds_and_warns_at_three_days() {
        let now = at("2026-09-11T00:00:00Z");
        let day = Duration::from_secs(86400);
        assert_eq!(
            login_expiry_text(at("9999-12-31T23:59:59.999Z"), at("2026-10-08T12:00:00Z")),
            ("login expires in 2912163 days".into(), false)
        );
        for (expires, text, warn) in [
            (now - day, "login expired", true),
            (now, "login expired", true),
            (
                now + Duration::from_millis(1),
                "login expires in 1 day",
                true,
            ),
            (now + day, "login expires in 1 day", true),
            (
                now + day + Duration::from_millis(1),
                "login expires in 2 days",
                true,
            ),
            (now + day * 3, "login expires in 3 days", true),
            (
                now + day * 3 + Duration::from_millis(1),
                "login expires in 4 days",
                false,
            ),
        ] {
            assert_eq!(login_expiry_text(expires, now), (text.into(), warn));
        }
    }
}
