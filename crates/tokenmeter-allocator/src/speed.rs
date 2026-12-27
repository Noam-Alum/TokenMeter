//! Measured speed of the server at each number of running requests.

use tokenmeter_config::Percent;

/// Tokens per second each request gets, for every number of running requests
/// from 1 until memory was full.
///
/// The table is complete, so nothing is estimated between measured points.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeedTable {
    /// `rates[n - 1]` is the speed with `n` running.
    rates: Vec<f64>,
}

/// Why measured speeds do not form a table.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SpeedTableError {
    /// There is no row.
    #[error("the benchmark table is empty")]
    Empty,
    /// A speed is zero, negative or not a number.
    #[error("the speed with {running} running requests is {rate}, not a positive number")]
    InvalidRate {
        /// The number of running requests of the row.
        running: usize,
        /// The rejected value.
        rate: f64,
    },
}

impl SpeedTable {
    /// Builds the table from the speed per request, in tokens per second,
    /// with 1, 2, 3, ... running requests.
    ///
    /// # Errors
    ///
    /// Rejects an empty table and any speed that is not a positive number.
    pub fn new(rates: Vec<f64>) -> Result<Self, SpeedTableError> {
        if rates.is_empty() {
            return Err(SpeedTableError::Empty);
        }
        if let Some(index) = rates.iter().position(|r| !(r.is_finite() && *r > 0.0)) {
            return Err(SpeedTableError::InvalidRate {
                running: index + 1,
                rate: rates[index],
            });
        }
        Ok(Self { rates })
    }

    /// Speed of one request running alone, in tokens per second.
    pub fn top_speed(&self) -> f64 {
        self.rates[0]
    }

    /// The most requests that fitted in memory.
    pub fn most_running(&self) -> u32 {
        u32::try_from(self.rates.len()).unwrap_or(u32::MAX)
    }

    /// Speed per request, in tokens per second, with `running` requests.
    /// Counts outside the table use its nearest row.
    pub fn rate(&self, running: u32) -> f64 {
        let last = self.rates.len() - 1;
        let index = usize::try_from(running).map_or(last, |n| n.saturating_sub(1).min(last));
        self.rates[index]
    }

    /// Speed a level promises: `top speed × level / 100`.
    pub fn target(&self, level: Percent) -> f64 {
        level.of(self.top_speed())
    }

    /// The largest number of running requests that still get `rate` tokens
    /// per second each; `None` if even one alone does not.
    pub(crate) fn most_running_at(&self, rate: f64) -> Option<u32> {
        let index = self.rates.iter().rposition(|measured| *measured >= rate)?;
        u32::try_from(index + 1).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_non_positive_speeds() {
        assert_eq!(SpeedTable::new(vec![]), Err(SpeedTableError::Empty));
        for bad in [0.0, -1.0, f64::INFINITY] {
            assert_eq!(
                SpeedTable::new(vec![60.0, bad]),
                Err(SpeedTableError::InvalidRate {
                    running: 2,
                    rate: bad
                })
            );
        }
        assert!(SpeedTable::new(vec![f64::NAN]).is_err());
    }

    #[test]
    fn finds_the_largest_count_that_keeps_a_rate() {
        let table = SpeedTable::new(vec![60.0, 50.0, 40.0]).expect("valid");
        assert_eq!(table.most_running_at(50.0), Some(2));
        assert_eq!(table.most_running_at(45.0), Some(2));
        assert_eq!(table.most_running_at(10.0), Some(3));
        assert_eq!(table.most_running_at(61.0), None);
    }

    #[test]
    fn counts_outside_the_table_use_the_nearest_row() {
        let table = SpeedTable::new(vec![60.0, 50.0]).expect("valid");
        assert_eq!(table.rate(0), 60.0);
        assert_eq!(table.rate(9), 50.0);
    }
}
