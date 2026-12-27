use std::fmt;

use serde::Deserialize;

/// A whole percentage from 0 to 100 inclusive.
///
/// Used for `promised_tps`, a share of total endpoint throughput, and for
/// `speed_level`, a share of the model's top speed. Neither is a rate in
/// tokens per second. The default is 0%.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "u8")]
pub struct Percent(u8);

impl Percent {
    /// The largest valid percentage.
    pub const MAX: u8 = 100;

    /// Whether this is 0%.
    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// This percentage of `whole`.
    pub fn of(self, whole: f64) -> f64 {
        whole * f64::from(self.0) / f64::from(Self::MAX)
    }

    /// Returns the percentage as a number from 0 to 100.
    pub fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Percent {
    type Error = PercentOutOfRange;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value <= Self::MAX {
            Ok(Self(value))
        } else {
            Err(PercentOutOfRange(value))
        }
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", self.0)
    }
}

/// Error for a percentage above 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("percentage {0} is above 100")]
pub struct PercentOutOfRange(u8);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_zero_through_one_hundred() {
        assert_eq!(Percent::try_from(0).map(Percent::get), Ok(0));
        assert_eq!(Percent::try_from(100).map(Percent::get), Ok(100));
    }

    #[test]
    fn rejects_above_one_hundred() {
        assert_eq!(Percent::try_from(101), Err(PercentOutOfRange(101)));
    }
}
