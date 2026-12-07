use std::time::SystemTime;

use codator_core::account::{Account, Provider};
use codator_core::quota::ModelFamily;
use codator_core::state::StateV2;
use codator_core::status::ProbeOutcome;
use codator_core::store::Store;
use rustix::fs::OFlags;
use serde::Deserialize;

use crate::probe_state::{FRESHNESS, Outcome, ProbeState, Stamp, auth_denied, fresh};
use crate::setup::{Identity, identity, native_dir};
use crate::status::details;
use crate::usage::{SnapshotWindow, SnapshotWindowKind, Usage};

#[derive(Deserialize)]
struct Imported {
    row: Row,
    fresh_until: Stamp,
}

#[derive(Deserialize)]
struct Row {
    provider: String,
    identity: IdentityKey,
    observed_at: Stamp,
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct IdentityKey {
    email: String,
    org_uuid: String,
}

#[derive(Deserialize)]
struct Window {
    kind: SnapshotWindowKind,
    used_percent: f64,
    resets_at: Option<Stamp>,
}

/// Read a complete, verified local observation without probing Claude or changing state.
pub fn snapshot_windows(
    file: &StateV2,
    now: SystemTime,
) -> Option<(SystemTime, Vec<SnapshotWindow>)> {
    let probe = ProbeState::from_file(file, now).ok()?;
    let observed = probe.observed_at?.0;
    // A retained observation may belong to a previous identity until the profile confirms
    // the current one; never export it under the current identity.
    if probe.outcome != Outcome::Usable
        || !probe.subscription
        || probe.direct.identity_unconfirmed
        || !fresh(observed, now)
    {
        return None;
    }
    let usage: Usage = serde_json::from_value(probe.snapshot?).ok()?;
    Some((observed, usage.snapshot_windows(now)?))
}

/// Validate the same complete window coverage used by the provider's cache read.
pub fn snapshot_windows_usable(windows: Vec<SnapshotWindow>, observed: SystemTime) -> bool {
    Usage::from_snapshot(windows, observed).is_some()
}

pub(crate) fn cached(
    store: &Store,
    account: &Account,
    file: &StateV2,
    probe: &ProbeState,
    now: SystemTime,
    model: Option<ModelFamily>,
) -> Option<ProbeOutcome> {
    let raw = file.extra.get("imported_snapshot")?;
    if auth_denied(file)
        || probe.outcome == Outcome::Auth
        || probe.direct.verify_after_rotation
        || probe.direct.identity_unconfirmed
        || (file.probe.is_some()
            && probe.outcome == Outcome::Reserved
            && now < probe.next_probe_at.0)
    {
        return None;
    }
    let imported: Imported = serde_json::from_value(raw.clone()).ok()?;
    let row = imported.row;
    let observed = row.observed_at.0;
    if row.provider != Provider::Claude.as_str()
        || now < observed
        || probe.observed_at.is_some_and(|local| local.0 >= observed)
    {
        return None;
    }
    let earliest_reset = row
        .windows
        .iter()
        .filter_map(|window| window.resets_at.map(|reset| reset.0))
        .min();
    let mut until = imported.fresh_until.0.min(observed + FRESHNESS);
    if let Some(reset) = earliest_reset {
        until = until.min(reset);
    }
    if now >= until {
        return None;
    }
    let Identity { email, org_uuid } = identity(store, account);
    if email.as_deref() != Some(&row.identity.email)
        || org_uuid.as_deref() != Some(&row.identity.org_uuid)
    {
        return None;
    }
    native_dir(store, account)
        .ok()?
        .open_private_file(".credentials.json", OFlags::RDONLY, 0o600)
        .ok()?;
    let windows = row
        .windows
        .into_iter()
        .map(|window| SnapshotWindow {
            kind: window.kind,
            used_percent: window.used_percent,
            resets_at: window.resets_at.map(|reset| reset.0),
        })
        .collect();
    let usage = Usage::from_snapshot(windows, observed)?;

    // Project the imported metrics as a cache hit, retaining local denials and auth metadata.
    let cached = probe.with_imported(usage, row.observed_at, Stamp(until));
    let quota = cached.quota(now, model);
    let mut details = details(&cached, now, model);
    details.auth_status = file.auth.as_ref().map(|auth| auth.status);
    if let Some(retry) = probe.direct.not_before(now) {
        details.next_probe_at = Some(retry.max(until));
    }
    Some(ProbeOutcome {
        quota,
        details,
        ..ProbeOutcome::default()
    })
}
