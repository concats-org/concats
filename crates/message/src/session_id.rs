use std::{fmt::Display, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[repr(transparent)]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SessionId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        if value.is_empty() {
            return Err(Error("session id must not be empty".into()));
        }
        if value.contains(['\n', '\r']) {
            return Err(Error("session id cannot contain newline characters".into()));
        }
        Ok(Self(value.to_string()))
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

impl TryFrom<String> for SessionId {
    type Error = Error;

    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}

impl PartialEq<&str> for SessionId {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<SessionId> for &str {
    fn eq(&self, other: &SessionId) -> bool {
        *self == other.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_parses_bare_value() {
        let session_id: SessionId = "session-a".parse().unwrap();

        assert_eq!(session_id.as_ref(), "session-a");
        assert_eq!(session_id.to_string(), "session-a");
    }

    #[test]
    fn session_id_rejects_empty_value() {
        let error = "".parse::<SessionId>().unwrap_err();

        assert!(error.to_string().contains("session id must not be empty"));
    }

    #[test]
    fn session_id_rejects_newlines() {
        let error = "session-a\nsession-b".parse::<SessionId>().unwrap_err();

        assert!(error.to_string().contains("newline"));
    }
}
