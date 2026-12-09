//! The TokenMeter service: gateway, client tracking and the live policy.
//!
//! The binary in `main.rs` loads configuration, keeps the policy current with
//! [`active_policy::watch`] and runs [`gateway::serve`].

pub mod active_policy;
mod clients;
pub mod gateway;

pub use active_policy::ActivePolicy;
pub use clients::ClientRegistry;
