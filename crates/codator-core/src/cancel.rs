//! Cooperative cancellation shared by probes and the CLI's signal scope.
//!
//! The CLI installs the SIGINT/SIGTERM/SIGHUP handler (`process.go:probeSignalScope`)
//! and cancels the token; probe loops poll [`Cancel::is_cancelled`] at least every 50 ms.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Cancel::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// The flag itself, for signal handlers that set it directly.
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0)
    }
}
