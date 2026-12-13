//! The TokenMeter service: gateway, Kerberos authentication and the live policy.
//!
//! The binary in `main.rs` loads configuration, keeps the policy current with
//! [`active_policy::watch`] and runs [`kerberos::serve`].

pub mod active_policy;
mod gateway;
pub mod kerberos;
mod tls_channel_binding;

pub use active_policy::ActivePolicy;
