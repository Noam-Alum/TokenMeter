//! The TokenMeter service: gateway, authentication middleware and live policy.
//!
//! The binary in `main.rs` loads configuration, keeps the policy current with
//! [`active_policy::watch`] and runs [`gateway::serve`].

pub mod active_policy;
mod auth;
pub mod gateway;
mod tls_channel_binding;

pub use active_policy::ActivePolicy;
