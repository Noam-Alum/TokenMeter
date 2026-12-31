//! Configuration loading for TokenMeter.
//!
//! Two inputs are loaded and fully validated before use:
//!
//! - [`Settings`]: the global `config.toml` (HTTPS, authentication, vLLM,
//!   throughput probe, and where the group policy lives).
//! - [`Policy`]: the `groups/` directory tree (spec section 2), one
//!   subdirectory per group.
//!
//! Loading never returns a partially valid value: either everything passes
//! validation or an error naming the offending file is returned.

mod auth;
mod http_url;
mod non_empty;
mod percent;
mod policy;
mod settings;

pub use auth::{AuthSettings, KerberosSettings, ProviderSettings};
pub use http_url::HttpUrl;
pub use non_empty::NonEmptyString;
pub use percent::Percent;
pub use policy::{Group, Member, Policy, PolicyError};
pub use settings::{
    GroupsSettings, ProbeSettings, ServerSettings, Settings, SettingsError, TextPosition,
    TlsSettings, VllmSettings,
};
