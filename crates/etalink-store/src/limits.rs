//! Streaming bounds enforced by storage adapters.

use etalink_core::{Error, Limits};

/// The bounds one storage adapter enforces while streaming.
///
/// These are the adapter's own copy of the service limits: an adapter must never
/// rely on the caller to enforce them, because a caller bug would then become an
/// unbounded write. Both values must be positive and no larger than the
/// corresponding entry of [`Limits::ABSOLUTE_CEILING`]; invalid configuration
/// fails construction instead of activating a permissive default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreLimits {
    max_object_bytes: u64,
    max_range_bytes: u64,
}

impl StoreLimits {
    /// Builds validated adapter limits.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unavailable`] naming the field when a value is zero,
    /// above the absolute ceiling, or when `max_range_bytes` exceeds
    /// `max_object_bytes`.
    pub fn new(max_object_bytes: u64, max_range_bytes: u64) -> Result<Self, Error> {
        let ceiling = Limits::ABSOLUTE_CEILING;
        check("maxObjectBytes", max_object_bytes, ceiling.max_file_bytes)?;
        check("maxRangeBytes", max_range_bytes, ceiling.max_range_bytes)?;
        if max_range_bytes > max_object_bytes {
            return Err(Error::Unavailable(format!(
                "invalid storage configuration: maxRangeBytes {max_range_bytes} must not exceed \
                 maxObjectBytes {max_object_bytes}"
            )));
        }
        Ok(Self {
            max_object_bytes,
            max_range_bytes,
        })
    }

    /// Takes the object and range bounds from validated service limits.
    ///
    /// # Errors
    ///
    /// Returns whatever [`StoreLimits::new`] returns.
    pub fn from_limits(limits: &Limits) -> Result<Self, Error> {
        Self::new(limits.max_file_bytes, limits.max_range_bytes)
    }

    /// Maximum bytes of one stored object or one part.
    pub const fn max_object_bytes(self) -> u64 {
        self.max_object_bytes
    }

    /// Maximum bytes served by one range request.
    pub const fn max_range_bytes(self) -> u64 {
        self.max_range_bytes
    }
}

fn check(name: &'static str, value: u64, ceiling: u64) -> Result<(), Error> {
    if value == 0 {
        return Err(Error::Unavailable(format!(
            "invalid storage configuration: {name} must be greater than zero"
        )));
    }
    if value > ceiling {
        return Err(Error::Unavailable(format!(
            "invalid storage configuration: {name} {value} must not exceed the absolute ceiling \
             {ceiling}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_permissive_and_inconsistent_configuration() {
        assert!(StoreLimits::new(0, 0).is_err(), "zero accepted");
        assert!(
            StoreLimits::new(1024, 0).is_err(),
            "zero range limit accepted"
        );
        assert!(
            StoreLimits::new(1024, 2048).is_err(),
            "range limit above object limit accepted"
        );
        assert!(
            StoreLimits::new(u64::MAX, 1).is_err(),
            "limit above the absolute ceiling accepted"
        );
    }
}
