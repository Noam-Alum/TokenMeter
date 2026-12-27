//! The file a benchmark leaves for the service.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokenmeter_allocator::SpeedTable;

use crate::scheduler::{Benchmarked, Setup};

/// Measured speeds of one model on one server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkTable {
    /// Benchmark runs behind each figure; with more than one, it is their
    /// median.
    pub runs: u32,
    /// How long each count was measured, in seconds.
    pub measure_secs: u64,
    /// Prompt size of each request, in tokens.
    pub prompt_tokens: u64,
    /// The server that was measured.
    pub setup: Setup,
    /// One entry for every number of running requests, from 1 up.
    pub speed: Vec<Speed>,
}

/// The speed at one number of running requests.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Speed {
    /// Requests running at the same time.
    pub running: u32,
    /// Output of each request, in tokens per second.
    pub request_tps: f64,
    /// Output of all requests together, in tokens per second.
    pub total_tps: f64,
}

/// Why a table cannot be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TableError {
    /// The file cannot be read or written.
    #[error("cannot access {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The reason.
        source: io::Error,
    },
    /// The file is not a benchmark table.
    #[error("invalid {path}: {message}")]
    Invalid {
        /// The file.
        path: PathBuf,
        /// The reason, on one line.
        message: String,
    },
    /// The configuration allows more requests than were ever measured.
    #[error(
        "scheduler.max_active is {max_active}, but {path} shows that at most {measured} \
         requests fit in memory"
    )]
    MaxActive {
        /// The file.
        path: PathBuf,
        /// The configured value.
        max_active: u32,
        /// The largest measured count.
        measured: u32,
    },
}

impl BenchmarkTable {
    /// Replaces the file at `path`, never leaving half a table behind.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::Io`] if the file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), TableError> {
        let write = || {
            let text = toml::to_string(self).map_err(io::Error::other)?;
            let new = path.with_extension("new");
            std::fs::write(
                &new,
                format!("# Written by `tokenmeter benchmark`; replaced by the next one.\n{text}"),
            )?;
            std::fs::rename(&new, path)
        };
        write().map_err(|source| TableError::Io {
            path: path.to_owned(),
            source,
        })
    }
}

/// Loads the table the service works with and checks it against
/// `max_active`; `None` if no benchmark has run yet.
///
/// # Errors
///
/// Returns a [`TableError`] if there is a table that cannot be used.
pub fn load_speeds(path: &Path, max_active: u32) -> Result<Option<Benchmarked>, TableError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(TableError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let invalid = |message: String| TableError::Invalid {
        path: path.to_owned(),
        message,
    };
    let BenchmarkTable { setup, speed, .. } =
        toml::from_str(&text).map_err(|err| invalid(err.message().to_owned()))?;
    if (1..).zip(&speed).any(|(n, speed)| speed.running != n) {
        return Err(invalid("running must count up from 1".to_owned()));
    }
    let speeds = SpeedTable::new(speed.iter().map(|speed| speed.request_tps).collect())
        .map_err(|err| invalid(err.to_string()))?;
    let measured = speeds.most_running();
    if max_active > measured {
        return Err(TableError::MaxActive {
            path: path.to_owned(),
            max_active,
            measured,
        });
    }
    Ok(Some(Benchmarked { speeds, setup }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rates: &[f64]) -> BenchmarkTable {
        let speed = (1..)
            .zip(rates)
            .map(|(running, rate)| Speed {
                running,
                request_tps: *rate,
                total_tps: rate * f64::from(running),
            })
            .collect();
        BenchmarkTable {
            setup: Setup::from([("model".to_owned(), "m".to_owned())]),
            runs: 3,
            measure_secs: 30,
            prompt_tokens: 1000,
            speed,
        }
    }

    #[test]
    fn a_saved_table_is_loaded_again() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("benchmark.toml");
        assert_eq!(load_speeds(&path, 100).expect("no table yet"), None);
        table(&[60.0]).save(&path).expect("writable");
        table(&[60.0, 50.0]).save(&path).expect("replaceable");
        let Benchmarked { speeds, setup } = load_speeds(&path, 2).expect("valid").expect("a table");
        assert_eq!(setup["model"], "m");
        assert_eq!((speeds.rate(1), speeds.rate(2)), (60.0, 50.0));
        assert_eq!(std::fs::read_dir(dir.path()).expect("readable").count(), 1);
    }

    #[test]
    fn more_requests_than_measured_are_rejected() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("benchmark.toml");
        table(&[60.0, 50.0]).save(&path).expect("writable");
        let error = load_speeds(&path, 3).expect_err("only 2 were measured");
        assert!(matches!(error, TableError::MaxActive { measured: 2, .. }));
    }

    #[test]
    fn unusable_tables_are_rejected_with_their_path() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("benchmark.toml");
        let mut gap = table(&[60.0, 50.0]);
        gap.speed[1].running = 3;
        gap.save(&path).expect("writable");
        assert!(matches!(
            load_speeds(&path, 1),
            Err(TableError::Invalid { .. })
        ));
        table(&[]).save(&path).expect("writable");
        assert!(matches!(
            load_speeds(&path, 1),
            Err(TableError::Invalid { .. })
        ));
        std::fs::write(&path, "speed = 3").expect("writable");
        let error = load_speeds(&path, 1).expect_err("not a table").to_string();
        assert!(error.contains("benchmark.toml"), "{error}");
        assert!(!error.contains('\n'), "{error}");
    }
}
