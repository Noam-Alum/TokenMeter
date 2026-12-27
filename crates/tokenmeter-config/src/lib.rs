//! Configuration loading for TokenMeter.
//!
//! Two inputs are loaded and fully validated before use:
//!
//! - [`Settings`]: the global `config.toml` (listen address, LDAP, vLLM,
//!   benchmark, scheduler limits, and where the group policy lives).
//! - [`Policy`]: the `groups/` directory tree (spec section 2), one
//!   subdirectory per group.
//!
//! Loading never returns a partially valid value: either everything passes
//! validation or an error naming the offending file is returned.

mod http_url;
mod non_empty;
mod percent;
mod policy;
mod settings;

pub use http_url::HttpUrl;
pub use non_empty::NonEmptyString;
pub use percent::Percent;
pub use policy::{Group, Member, Policy, PolicyError};
pub use settings::{
    GroupsSettings, LdapSettings, ProbeSettings, SchedulerSettings, ServerSettings, Settings,
    SettingsError, TextPosition, VllmSettings,
};
