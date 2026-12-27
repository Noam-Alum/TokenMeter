//! The TokenMeter service: gateway, scheduling and the live policy.
//!
//! The binary in `main.rs` loads configuration, keeps the policy current with
//! [`active_policy::watch`] and runs [`gateway::serve`].

pub mod active_policy;
pub mod benchmark;
mod clients;
mod events;
pub mod gateway;
pub mod identity;
mod report;
pub mod scheduler;
pub mod status;
pub mod vllm;

pub use active_policy::ActivePolicy;
pub use clients::ClientRegistry;
pub use gateway::{Gateway, GatewayConfig};
pub use identity::Identity;
pub use report::{log_policy_warnings, policy_report};
