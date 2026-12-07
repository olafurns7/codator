//! Claude native usage, model selection, and setup recovery for Codator Phase 1.

mod environment;
mod model;
mod native;
mod probe_state;
mod setup;
mod snapshot;
mod status;
mod timestamp;
mod usage;
pub mod v2;

pub use environment::env;
pub use model::{launch_model, runtime_default};
pub use setup::{Identity, identity, login_expiry, login_expiry_text, recover_setup};
pub use snapshot::{snapshot_windows, snapshot_windows_usable};
pub use usage::{SnapshotWindow, SnapshotWindowKind};

use std::time::SystemTime;

use codator_core::account::{Account, Provider};
use codator_core::cancel::Cancel;
use codator_core::failure::{ProbeFailure, ProbeFailureKind};
use codator_core::process::find_native;
use codator_core::quota::ModelFamily;
use codator_core::state::StateIo;
use codator_core::status::ProbeOutcome;
use codator_core::store::Store;

/// The caller holds the account lock through state reservation and probe completion.
pub fn probe(
    store: &Store,
    state: &dyn StateIo,
    account: &Account,
    model: Option<ModelFamily>,
    force: bool,
    cancel: &Cancel,
) -> ProbeOutcome {
    if account.provider != Provider::Claude || !account.native_dir.is_absolute() {
        return probe_state::local_error(
            "Claude account profile is unavailable",
            "Claude account profile is unavailable",
            model,
        );
    }
    probe_state::run(
        Some(store),
        state,
        account,
        model,
        force,
        cancel,
        SystemTime::now,
        || {
            let transport = |_| ProbeFailure::new(ProbeFailureKind::Transport);
            let profile = store.native_dir(account).map_err(transport)?;
            if profile.path() != account.native_dir {
                return Err(ProbeFailure::new(ProbeFailureKind::Transport).into());
            }
            let binary = find_native(Provider::Claude)
                .map_err(|_| ProbeFailure::new(ProbeFailureKind::Transport))?;
            native::probe_usage(&binary, profile.path(), cancel)
        },
    )
}

#[cfg(test)]
mod tests;
