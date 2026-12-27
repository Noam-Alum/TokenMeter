use std::fmt;

use serde::de::{self, Deserialize, Deserializer, Visitor};

/// Hundredths of a percent in one percent.
const SCALE: u16 = 100;

/// A percentage from 0% to 100% inclusive, with up to two decimals.
///
/// Written as a string with a percent sign, such as `"25%"` or `"12.5%"`.
/// Held as an integer count of hundredths of a percent, so sums and slot
/// limits are exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Percent(u16);

impl Percent {
    /// 100%.
    pub const MAX: Self = Self(100 * SCALE);

    /// Returns the percentage in hundredths of a percent: 12.5% is 1250.
    pub fn hundredths(self) -> u16 {
        self.0
    }

    /// Returns this share of `total_slots`, rounded down to whole slots.
    pub fn of_slots(self, total_slots: u32) -> u32 {
        let slots = u64::from(total_slots) * u64::from(self.0) / u64::from(Self::MAX.0);
        // A share of at most 100% never exceeds `total_slots`.
        u32::try_from(slots).unwrap_or(total_slots)
    }
}

impl TryFrom<String> for Percent {
    type Error = InvalidPercent;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match parse_hundredths(&value) {
            Some(hundredths) if hundredths <= Self::MAX.0 => Ok(Self(hundredths)),
            _ => Err(InvalidPercent(value)),
        }
    }
}

impl<'de> Deserialize<'de> for Percent {
    // Validating inside the visitor, unlike `#[serde(try_from)]`, lets the
    // YAML parser add the field name and position to the error.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PercentVisitor;

        impl Visitor<'_> for PercentVisitor {
            type Value = Percent;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a percentage string such as \"25%\"")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Percent, E> {
                Percent::try_from(value.to_owned()).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(PercentVisitor)
    }
}

/// Parses `<digits>[.<one or two digits>]%`.
fn parse_hundredths(text: &str) -> Option<u16> {
    let number = text.strip_suffix('%')?;
    let (whole, decimals) = match number.split_once('.') {
        Some((whole, decimals)) => (whole, Some(decimals)),
        None => (number, None),
    };
    let hundredths = match decimals {
        None => 0,
        Some(tenths) if tenths.len() == 1 => digits(tenths)? * 10,
        Some(hundredths) if hundredths.len() == 2 => digits(hundredths)?,
        Some(_) => return None,
    };
    digits(whole)?.checked_mul(SCALE)?.checked_add(hundredths)
}

/// Parses ASCII digits only; `str::parse` alone would also accept `+5`.
fn digits(text: &str) -> Option<u16> {
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_hundredths(u32::from(self.0)))
    }
}

/// Formats hundredths of a percent, which may total more than 100%, without
/// trailing zeros: 1250 is `12.5%`.
pub(crate) fn format_hundredths(hundredths: u32) -> String {
    let scale = u32::from(SCALE);
    let (whole, rest) = (hundredths / scale, hundredths % scale);
    if rest == 0 {
        format!("{whole}%")
    } else if rest % 10 == 0 {
        format!("{whole}.{}%", rest / 10)
    } else {
        format!("{whole}.{rest:02}%")
    }
}

/// Error for text that is not a percentage from `0%` to `100%`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid percentage {0:?}: expected \"0%\" to \"100%\" with at most two decimals, such as \"12.5%\""
)]
pub struct InvalidPercent(String);

#[cfg(test)]
mod tests {
    use super::*;

    fn percent(text: &str) -> Percent {
        Percent::try_from(text.to_owned()).expect("valid percentage")
    }

    #[test]
    fn accepts_zero_through_one_hundred_with_fractions() {
        for (text, hundredths) in [
            ("0%", 0),
            ("0.01%", 1),
            ("12.05%", 1205),
            ("12.5%", 1250),
            ("25%", 2500),
            ("99.99%", 9999),
            ("100%", 10_000),
        ] {
            assert_eq!(percent(text).hundredths(), hundredths, "{text}");
            assert_eq!(percent(text).to_string(), text);
        }
    }

    #[test]
    fn rejects_malformed_and_out_of_range() {
        for text in [
            "", "%", "-", "25", "25.5", "-1%", "+5%", "100.01%", "101%", "99999%", ".5%", "5.%",
            "1.234%", "1.2.3%", "1,5%", " 25%", "25% ", "25 %", "25%%", "abc%", "NaN%", "1e1%",
        ] {
            assert_eq!(
                Percent::try_from(text.to_owned()),
                Err(InvalidPercent(text.to_owned())),
                "{text:?}"
            );
        }
    }

    #[test]
    fn slot_share_rounds_down() {
        for (text, total, expected) in [
            ("25%", 40, 10),
            ("12.5%", 40, 5),
            ("33.33%", 40, 13),
            ("99.99%", 40, 39),
            ("1%", 40, 0),
            ("0%", 40, 0),
            ("100%", 40, 40),
            ("50%", 0, 0),
            ("100%", u32::MAX, u32::MAX),
        ] {
            assert_eq!(percent(text).of_slots(total), expected, "{text} of {total}");
        }
    }
}
