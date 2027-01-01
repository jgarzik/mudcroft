//! The wall clock, in the formats the server stores and compares

use jiff::Timestamp;
use jiff::tz::Offset;

/// Milliseconds since the Unix epoch: the unit of every stored deadline
pub fn unix_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Seconds since the Unix epoch
pub fn unix_seconds() -> i64 {
    Timestamp::now().as_second()
}

/// Nanoseconds since the Unix epoch
pub fn unix_ns() -> i128 {
    Timestamp::now().as_nanosecond()
}

/// The current time as stored in the `*_at` text columns: RFC 3339 in UTC,
/// like `2026-09-14T08:05:09.000120000+00:00`
pub fn rfc3339_now() -> String {
    rfc3339(Timestamp::now())
}

/// Always nine fractional digits and the same offset, so that stored values
/// sort as text in time order
fn rfc3339(time: Timestamp) -> String {
    format!("{:.9}", time.display_with_offset(Offset::UTC))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64, nanos: i32) -> Timestamp {
        Timestamp::new(seconds, nanos).unwrap()
    }

    /// Databases hold timestamps written this way since the first release
    #[test]
    fn rfc3339_matches_stored_timestamps() {
        let time = at(1_789_373_109, 123_456_789);
        assert_eq!(rfc3339(time), "2026-09-14T08:05:09.123456789+00:00");
    }

    #[test]
    fn rfc3339_sorts_in_time_order() {
        let times = [at(9, 0), at(9, 120_000), at(9, 500_000_000), at(10, 0)];
        let texts = times.map(rfc3339);
        assert_eq!(texts[0], "1970-01-01T00:00:09.000000000+00:00");
        assert!(texts.is_sorted(), "{texts:?}");
    }
}
