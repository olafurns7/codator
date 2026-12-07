//! Phase 2 (`codatord`) Claude provider API: direct usage observation and the single-writer
//! OAuth refresh (contract §5 Phase 2, §6). Signatures are the frozen Phase 2 seam
//! (`phase2-seams.md`); the bodies in this lead stub fail closed until W5 replaces them.

use std::ffi::OsString;
use std::path::Path;
use std::time::{Instant, SystemTime};

use codator_core::account::Account;
use codator_core::cancel::Cancel;
use codator_core::quota::ModelFamily;
use codator_core::state::StateIo;
use codator_core::status::ProbeOutcome;
use codator_core::store::Store;

/// Token, usage and profile endpoints. Release builds only ever use [`Endpoints::production`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub usage: String,
    pub profile: String,
    pub token: String,
}

impl Endpoints {
    pub fn production() -> Self {
        Endpoints {
            usage: "https://api.anthropic.com/api/oauth/usage".into(),
            profile: "https://api.anthropic.com/api/oauth/profile".into(),
            token: "https://platform.claude.com/v1/oauth/token".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// The request certainly did not reach the server.
    BeforeSend,
    /// The request may have reached the server; the response was lost.
    LostAfterSend,
    Timeout,
    Cancelled,
}

pub trait Http: Send + Sync {
    fn get(
        &self,
        url: &str,
        bearer: &str,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError>;
    fn post_form_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError>;
}

/// Real HTTP client (W5: ureq + rustls/ring, 1 MiB response cap).
#[derive(Clone, Copy, Debug, Default)]
pub struct UreqHttp;

impl Http for UreqHttp {
    fn get(
        &self,
        _url: &str,
        _bearer: &str,
        _deadline: Instant,
        _cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError> {
        Err(HttpError::BeforeSend)
    }

    fn post_form_json(
        &self,
        _url: &str,
        _body: &serde_json::Value,
        _deadline: Instant,
        _cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError> {
        Err(HttpError::BeforeSend)
    }
}

/// Per-account daemon policy from `<store>/codatord.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    pub refresh_enabled: bool,
}

/// Caller holds the account `.lock`. Direct usage observation; on a usage 401 with refresh enabled
/// and no spent-generation guard, runs the §6 refresh and retries the usage GET once. No native
/// fallback: equivalent to [`observe_with_native`] with `native = None`.
#[allow(clippy::too_many_arguments)]
pub fn observe(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    model: Option<ModelFamily>,
    force: bool,
    policy: &Policy,
    http: &dyn Http,
    ep: &Endpoints,
    now: SystemTime,
    cancel: &Cancel,
) -> ProbeOutcome {
    observe_with_native(
        store,
        state,
        account,
        model,
        force,
        policy,
        http,
        ep,
        now,
        cancel,
        None,
        &[],
    )
}

/// [`observe`] plus the §5 native fallback probe, using the native `claude` path and base
/// environment the CLI resolved in the caller's process (`codatord` never searches its own `PATH`).
/// The fallback runs only when `native` is `Some`, refresh is enabled for the account and no
/// spent-generation guard applies.
#[allow(clippy::too_many_arguments)]
pub fn observe_with_native(
    _store: &Store,
    _state: &dyn StateIo,
    _account: &Account,
    _model: Option<ModelFamily>,
    _force: bool,
    _policy: &Policy,
    _http: &dyn Http,
    _ep: &Endpoints,
    _now: SystemTime,
    _cancel: &Cancel,
    _native: Option<&Path>,
    _base: &[(OsString, OsString)],
) -> ProbeOutcome {
    ProbeOutcome {
        failed: true,
        ..ProbeOutcome::default()
    }
}

/// Caller holds the account `.lock`. Proactive pre-launch refresh check (§6.1).
#[allow(clippy::too_many_arguments)]
pub fn prepare_launch(
    _store: &Store,
    _state: &dyn StateIo,
    _account: &Account,
    _policy: &Policy,
    _http: &dyn Http,
    _ep: &Endpoints,
    _now: SystemTime,
    _cancel: &Cancel,
) -> Result<(), String> {
    Ok(())
}

/// Caller holds the account `.lock`. Startup reconciliation of `pending_refresh_fp` and
/// `.unclaimed-<uuid>.json` stashes (§6.4, §6.6).
pub fn recover(
    _store: &Store,
    _state: &dyn StateIo,
    _account: &Account,
    _now: SystemTime,
) -> Result<(), String> {
    Ok(())
}
