//! Unix timestamps in whole seconds, UTC.
//!
//! The wire representation is a non-negative integer of Unix seconds. Whole
//! seconds remove the seconds/milliseconds ambiguity that causes idempotency and
//! expiry bugs; nothing in this wave needs sub-second precision. Formatting for
//! humans is a CLI concern (task C2) and may add a maintained date library then.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Error;

/// A point in time as non-negative seconds since the Unix epoch (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// Builds a timestamp from Unix seconds. Negative values (before 1970) are
    /// rejected.
    pub fn from_unix_seconds(seconds: i64) -> Result<Self, Error> {
        if seconds < 0 {
            return Err(Error::InvalidRequest(
                "timestamp must not be before the Unix epoch".to_owned(),
            ));
        }
        Ok(Self(seconds))
    }

    /// The timestamp as Unix seconds.
    pub const fn unix_seconds(self) -> i64 {
        self.0
    }

    /// The timestamp `seconds` later, or an error if that is out of range.
    pub fn checked_add_seconds(self, seconds: u64) -> Result<Self, Error> {
        i64::try_from(seconds)
            .ok()
            .and_then(|seconds| self.0.checked_add(seconds))
            .map(Self)
            .ok_or_else(|| Error::InvalidRequest("timestamp is out of range".to_owned()))
    }

    /// The current time according to the system clock.
    ///
    /// A clock before the Unix epoch is an error rather than a silently clamped
    /// value: expiry and idempotency decisions depend on this reading.
    pub fn now() -> Result<Self, Error> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| {
                Error::Internal(format!("system clock is before the Unix epoch: {error}"))
            })?;
        let seconds = i64::try_from(elapsed.as_secs())
            .map_err(|_| Error::Internal("system clock is out of range".to_owned()))?;
        Ok(Self(seconds))
    }
}

impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let seconds = i64::deserialize(deserializer)?;
        Self::from_unix_seconds(seconds).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_negative_seconds() {
        assert!(Timestamp::from_unix_seconds(-1).is_err());
        assert_eq!(Timestamp::from_unix_seconds(0).unwrap().unix_seconds(), 0);
    }

    #[test]
    fn serde_is_an_integer_and_rejects_negative_values() {
        let timestamp = Timestamp::from_unix_seconds(1_800_000_000).unwrap();
        assert_eq!(serde_json::to_string(&timestamp).unwrap(), "1800000000");
        let decoded: Timestamp = serde_json::from_str("1800000000").unwrap();
        assert_eq!(decoded, timestamp);
        assert!(serde_json::from_str::<Timestamp>("-1").is_err());
        assert!(serde_json::from_str::<Timestamp>("\"1800000000\"").is_err());
    }
}
