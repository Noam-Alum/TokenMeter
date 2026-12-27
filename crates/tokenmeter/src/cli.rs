use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use tracing::level_filters::LevelFilter;

/// Default location installed by the RPM.
const DEFAULT_CONFIG: &str = "/etc/tokenmeter/config.toml";

/// Transparent inference gateway that allocates vLLM throughput by group
/// policy.
#[derive(Debug, Parser)]
#[command(version)]
pub(crate) struct Cli {
    /// Path to the global configuration file.
    #[arg(short, long, value_name = "PATH", default_value = DEFAULT_CONFIG)]
    pub(crate) config: PathBuf,

    /// Most verbose messages to log. The flag wins over the environment
    /// variable, which the systemd unit reads from /etc/sysconfig/tokenmeter.
    #[arg(
        long,
        value_enum,
        env = "TOKENMETER_LOG_LEVEL",
        default_value_t = LogLevel::Info
    )]
    pub(crate) log_level: LogLevel,

    /// What to do; serves agents when absent.
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// Operator actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub(crate) enum Command {
    /// Check the configuration and show what each speed level costs on this
    /// server.
    Check,
    /// Measure the speed at every number of running requests until GPU
    /// memory is full, and save the table the service works with. Stop the
    /// service first; no other requests may run.
    Benchmark {
        /// Run once, or three times and keep the medians.
        #[arg(long, value_enum, default_value_t = Runs::One)]
        runs: Runs,
    },
}

/// How often the benchmark runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Runs {
    /// A single run.
    #[value(name = "1")]
    One,
    /// The median of three runs.
    #[value(name = "3")]
    Three,
}

impl From<Runs> for u32 {
    fn from(runs: Runs) -> Self {
        match runs {
            Runs::One => 1,
            Runs::Three => 3,
        }
    }
}

/// How much to log, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogLevel {
    /// Only errors.
    Error,
    /// Errors and warnings.
    Warn,
    /// Errors, warnings and lifecycle events such as startup and new clients.
    Info,
    /// Everything, including per-request detail from TokenMeter and its
    /// libraries.
    Debug,
}

impl From<LogLevel> for LevelFilter {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Error => Self::ERROR,
            LogLevel::Warn => Self::WARN,
            LogLevel::Info => Self::INFO,
            LogLevel::Debug => Self::DEBUG,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults_to_etc_config() {
        let cli = Cli::try_parse_from(["tokenmeter"]).expect("parses");
        assert_eq!(cli.config, PathBuf::from("/etc/tokenmeter/config.toml"));
    }

    #[test]
    fn accepts_config_override() {
        for args in [
            ["tokenmeter", "--config", "/tmp/tm.toml"],
            ["tokenmeter", "-c", "/tmp/tm.toml"],
        ] {
            let cli = Cli::try_parse_from(args).expect("parses");
            assert_eq!(cli.config, PathBuf::from("/tmp/tm.toml"));
        }
    }

    #[test]
    fn serves_without_a_command() {
        let command = |args: &[&str]| Cli::try_parse_from(args).expect("parses").command;
        assert_eq!(command(&["tokenmeter"]), None);
        assert_eq!(command(&["tokenmeter", "check"]), Some(Command::Check));
        assert_eq!(
            command(&["tokenmeter", "benchmark", "--runs", "3"]),
            Some(Command::Benchmark { runs: Runs::Three })
        );
    }

    // The default and the environment variable are covered by the process
    // tests in tests/binary.rs, which set the variable on the child only.

    #[test]
    fn parses_each_log_level() {
        for (value, expected) in [
            ("error", LevelFilter::ERROR),
            ("warn", LevelFilter::WARN),
            ("info", LevelFilter::INFO),
            ("debug", LevelFilter::DEBUG),
        ] {
            let cli = Cli::try_parse_from(["tokenmeter", "--log-level", value]).expect("parses");
            assert_eq!(LevelFilter::from(cli.log_level), expected, "{value}");
        }
    }

    #[test]
    fn rejects_unknown_log_level() {
        for value in ["trace", "verbose", ""] {
            assert!(
                Cli::try_parse_from(["tokenmeter", "--log-level", value]).is_err(),
                "{value:?} should be rejected"
            );
        }
    }
}
