//! The error shape of each module: a kind for the code and a text for the log and the owner.

use std::fmt;

/// Each module defines its own `Kind` enum and the alias `Error = crate::error::Error<Kind>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error<K> {
    pub kind: K,
    pub text: String,
}

impl<K> Error<K> {
    pub fn new(kind: K, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

impl<K: fmt::Debug> fmt::Display for Error<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.text)
    }
}

impl<K: fmt::Debug> std::error::Error for Error<K> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum Kind {
        Io,
    }

    #[test]
    fn display_has_kind_and_text() {
        let e = Error::new(Kind::Io, "disk full");
        assert_eq!(e.to_string(), "Io: disk full");
        assert_eq!(e.kind, Kind::Io);
    }
}
