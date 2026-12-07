//! Probe failure classes (provider contract v2 §5). Raw provider bodies never reach these types.

use std::fmt;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProbeFailureKind {
    /// Transport, DNS, timeout or native process failure.
    Transport,
    /// 429 or native equivalent.
    RateLimit,
    /// Malformed response or unrecognized native error.
    Malformed,
    /// Auth rejection on the usage call.
    Auth,
}

impl ProbeFailureKind {
    /// The Go `probeFailure.Kind` string, used in reasons and state.
    pub fn as_str(self) -> &'static str {
        match self {
            ProbeFailureKind::Transport => "transport",
            ProbeFailureKind::RateLimit => "rate_limit",
            ProbeFailureKind::Malformed => "malformed",
            ProbeFailureKind::Auth => "auth",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeFailure {
    pub kind: ProbeFailureKind,
    /// A provider-supplied retry deadline, already validated and bounded (§5 "429 wait").
    pub retry_at: Option<SystemTime>,
}

impl ProbeFailure {
    pub fn new(kind: ProbeFailureKind) -> Self {
        ProbeFailure {
            kind,
            retry_at: None,
        }
    }
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "usage probe failed: {}", self.kind.as_str())
    }
}

impl std::error::Error for ProbeFailure {}
