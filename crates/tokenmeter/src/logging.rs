//! Log output: the systemd journal under systemd, plain text otherwise.
//!
//! Under systemd the journal is the source of truth: entries carry their
//! real priority (`journalctl -p err`) and each field (`ip`, `config`) as a
//! journal field. Only the message text reaches rsyslog and
//! `journalctl -o cat`, so log calls also put key values in the message. rsyslog then writes `/var/log/tokenmeter/tokenmeter.log`
//! from the journal. Run by hand, or with stdout redirected, logs are plain
//! text on stdout, coloured only on a terminal.

use std::env;
use std::io::{self, IsTerminal};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;

use tracing::level_filters::LevelFilter;
use tracing_journald::{Priority, PriorityMappings};
use tracing_log::{LogTracer, log};
use tracing_subscriber::prelude::*;

/// Identifier shown by `journalctl` and matched by the rsyslog rule.
const SYSLOG_IDENTIFIER: &str = "tokenmeter";

/// Standard syslog meaning, so `journalctl -p info` and `-p debug` match the
/// `--log-level` names. (tracing-journald's default shifts INFO to notice
/// and DEBUG to info.)
const SYSLOG_PRIORITIES: PriorityMappings = PriorityMappings {
    error: Priority::Error,
    warn: Priority::Warning,
    info: Priority::Informational,
    debug: Priority::Debug,
    trace: Priority::Debug,
};

/// Installs the global subscriber at `level`.
///
/// Falls back to stdout if the journal socket cannot be opened.
pub(crate) fn init(level: LevelFilter) {
    let installed = match journal_layer() {
        Some(journal) => tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(journal).with(level),
        ),
        None => tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(level)
                .with_ansi(io::stdout().is_terminal())
                .finish(),
        ),
    };
    if let Err(err) = installed {
        eprintln!("cannot install the logger: {err}");
        return;
    }

    // Libraries that use the `log` crate (such as the file watcher) report
    // internal details at info level. Only their warnings and errors are
    // useful in production; `--log-level debug` shows everything.
    if let Err(err) = LogTracer::builder()
        .with_max_level(library_level(level))
        .init()
    {
        eprintln!("cannot capture library log messages: {err}");
    }
}

/// The journal layer, if systemd connected our output to the journal.
fn journal_layer() -> Option<tracing_journald::Layer> {
    if !stderr_is_journal() {
        return None;
    }
    match tracing_journald::layer() {
        Ok(journal) => Some(
            journal
                .with_syslog_identifier(SYSLOG_IDENTIFIER.to_owned())
                // `ip=` becomes the journal field IP=, not F_IP=.
                .with_field_prefix(None)
                .with_priority_mappings(SYSLOG_PRIORITIES),
        ),
        Err(err) => {
            eprintln!("cannot open the systemd journal, logging to stdout: {err}");
            None
        }
    }
}

/// Level for messages from libraries using the `log` crate: capped at
/// warnings, except in debug mode where everything is shown.
fn library_level(level: LevelFilter) -> log::LevelFilter {
    if level >= LevelFilter::DEBUG {
        log::LevelFilter::Trace
    } else if level >= LevelFilter::WARN {
        log::LevelFilter::Warn
    } else if level >= LevelFilter::ERROR {
        log::LevelFilter::Error
    } else {
        log::LevelFilter::Off
    }
}

/// Whether stderr is the journal stream systemd connected us to.
///
/// systemd sets `JOURNAL_STREAM=<device>:<inode>` for services whose output
/// goes to the journal. The variable is inherited by child processes, so it
/// only counts if it still names our own stderr (see systemd.exec(5)).
fn stderr_is_journal() -> bool {
    let Some(expected) = env::var("JOURNAL_STREAM")
        .ok()
        .and_then(|value| parse_journal_stream(&value))
    else {
        return false;
    };
    io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| std::fs::File::from(fd).metadata())
        .is_ok_and(|meta| (meta.dev(), meta.ino()) == expected)
}

/// Parses `JOURNAL_STREAM`'s `<device>:<inode>`, both decimal.
fn parse_journal_stream(value: &str) -> Option<(u64, u64)> {
    let (device, inode) = value.split_once(':')?;
    Some((device.parse().ok()?, inode.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_messages_are_capped_at_warnings_unless_debug() {
        assert_eq!(library_level(LevelFilter::ERROR), log::LevelFilter::Error);
        assert_eq!(library_level(LevelFilter::WARN), log::LevelFilter::Warn);
        assert_eq!(library_level(LevelFilter::INFO), log::LevelFilter::Warn);
        assert_eq!(library_level(LevelFilter::DEBUG), log::LevelFilter::Trace);
    }

    #[test]
    fn parses_device_and_inode() {
        assert_eq!(parse_journal_stream("8:12345"), Some((8, 12345)));
    }

    #[test]
    fn rejects_malformed_journal_stream() {
        for value in ["", "8", "8:", ":5", "a:5", "8:5:1", "-1:5"] {
            assert_eq!(parse_journal_stream(value), None, "{value:?}");
        }
    }
}
