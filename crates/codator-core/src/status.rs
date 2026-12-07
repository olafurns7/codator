//! `status --json` schema 2 (provider contract v2 §8) and the per-account probe result
//! both providers return to the CLI.

use std::time::SystemTime;

use serde::Serialize;

use crate::quota::{ModelFamily, Quota};
use crate::state::AuthStatus;

pub const STATUS_SCHEMA_VERSION: u32 = 2;

/// RFC 3339 UTC with whole seconds, e.g. `2026-12-07T11:25:00Z`.
pub type Timestamp = String;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StatusReport {
    pub schema_version: u32,
    pub generated_at: Timestamp,
    pub evaluated_model: Option<&'static str>,
    pub providers: Vec<StatusProvider>,
    pub accounts: Vec<StatusAccount>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StatusProvider {
    pub provider: &'static str,
    /// `ok`, `no_accounts` or `unavailable`.
    pub status: &'static str,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StatusAccount {
    pub provider: &'static str,
    pub account: String,
    pub email: Option<String>,
    pub org_uuid: Option<String>,
    /// `available`, `exhausted`, `ineligible`, `unknown` or `busy`.
    pub state: &'static str,
    pub launchable: bool,
    pub evaluated_model: Option<&'static str>,
    pub headroom_percent: Option<f64>,
    pub reason: Option<String>,
    pub available_at: Option<Timestamp>,
    pub observed_at: Option<Timestamp>,
    pub next_probe_at: Option<Timestamp>,
    pub login_expires_at: Option<Timestamp>,
    /// `ok`, `auth_expired`, `auth_dead`, `fate_unknown` or `unknown`.
    pub auth_status: &'static str,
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

#[derive(Clone, Debug, PartialEq, Serialize)]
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

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StatusKnownExhausted {
    pub scope: String,
    pub until: Timestamp,
    pub observed_at: Timestamp,

    #[serde(skip)]
    pub until_for_state: Option<SystemTime>,
    #[serde(skip)]
    pub claude_scope: String,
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
