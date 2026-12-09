//! `status --json` schema 2 (provider contract v2 §8) and the per-account probe result
//! both providers return to the CLI.

use std::time::SystemTime;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::agy::AgyCheck;
use crate::quota::{ModelFamily, Quota};
use crate::state::AuthStatus;

pub const STATUS_SCHEMA_VERSION: u32 = 2;

/// RFC 3339 UTC with whole seconds, e.g. `2026-12-07T11:25:00Z`.
pub type Timestamp = String;

/// A value from one of the closed string sets of §8. An alias (not the reference type written out) so
/// serde's derive does not treat these fields as borrowed from the input when decoding.
pub type Label = &'static str;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusReport {
    pub schema_version: u32,
    pub generated_at: Timestamp,
    #[serde(deserialize_with = "de_model")]
    pub evaluated_model: Option<Label>,
    pub providers: Vec<StatusProvider>,
    pub accounts: Vec<StatusAccount>,
    /// Diagnostic classes of the agy read, only in `status --json agy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_check: Option<AgyCheck>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusProvider {
    #[serde(deserialize_with = "de_provider")]
    pub provider: Label,
    /// `ok`, `no_accounts` or `unavailable`.
    #[serde(deserialize_with = "de_provider_status")]
    pub status: Label,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusAccount {
    #[serde(deserialize_with = "de_provider")]
    pub provider: Label,
    pub account: String,
    pub email: Option<String>,
    pub org_uuid: Option<String>,
    /// `available`, `exhausted`, `ineligible`, `unknown` or `busy`.
    #[serde(deserialize_with = "de_account_state")]
    pub state: Label,
    pub launchable: bool,
    #[serde(deserialize_with = "de_model")]
    pub evaluated_model: Option<Label>,
    pub headroom_percent: Option<f64>,
    pub reason: Option<String>,
    pub available_at: Option<Timestamp>,
    pub observed_at: Option<Timestamp>,
    pub next_probe_at: Option<Timestamp>,
    pub login_expires_at: Option<Timestamp>,
    /// `ok`, `auth_expired`, `auth_dead`, `fate_unknown` or `unknown`.
    #[serde(deserialize_with = "de_auth_status")]
    pub auth_status: Label,
    pub reset_credits: u32,
    pub credits_balance: Option<String>,
    pub on_credits: bool,
    pub windows: Vec<StatusWindow>,
    pub last_good_windows: Vec<StatusWindow>,
    pub known_exhausted: Vec<StatusKnownExhausted>,

    /// Why Claude usage could not be shown (table view only).
    #[serde(skip)]
    pub unavailable: Option<String>,
    /// Claude selection rank for the table/watch estimate.
    #[serde(skip)]
    pub claude_headroom: Option<[f64; 3]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusWindow {
    pub label: String,
    pub used_percent: Option<f64>,
    pub remaining_percent: Option<f64>,
    pub exhausted: bool,
    pub resets_at: Option<Timestamp>,
    pub unavailable: Option<String>,
    /// Always true inside `last_good_windows`, false elsewhere.
    pub stale_display: bool,

    /// Exact reset for state computation (not truncated to seconds).
    #[serde(skip)]
    pub reset_for_state: Option<SystemTime>,
    /// Claude model scope label; empty means all models.
    #[serde(skip)]
    pub claude_scope: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusKnownExhausted {
    pub scope: String,
    pub until: Timestamp,
    pub observed_at: Timestamp,

    #[serde(skip)]
    pub until_for_state: Option<SystemTime>,
    #[serde(skip)]
    pub claude_scope: String,
}

// Decoding maps the closed string sets of §8 back to their static values and rejects anything
// else. Fields marked `#[serde(skip)]` are table-only and decode to their defaults.
const PROVIDERS: &[&str] = &["codex", "claude", "agy"];
const PROVIDER_STATUSES: &[&str] = &["ok", "no_accounts", "unavailable"];
const ACCOUNT_STATES: &[&str] = &["available", "exhausted", "ineligible", "unknown", "busy"];
const AUTH_STATUSES: &[&str] = &["ok", "auth_expired", "auth_dead", "fate_unknown", "unknown"];
const MODELS: &[&str] = &["opus", "sonnet", "haiku", "fable"];

fn known(value: &str, allowed: &'static [&'static str]) -> Option<&'static str> {
    allowed
        .iter()
        .copied()
        .find(|candidate| *candidate == value)
}

