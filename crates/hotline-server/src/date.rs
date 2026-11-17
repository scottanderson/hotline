//! Instants of system times.

use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, Utc};

/// The instant of `time`, or `None` outside chrono's range.
pub(crate) fn utc(time: SystemTime) -> Option<DateTime<Utc>> {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => {
            let after = TimeDelta::from_std(after).ok()?;
            DateTime::UNIX_EPOCH.checked_add_signed(after)
        }
        Err(before) => {
            let before = TimeDelta::from_std(before.duration()).ok()?;
            DateTime::UNIX_EPOCH.checked_sub_signed(before)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_reads_a_time_on_each_side_of_the_epoch() {
        let after = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_500);
        assert_eq!(utc(after).map(|at| at.timestamp_millis()), Some(1_500));
        let before = SystemTime::UNIX_EPOCH - std::time::Duration::from_millis(1_500);
        assert_eq!(utc(before).map(|at| at.timestamp_millis()), Some(-1_500));
    }

    #[test]
    fn utc_of_a_time_past_the_range_of_chrono_is_none() {
        let far = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 50);
        assert_eq!(utc(far), None);
    }
}
