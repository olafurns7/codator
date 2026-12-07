//! Shared Codator types and the store (provider contract v2).
//!
//! `account`, `quota`, `failure` and `state` are the frozen seam the provider
//! crates build against. Change them only through the campaign lead.
//! `store`, `lock`, `env`, `native` and `exec` belong to the core/CLI worker.

pub mod account;
pub mod failure;
pub mod quota;
pub mod state;
