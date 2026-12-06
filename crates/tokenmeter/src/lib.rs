//! The TokenMeter service: gateway and client tracking.
//!
//! The binary in `main.rs` loads configuration and runs [`gateway::serve`].

mod clients;
pub mod gateway;

pub use clients::ClientRegistry;
