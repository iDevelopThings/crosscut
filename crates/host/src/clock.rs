//! Production wall clock.

use std::time::{SystemTime, UNIX_EPOCH};

use crosscut_contracts::scope::{Clock, Timestamp};

/// Milliseconds since the Unix epoch from the system clock. A clock set before 1970 reads as
/// the epoch, and one past `u64::MAX` milliseconds saturates.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        Timestamp(millis)
    }
}

#[cfg(test)]
mod tests {
    use super::SystemClock;
    use crosscut_contracts::scope::Clock;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn system_clock_reads_unix_milliseconds() {
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = SystemClock.now().0;
        let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        assert!(
            u128::from(now) >= before.as_millis(),
            "{now} before {before:?}"
        );
        assert!(
            u128::from(now) <= after.as_millis(),
            "{now} after {after:?}"
        );
        // 2020-01-01 in milliseconds: a seconds or microseconds clock would fail one bound.
        assert!(now > 1_577_836_800_000 && now < 1_577_836_800_000_000);
    }
}
