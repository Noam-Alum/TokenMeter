//! The global `config.toml`.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};

use secrecy::SecretString;
use serde::Deserialize;

use crate::{HttpUrl, NonEmptyString};

/// Global TokenMeter settings from `config.toml`.
///
/// `Debug` output never contains the LDAP password or the vLLM token.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Settings {
    /// Where the gateway accepts agent requests.
    pub server: ServerSettings,
    /// Domain Controller connection.
    pub ldap: LdapSettings,
    /// vLLM endpoint.
    pub vllm: VllmSettings,
    /// Throughput measurement probe.
    pub probe: ProbeSettings,
    /// Location of the group policy.
    pub groups: GroupsSettings,
}

/// `[server]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ServerSettings {
    /// Address and port the gateway listens on.
    pub listen: SocketAddr,
}

/// `[ldap]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LdapSettings {
    /// Domain Controller host.
    pub host: NonEmptyString,
    /// Bind password; never logged.
    pub password: SecretString,
}

/// `[vllm]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct VllmSettings {
    /// Base URL of the vLLM endpoint, including scheme and port.
    pub host: HttpUrl,
    /// API token; never logged.
    pub token: SecretString,
}

/// `[probe]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ProbeSettings {
    /// Prompt sent to measure endpoint throughput.
    pub prompt: NonEmptyString,
    /// Tokens to generate per probe request.
    pub max_tokens: NonZeroU32,
    /// How long to measure, in seconds.
    pub measure_secs: NonZeroU64,
}

/// `[groups]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct GroupsSettings {
    /// The `groups/` directory. After [`Settings::load`] a relative path has
    /// been resolved against the directory containing `config.toml`.
    pub path: PathBuf,
}

/// Why `config.toml` was rejected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SettingsError {
    /// The file could not be read.
    #[error("cannot read {}: {source}", path.display())]
    Io {
        /// The config file.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// The file is malformed, has a missing, unknown or mistyped field, or
    /// a value out of range.
    #[error("invalid {}: {source}", path.display())]
    Parse {
        /// The config file.
        path: PathBuf,
        /// The parse error, including the field and position.
        source: toml::de::Error,
    },
}

impl Settings {
    /// Reads and validates `config.toml` at `path`.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] naming `path` when the file cannot be
    /// read, is not valid TOML, has unknown keys, misses a field, or has a
    /// value of the wrong type, an empty LDAP host or prompt, a vLLM host
    /// that is not an http(s) base URL, a zero
    /// `max_tokens` or `measure_secs`, or a `listen` that is not an
    /// `address:port`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, SettingsError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|source| SettingsError::Io {
            path: path.to_owned(),
            source,
        })?;
        let mut settings: Self = toml::from_str(&text).map_err(|source| SettingsError::Parse {
            path: path.to_owned(),
            source,
        })?;

        // The spec does not say what a relative groups path is relative to.
        // Resolve it against the config file's directory so the result does
        // not depend on the process working directory.
        if settings.groups.path.is_relative() {
            if let Some(base) = path.parent() {
                settings.groups.path = base.join(&settings.groups.path);
            }
        }
        Ok(settings)
    }
}
