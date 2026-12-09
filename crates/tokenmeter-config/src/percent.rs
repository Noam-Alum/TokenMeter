use std::fmt;

use serde::Deserialize;

/// A whole percentage from 0 to 100 inclusive.
///
/// Used for `promised_tps`, which is a share of total endpoint throughput,
/// not a rate in tokens per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "u8")]
pub struct Percent(u8);

impl Percent {
    /// The largest valid percentage.
    pub const MAX: u8 = 100;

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
