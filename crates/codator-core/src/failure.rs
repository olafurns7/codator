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

/// Inspect only recognized native error fields and discard the body.
pub fn classify_native_error(raw: &serde_json::Value, now: SystemTime) -> ProbeFailure {
    use serde_json::Value;
    use std::time::Duration;

    fn code(value: &str) -> Option<ProbeFailureKind> {
        use ProbeFailureKind::*;
        match value.trim().to_ascii_lowercase().as_str() {
            "401"
            | "403"
            | "authentication_error"
            | "unauthorized"
            | "invalid_grant"
            | "token_expired"
            | "refresh_token_reused"
            | "invalid_token"
            | "invalid_api_key" => Some(Auth),
            "429" | "rate_limit_error" | "rate_limit_exceeded" | "too_many_requests" => {
                Some(RateLimit)
            }
            "enotfound" | "econnreset" | "econnrefused" | "etimedout" | "eai_again"
            | "network_error" | "timeout" => Some(Transport),
            _ if value
                .parse::<u16>()
                .is_ok_and(|status| (500..600).contains(&status)) =>
            {
                Some(Transport)
            }
            _ => None,
        }
    }

    fn message(value: &str) -> Option<ProbeFailureKind> {
        use std::sync::LazyLock;
        static HTTP: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                r"^(?:usage api error:|http(?: error)?[: ]+)\s*(401|403|429|5[0-9]{2})(?:$|[ :])",
            )
            .unwrap()
        });
        static TRANSPORT: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"^(?:fetch failed|network error|connection error|request timed out|timed out|timeout|enotfound|econnreset|econnrefused|etimedout|eai_again)(?:$|[ :;])").unwrap()
        });
        let value = value.trim().to_ascii_lowercase();
        if let Some(captures) = HTTP.captures(&value) {
            return code(&captures[1]);
        }
        if value.parse::<i64>().is_err()
            && let Some(kind) = code(&value)
        {
            return Some(kind);
        }
        let prefix = value
            .split_once(':')
            .map_or(value.as_str(), |(prefix, _)| prefix);
        match prefix {
            "token expired"
            | "login expired"
            | "not logged in"
            | "please log in"
            | "please login"
            | "authentication failed"
            | "invalid access token"
            | "invalid authentication"
            | "refresh token has expired"
            | "invalid token" => Some(ProbeFailureKind::Auth),
            "rate limit exceeded" | "rate limited" => Some(ProbeFailureKind::RateLimit),
            _ => {
                let text = value
                    .strip_prefix("usage api error:")
                    .map_or(value.as_str(), str::trim);
                TRANSPORT
                    .is_match(text)
                    .then_some(ProbeFailureKind::Transport)
            }
        }
    }

    fn priority(kind: ProbeFailureKind) -> u8 {
        match kind {
            ProbeFailureKind::Auth => 3,
            ProbeFailureKind::RateLimit => 2,
            ProbeFailureKind::Transport => 1,
            ProbeFailureKind::Malformed => 0,
        }
    }

    fn record(kind: &mut ProbeFailureKind, observed: Option<ProbeFailureKind>) {
        if let Some(observed) = observed
            && priority(observed) > priority(*kind)
        {
            *kind = observed;
        }
    }

    const RETRY_PADDING: Duration = Duration::from_secs(900);

    fn retry_after(value: &Value, now: SystemTime) -> Option<Duration> {
        const YEAR: Duration = Duration::from_secs(365 * 24 * 60 * 60);
        let seconds = value.as_f64().or_else(|| value.as_str()?.parse().ok());
        if let Some(seconds) = seconds {
            if seconds == 0.0 {
                return Some(Duration::from_secs(300));
            }
            return (0.0..=YEAR.as_secs_f64())
                .contains(&seconds)
                .then(|| Duration::from_secs_f64(seconds) + RETRY_PADDING);
        }
        let delay = httpdate::parse_http_date(value.as_str()?)
            .ok()?
            .duration_since(now)
            .ok()?;
        (!delay.is_zero() && delay <= YEAR).then(|| delay + RETRY_PADDING)
    }

    fn inspect(
        raw: &Value,
        now: SystemTime,
        explicit: &mut ProbeFailureKind,
        diagnostic: &mut ProbeFailureKind,
        retry: &mut Option<Duration>,
    ) {
        match raw {
            Value::String(text) => record(diagnostic, message(text)),
            Value::Object(fields) => {
                for (key, value) in fields {
                    match key.to_ascii_lowercase().as_str() {
                        "error" | "data" => inspect(value, now, explicit, diagnostic, retry),
                        "code" | "type" | "status" | "statuscode" | "status_code"
                        | "http_status" | "httpstatuscode" | "http_status_code" => {
                            let kind = match value {
                                Value::Number(number) => {
                                    number.as_f64().and_then(|x| code(&x.to_string()))
                                }
                                Value::String(text) => code(text),
                                _ => None,
                            };
                            record(explicit, kind);
                        }
                        "message" => record(diagnostic, value.as_str().and_then(message)),
                        "headers" => {
                            if let Some(headers) = value.as_object() {
                                for (header, value) in headers {
                                    if header.eq_ignore_ascii_case("retry-after") {
                                        *retry = (*retry).max(retry_after(value, now));
                                    }
                                }
                            }
                        }
                        "retry-after" | "retry_after" | "retryafter" => {
                            *retry = (*retry).max(retry_after(value, now));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let mut explicit = ProbeFailureKind::Malformed;
    let mut diagnostic = ProbeFailureKind::Malformed;
    let mut retry = None;
    inspect(raw, now, &mut explicit, &mut diagnostic, &mut retry);
    let kind = if explicit == ProbeFailureKind::Malformed {
        diagnostic
    } else {
        explicit
    };
    let retry_at = if kind == ProbeFailureKind::RateLimit {
        now.checked_add(retry.unwrap_or(RETRY_PADDING))
    } else {
        None
    };
    ProbeFailure { kind, retry_at }
}

pub fn probe_failure_reason(account: &crate::account::Account, kind: ProbeFailureKind) -> String {
    let provider = account.provider;
    match kind {
        ProbeFailureKind::Auth => format!(
            "{provider} login expired or invalid; run: codator login {provider} {}",
            account.name,
        ),
        ProbeFailureKind::RateLimit => format!("{provider} usage probe was rate limited"),
        ProbeFailureKind::Malformed => format!(
            "{provider} usage response is malformed; run: codator status --refresh {provider}",
        ),
        ProbeFailureKind::Transport => format!(
            "{provider} usage probe transport/network/timeout failure; check connectivity and run: codator status --refresh {provider}",
        ),
    }
}