fn de_known<'de, D: Deserializer<'de>>(
    d: D,
    allowed: &'static [&'static str],
) -> Result<&'static str, D::Error> {
    let value = String::deserialize(d)?;
    known(&value, allowed).ok_or_else(|| D::Error::custom(format!("unknown value {value:?}")))
}

fn de_provider<'de, D: Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    de_known(d, PROVIDERS)
}

fn de_provider_status<'de, D: Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    de_known(d, PROVIDER_STATUSES)
}

fn de_account_state<'de, D: Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    de_known(d, ACCOUNT_STATES)
}

fn de_auth_status<'de, D: Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    de_known(d, AUTH_STATUSES)
}

fn de_model<'de, D: Deserializer<'de>>(d: D) -> Result<Option<&'static str>, D::Error> {
    match Option::<String>::deserialize(d)? {
        None => Ok(None),
        Some(value) => known(&value, MODELS)
            .map(Some)
            .ok_or_else(|| D::Error::custom(format!("unknown model {value:?}"))),
    }
}

/// Provider-specific status detail for one probed account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountDetails {
    pub windows: Vec<StatusWindow>,
    pub last_good_windows: Vec<StatusWindow>,
    pub known_exhausted: Vec<StatusKnownExhausted>,
    pub observed_at: Option<SystemTime>,
    pub next_probe_at: Option<SystemTime>,
    /// `None` when the probe never reached an auth decision.
    pub auth_status: Option<AuthStatus>,
    /// Why usage cannot be shown; `None` when `windows` hold it.
    pub unavailable: Option<String>,
    /// The model `quota` was evaluated for (Claude only).
    pub model: Option<ModelFamily>,
}

/// What `probe` returns. `failed` mirrors Go's non-nil `probeErr`; `cancelled` means the
/// signal scope fired and the caller must stop without launching.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProbeOutcome {
    pub quota: Quota,
    pub failed: bool,
    pub cancelled: bool,
    pub details: AccountDetails,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> StatusAccount {
        StatusAccount {
            provider: "claude",
            account: "work".into(),
            email: None,
            org_uuid: None,
            state: "available",
            launchable: true,
            evaluated_model: Some("fable"),
            headroom_percent: Some(40.0),
            reason: None,
            available_at: None,
            observed_at: Some("2026-12-07T11:25:00Z".into()),
            next_probe_at: None,
            login_expires_at: None,
            auth_status: "fate_unknown",
            reset_credits: 0,
            credits_balance: None,
            on_credits: false,
            windows: vec![StatusWindow {
                label: "Weekly".into(),
                used_percent: Some(60.0),
                remaining_percent: Some(40.0),
                exhausted: false,
                resets_at: None,
                unavailable: None,
                stale_display: false,
                reset_for_state: None,
                claude_scope: String::new(),
            }],
            last_good_windows: vec![],
            known_exhausted: vec![],
            unavailable: None,
            claude_headroom: None,
        }
    }

    #[test]
    fn report_round_trips_on_the_wire_shape() {
        let report = StatusReport {
            schema_version: STATUS_SCHEMA_VERSION,
            generated_at: "2026-12-07T11:25:00Z".into(),
            evaluated_model: Some("fable"),
            providers: vec![StatusProvider {
                provider: "claude",
                status: "ok",
                error: None,
            }],
            accounts: vec![account()],
            agy_check: None,
        };
        let wire = serde_json::to_string(&report).unwrap();
        assert!(!wire.contains("agy_check"));
        let back: StatusReport = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, report);
        assert_eq!(serde_json::to_string(&back).unwrap(), wire);
    }

    #[test]
    fn unknown_static_values_are_rejected() {
        let mut value = serde_json::to_value(account()).unwrap();
        value["state"] = "launching".into();
        assert!(serde_json::from_value::<StatusAccount>(value).is_err());
        let mut value = serde_json::to_value(account()).unwrap();
        value["evaluated_model"] = "gpt".into();
        assert!(serde_json::from_value::<StatusAccount>(value).is_err());
        let mut value = serde_json::to_value(account()).unwrap();
        value["provider"] = "agy".into();
        assert_eq!(
            serde_json::from_value::<StatusAccount>(value)
                .unwrap()
                .provider,
            "agy"
        );
    }
}
