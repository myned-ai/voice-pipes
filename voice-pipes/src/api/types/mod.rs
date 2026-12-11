//! Shared types for the HTTP API layer.
//!
//! Three kinds, one file each: [`wire`] is what crosses the network,
//! [`config`] is what the orchestrator and worker read at startup, and
//! [`state`] is what they hold while running. Everything is re-exported
//! here, so `api::types::X` names any of them.

mod config;
mod state;
mod wire;

pub use config::*;
pub use state::*;
pub use wire::*;

#[cfg(test)]
#[path = "tests/types.rs"]
mod tests;
