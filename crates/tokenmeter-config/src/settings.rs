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
    /// Legacy directory settings accepted for compatibility with existing files.
    pub ldap: Option<LdapSettings>,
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
    /// Required Kerberos authentication over HTTPS. The service keytab is selected
    /// externally with `KRB5_KTNAME`; no credentials are stored in this config.
    pub kerberos: KerberosSettings,
}

/// `[server.kerberos]`: authentication requires both HTTPS credential paths.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct KerberosSettings {
    /// Full Kerberos principal, for example `HTTP/gateway.example.test@EXAMPLE.TEST`.
    pub service_principal: NonEmptyString,
    /// PEM certificate chain. Relative paths resolve against the config file.
    pub certificate: PathBuf,
    /// PEM private key. Relative paths resolve against the config file.
    pub private_key: PathBuf,
    /// Require clients to prove the Kerberos exchange is bound to the TLS certificate.
    #[serde(default)]
    pub require_channel_binding: bool,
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
    ///
    /// Displays on one line (`invalid <path>: line L, column C: <reason>`)
    /// so it stays readable in syslog files, which escape newlines.
    #[error("invalid {}: {}", path.display(), at(position.as_ref(), message))]
    Parse {
        /// The config file.
        path: PathBuf,
        /// Where in the file the problem starts, if known.
        position: Option<TextPosition>,
        /// What is wrong, naming the field where it applies.
        message: String,
    },
}

/// A 1-based line and column in a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextPosition {
    /// Line number, starting at 1.
    pub line: usize,
    /// Column number in characters, starting at 1.
    pub column: usize,
}

impl TextPosition {
    /// The position of byte `offset` in `text`.
    fn of(text: &str, offset: usize) -> Self {
        let before = text.get(..offset).unwrap_or(text);
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        Self {
            line: before.matches('\n').count() + 1,
            column: before[line_start..].chars().count() + 1,
        }
    }
}

fn at(position: Option<&TextPosition>, message: &str) -> String {
    match position {
        Some(TextPosition { line, column }) => format!("line {line}, column {column}: {message}"),
        None => message.to_owned(),
    }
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
        let mut settings: Self = toml::from_str(&text).map_err(|mut err| {
            let position = err.span().map(|span| TextPosition::of(&text, span.start));
            // Without the input, the toml crate's Display skips its multi-line
            // source excerpt and instead names the key ("in `probe.max_tokens`").
            err.set_input(None);
            let message = err
                .to_string()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            SettingsError::Parse {
                path: path.to_owned(),
                position,
                message,
            }
        })?;

        // The spec does not say what a relative groups path is relative to.
        // Resolve it against the config file's directory so the result does
        // not depend on the process working directory.
        if settings.groups.path.is_relative() {
            if let Some(base) = path.parent() {
                settings.groups.path = base.join(&settings.groups.path);
            }
        }
        if let Some(base) = path.parent() {
            let kerberos = &mut settings.server.kerberos;
            if kerberos.certificate.is_relative() {
                kerberos.certificate = base.join(&kerberos.certificate);
            }
            if kerberos.private_key.is_relative() {
                kerberos.private_key = base.join(&kerberos.private_key);
            }
        }
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_one_based_lines_and_character_columns() {
        let text = "a = 1\nbé = x\n";
        assert_eq!(
            TextPosition::of(text, 0),
            TextPosition { line: 1, column: 1 }
        );
        // Byte 12 is `x`: after "bé = " (5 characters, 6 bytes) on line 2.
        assert_eq!(
            TextPosition::of(text, 12),
            TextPosition { line: 2, column: 6 }
        );
    }
}
