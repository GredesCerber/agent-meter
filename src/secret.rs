//! A string that never shows up in logs, errors or `Debug` output.

use std::fmt;

/// Wraps a credential. `Debug` and `Display` print `***`; the value is only
/// reachable through [`Secret::expose`], which callers use at the single
/// point where it goes into a request header.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_are_redacted() {
        let s = Secret::new("ghp_made_up_value");
        assert_eq!(format!("{s}"), "***");
        assert_eq!(format!("{s:?}"), "***");
        assert!(!format!("{:#?}", Some(&s)).contains("made_up"));
        assert_eq!(s.expose(), "ghp_made_up_value");
    }
}
