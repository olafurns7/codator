//! Providers, account labels and the resolved account paths.

use std::fmt;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Provider {
    Codex,
    Claude,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Codex, Provider::Claude];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Codex => "codex",
            Provider::Claude => "claude",
        }
    }

    pub fn parse(value: &str) -> Option<Provider> {
        match value {
            "codex" => Some(Provider::Codex),
            "claude" => Some(Provider::Claude),
            _ => None,
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `state.go:validLabel`: 1–48 ASCII bytes, alphanumeric first, then alphanumeric, `_` or `-`.
pub fn valid_label(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// An enrolled account. `account_dir` is `<store>/<provider>/<name>`; `native_dir` is its `native/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub provider: Provider,
    pub name: String,
    pub account_dir: PathBuf,
    pub native_dir: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        for ok in ["a", "A1", "work_2", "x-y", &"a".repeat(48)] {
            assert!(valid_label(ok), "{ok}");
        }
        for bad in ["", "-a", "_a", "a.b", "a/b", "é", &"a".repeat(49)] {
            assert!(!valid_label(bad), "{bad}");
        }
    }
}
