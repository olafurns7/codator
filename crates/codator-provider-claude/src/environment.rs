use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use codator_core::env::{build_env, current_env};

const CONFIG_DIRS: [&str; 2] = ["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"];

pub fn env(native_dir: Option<&Path>, base: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    let dir = native_dir
        .filter(|path| !path.as_os_str().is_empty())
        .and_then(|path| std::path::absolute(path).ok())
        .map(clean_absolute);
    let overrides = dir.map_or_else(Vec::new, |dir| {
        CONFIG_DIRS
            .into_iter()
            .map(|name| (name.into(), dir.as_os_str().to_owned()))
            .collect()
    });
    let base: Vec<_> = base
        .iter()
        .filter(|(key, _)| !denied(key))
        .cloned()
        .collect();
    build_env(&base, &[], &overrides)
}

fn clean_absolute(path: PathBuf) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            _ => clean.push(component),
        }
    }
    clean
}

fn denied(key: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    let has = |parts: &[&str]| parts.iter().any(|part| key.contains(part));
    if CONFIG_DIRS.contains(&key.as_str()) {
        return true;
    }
    if key.starts_with("ANTHROPIC_") {
        return has(&[
            "API_KEY",
            "AUTH_TOKEN",
            "OAUTH",
            "BASE_URL",
            "CUSTOM_HEADERS",
            "ORGANIZATION_ID",
            "FEDERATION_RULE_ID",
            "WORKSPACE_ID",
            "PROFILE",
            "BEARER_TOKEN",
            "ACCESS_TOKEN",
            "REFRESH_TOKEN",
            "CREDENTIAL",
            "SECRET",
            "BILLING",
            "SPEND",
        ]) || key == "ANTHROPIC_VERTEX_PROJECT_ID";
    }
    if key.starts_with("CLAUDE_CODE_") {
        return key.starts_with("CLAUDE_CODE_USE_")
            || has(&[
                "OAUTH",
                "API_KEY",
                "AUTH_TOKEN",
                "BASE_URL",
                "CUSTOM_HEADERS",
                "BILLING",
                "SPEND",
                "EXTRA_USAGE",
            ]);
    }
    if key.starts_with("AWS_") {
        return has(&[
            "ACCESS_KEY",
            "SECRET",
            "SESSION_TOKEN",
            "BEARER_TOKEN",
            "CREDENTIAL",
        ]) || key.ends_with("_PROFILE");
    }
    matches!(
        key.as_str(),
        "GOOGLE_APPLICATION_CREDENTIALS"
            | "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"
            | "CLOUDSDK_AUTH_ACCESS_TOKEN"
    )
}

pub(crate) fn probe_env(native_dir: Option<&Path>) -> Vec<(OsString, OsString)> {
    probe_env_from(native_dir, &current_env())
}

pub(crate) fn probe_env_from(
    native_dir: Option<&Path>,
    base: &[(OsString, OsString)],
) -> Vec<(OsString, OsString)> {
    // USER is required by Claude's macOS Keychain lookup.
    const ALLOWED: [&str; 6] = ["HOME", "PATH", "LANG", "LC_ALL", "TMPDIR", "USER"];
    let mut filtered: Vec<_> = base
        .iter()
        .filter(|(key, _)| ALLOWED.iter().any(|allowed| key == allowed))
        .cloned()
        .collect();
    filtered.extend(
        [
            "DO_NOT_TRACK",
            "DISABLE_AUTOUPDATER",
            "DISABLE_ERROR_REPORTING",
            "DISABLE_BUG_COMMAND",
            "DISABLE_TELEMETRY",
        ]
        .map(|key| (key.into(), "1".into())),
    );
    env(native_dir, &filtered)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn entries(raw: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        raw.iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect()
    }

    #[test]
    fn inherited_auth_and_routing_overrides_are_stripped() {
        let keys = [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_VENDOR_API_KEY",
            "ANTHROPIC_VERTEX_PROJECT_ID",
            "anthropic_fake_spend",
            "CLAUDE_CODE_FUTURE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_CUSTOM_OAUTH_URL",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_DEFAULT_PROFILE",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
            "CLOUDSDK_AUTH_ACCESS_TOKEN",
        ];
        let base = entries(&[
            ("PATH", "/usr/bin"),
            ("TERM", "xterm"),
            ("GITHUB_TOKEN", "keep"),
            ("ANTHROPIC_MODEL", "sonnet"),
            ("CLAUDE_CONFIG_DIR", "/tmp/other"),
            ("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/tmp/other"),
        ])
        .into_iter()
        .chain(entries(&keys.map(|key| (key, "fixture"))))
        .collect::<Vec<_>>();
        let output: BTreeMap<_, _> = env(Some(Path::new("profiles/../profiles/work")), &base)
            .into_iter()
            .collect();
        let config = &output[OsStr::new("CLAUDE_CONFIG_DIR")];
        assert!(Path::new(config).is_absolute());
        assert_eq!(
            config,
            &output[OsStr::new("CLAUDE_SECURESTORAGE_CONFIG_DIR")]
        );
        assert!(config.to_string_lossy().ends_with("/profiles/work"));
        assert!(
            keys.into_iter()
                .all(|key| !output.contains_key(OsStr::new(key)))
        );
        for (key, value) in [
            ("PATH", "/usr/bin"),
            ("TERM", "xterm"),
            ("GITHUB_TOKEN", "keep"),
            ("ANTHROPIC_MODEL", "sonnet"),
        ] {
            assert_eq!(output[OsStr::new(key)], value);
        }
    }

    #[test]
    fn profile_isolation_and_info_environment() {
        let base = entries(&[
            ("CLAUDE_CONFIG_DIR", "/hostile"),
            ("CLAUDE_SECURESTORAGE_CONFIG_DIR", ""),
            ("claude_config_dir", "/hostile"),
        ]);
        assert!(env(None, &base).is_empty());
        assert!(env(Some(Path::new("")), &base).is_empty());
        let first = env(Some(Path::new("/profiles/work")), &base);
        let second = env(Some(Path::new("/profiles/personal")), &base);
        assert!(first.iter().all(|(_, value)| value == "/profiles/work"));
        assert!(
            second
                .iter()
                .all(|(_, value)| value == "/profiles/personal")
        );
        assert_ne!(first, second);
    }

    #[test]
    fn probe_env_keeps_user_and_only_go_allowlist() {
        let base = entries(&[
            ("HOME", "/profiles/home"),
            ("USER", "fixture"),
            ("PATH", "/bin"),
            ("LANG", "C"),
            ("LC_ALL", "C"),
            ("TMPDIR", "/tmp"),
            ("ANTHROPIC_API_KEY", "fixture"),
            ("UNRELATED_VAR", "fixture"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ]);
        let out: BTreeMap<_, _> = probe_env_from(Some(Path::new("/profiles/work")), &base)
            .into_iter()
            .collect();
        assert_eq!(out[OsStr::new("USER")], "fixture");
        assert_eq!(out.len(), 13);
        assert!(
            out.keys()
                .all(|key| key != "UNRELATED_VAR" && key != "ANTHROPIC_API_KEY")
        );
    }
}
