//! The global `config.toml`.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};

use secrecy::SecretString;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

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
    /// Capacity benchmark.
    pub probe: ProbeSettings,
    /// How many requests run at once, and how they take turns.
    pub scheduler: SchedulerSettings,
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
    /// Where operators read the live BAND data; not served when absent.
    /// Agents must not reach it, so it is separate from `listen`.
    pub status_listen: Option<SocketAddr>,
    /// The time to first token deadline (spec section 1.2), in seconds.
    #[serde(default = "defaults::first_token_secs")]
    pub first_token_secs: NonZeroU64,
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

/// `[probe]`: what `tokenmeter benchmark` sends to measure the server.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ProbeSettings {
    /// Text the benchmark requests are made of.
    pub prompt: NonEmptyString,
    /// Tokens to generate per benchmark request.
    pub max_tokens: NonZeroU32,
    /// How long to measure each number of running requests, in seconds.
    pub measure_secs: NonZeroU64,
    /// Prompt size of each benchmark request, in tokens: the prompt is
    /// repeated to reach it. Set it to the size real requests have, because
    /// both speed and memory depend on it. 0 sends the prompt once.
    #[serde(default)]
    pub context_tokens: u32,
}

/// `[scheduler]`
///
/// `max_active` and `min_active` depend on the server, so they have no
/// default. The timing values default to the ones the scheduler plan names.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SchedulerSettings {
    /// Most requests selected per decode step.
    pub max_active: NonZeroU32,
    /// Fewest requests a speed level may limit the server to.
    pub min_active: NonZeroU32,
    /// Unix socket the vLLM scheduler plugin connects to.
    #[serde(default = "defaults::socket")]
    pub socket: PathBuf,
    /// Table written by `tokenmeter benchmark` and loaded at startup.
    #[serde(default = "defaults::benchmark")]
    pub benchmark: PathBuf,
    /// How long the running limit stays low after the request that needed it
    /// has ended.
    #[serde(default = "defaults::limit_hold_secs")]
    pub limit_hold_secs: u64,
    /// How long a started request runs before it can be paused.
    #[serde(default = "defaults::start_protect_secs")]
    pub start_protect_secs: u64,
    /// First turn of a request brought back into memory.
    #[serde(default = "defaults::starved_turn_secs")]
    pub starved_turn_secs: u64,
    /// Factor on that turn each further time; at least 1.
    #[serde(
        default = "defaults::starved_turn_growth",
        deserialize_with = "one_or_more"
    )]
    pub starved_turn_growth: f64,
    /// Largest context served while memory is starved, in tokens. 0 switches
    /// the rule off.
    #[serde(default = "defaults::starved_context_tokens")]
    pub starved_context_tokens: u64,
    /// Word stems that must all appear in the last user message of a request
    /// for it to count as a compact request. Empty recognizes none.
    #[serde(default = "defaults::compact_stems")]
    pub compact_stems: Vec<NonEmptyString>,
    /// Output limit of a compact request above `starved_context_tokens`.
    #[serde(default = "defaults::compact_max_output_tokens")]
    pub compact_max_output_tokens: NonZeroU32,
    /// Longest single pause; the request then gets a turn.
    #[serde(default = "defaults::max_pause_secs")]
    pub max_pause_secs: NonZeroU64,
    /// How long requests without rules stay paused while the plugin has no
    /// connection to TokenMeter, before they are ended.
    #[serde(default = "defaults::reconnect_limit_secs")]
    pub reconnect_limit_secs: NonZeroU64,
}

/// A shrinking turn would never let a starved request finish.
fn one_or_more<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if value.is_finite() && value >= 1.0 {
        Ok(value)
    } else {
        Err(D::Error::custom(format!(
            "{value} is not a number of 1 or more"
        )))
    }
}

mod defaults {
    use std::num::{NonZeroU32, NonZeroU64};
    use std::path::PathBuf;

    use crate::NonEmptyString;

    const fn secs(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("not zero")
    }

    pub(super) fn first_token_secs() -> NonZeroU64 {
        const { secs(15 * 60) }
    }
    pub(super) fn socket() -> PathBuf {
        "/run/tokenmeter/scheduler.sock".into()
    }
    pub(super) fn benchmark() -> PathBuf {
        "/var/lib/tokenmeter/benchmark.toml".into()
    }
    pub(super) fn limit_hold_secs() -> u64 {
        5
    }
    pub(super) fn start_protect_secs() -> u64 {
        2
    }
    pub(super) fn starved_turn_secs() -> u64 {
        5
    }
    pub(super) fn starved_turn_growth() -> f64 {
        1.5
    }
    pub(super) fn starved_context_tokens() -> u64 {
        200_000
    }
    pub(super) fn compact_stems() -> Vec<NonEmptyString> {
        ["summar", "continu"]
            .into_iter()
            .filter_map(|stem| NonEmptyString::try_from(stem.to_owned()).ok())
            .collect()
    }
    pub(super) fn compact_max_output_tokens() -> NonZeroU32 {
        const { NonZeroU32::new(20_000).expect("not zero") }
    }
    pub(super) fn max_pause_secs() -> NonZeroU64 {
        const { secs(4 * 60 * 60) }
    }
    pub(super) fn reconnect_limit_secs() -> NonZeroU64 {
        const { secs(2 * 60 * 60) }
    }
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

    /// `min_active` is above `max_active`.
    #[error(
        "invalid {}: scheduler.min_active ({min_active}) is above scheduler.max_active \
         ({max_active})",
        path.display()
    )]
    ActiveBounds {
        /// The config file.
        path: PathBuf,
        /// The configured minimum.
        min_active: NonZeroU32,
        /// The configured maximum.
        max_active: NonZeroU32,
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
    /// `max_tokens` or `measure_secs`, a `listen` that is not an
    /// `address:port`, a `min_active` above `max_active`, or a
    /// `starved_turn_growth` below 1.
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

        let SchedulerSettings {
            min_active,
            max_active,
            ..
        } = settings.scheduler;
        if min_active > max_active {
            return Err(SettingsError::ActiveBounds {
                path: path.to_owned(),
                min_active,
                max_active,
            });
        }

        // The spec does not say what a relative path is relative to. Resolve
        // it against the config file's directory so the result does not
        // depend on the process working directory.
        if let Some(base) = path.parent() {
            for relative in [
                &mut settings.groups.path,
                &mut settings.scheduler.socket,
                &mut settings.scheduler.benchmark,
            ] {
                // Joining an absolute path replaces the base.
                *relative = base.join(&*relative);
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
