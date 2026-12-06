use std::fmt;
use std::ops::Deref;

use serde::Deserialize;

/// A string that is not empty and not only whitespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct NonEmptyString(String);

impl NonEmptyString {
    /// Returns the string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NonEmptyString {
    type Error = EmptyString;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.trim().is_empty() {
            Err(EmptyString)
        } else {
            Ok(Self(value))
        }
    }
}

impl Deref for NonEmptyString {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NonEmptyString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Error for an empty or whitespace-only string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("value must not be empty")]
pub struct EmptyString;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_non_empty_value_unchanged() {
        let value = NonEmptyString::try_from(" host ".to_owned()).map(|s| s.as_str().to_owned());
        assert_eq!(value, Ok(" host ".to_owned()));
    }

    #[test]
    fn rejects_empty_and_whitespace() {
        assert_eq!(NonEmptyString::try_from(String::new()), Err(EmptyString));
        assert_eq!(
            NonEmptyString::try_from("  \t".to_owned()),
            Err(EmptyString)
        );
    }
}
