//! Environment filtering shared by provider commands.

use std::collections::BTreeMap;
use std::ffi::OsString;

pub fn build_env(
    base: &[(OsString, OsString)],
    deny: &[&str],
    overrides: &[(OsString, OsString)],
) -> Vec<(OsString, OsString)> {
    let mut values = BTreeMap::new();
    for (key, value) in base {
        if !key.is_empty() && !deny.iter().any(|blocked| key == blocked) {
            values.insert(key.clone(), value.clone());
        }
    }
    values.extend(overrides.iter().cloned());
    values.into_iter().collect()
}

pub fn current_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_auth_and_forces_profile() {
        let pair = |key: &str, value: &str| (OsString::from(key), OsString::from(value));
        let base = [
            pair("PATH", "/bin"),
            pair("TOKEN", "secret"),
            pair("CODEX_HOME", "/wrong"),
            pair("", "empty key"),
            pair("EMPTY", ""),
        ];
        assert_eq!(
            build_env(&base, &["TOKEN"], &[pair("CODEX_HOME", "/profile")]),
            [
                pair("CODEX_HOME", "/profile"),
                pair("EMPTY", ""),
                pair("PATH", "/bin")
            ],
        );
    }
}
