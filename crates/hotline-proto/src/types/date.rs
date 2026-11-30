//! [`HlDate`]: a Hotline date field.

use std::fmt;
#[cfg(feature = "chrono")]
use std::num::{NonZeroU16, TryFromIntError};
#[cfg(feature = "locale")]
use std::sync::OnceLock;
use std::time::SystemTime;

#[cfg(feature = "chrono")]
use chrono::{DateTime, Datelike, Days, NaiveDateTime, Offset, TimeZone, Timelike, Utc};

use crate::wire::{ArrayReader, ArrayWriter};

/// A Hotline date: `year(2) | milliseconds(2) | seconds-since-midnight(4)`.
/// Used by [`myField_FileCreateDate`] (208), [`myField_FileModifyDate`] (209),
/// [`myField_NewsArtDate`] (330), and the
/// old-guide `datetime` object (base year 1904, Mac HFS style).
///
/// [`myField_FileCreateDate`]: crate::FieldId::FileCreateDate
/// [`myField_FileModifyDate`]: crate::FieldId::FileModifyDate
/// [`myField_NewsArtDate`]: crate::FieldId::NewsArtDate
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HlDate {
    /// Calendar year, e.g. `1998`.
    pub year: u16,
    /// Milliseconds component (rarely nonzero in practice).
    pub milliseconds: u16,
    /// Seconds since midnight Jan 1 of `year`.
    pub seconds: u32,
}

/// Days since 1970-01-01 for a proleptic Gregorian `(year, month, day)`.
/// Howard Hinnant's `days_from_civil`, a standard, well known algorithm.
/// Each step stays inside `i64` for a year within ±10¹².
#[expect(
    clippy::arithmetic_side_effects,
    reason = "each caller passes a year far inside the safe range"
)]
pub const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Inverse of [`days_from_civil`]: proleptic Gregorian `(year, month,
/// day)` for days since 1970-01-01. Each step stays inside `i64` for a
/// year within ±10¹².
#[expect(
    clippy::arithmetic_side_effects,
    reason = "each caller passes days far inside the safe range"
)]
pub const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

impl From<SystemTime> for HlDate {
    /// The UTC date and time of `time`. A time before 1970 gives 1970.
    fn from(time: SystemTime) -> Self {
        let since_epoch = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = since_epoch.as_secs();
        let days = (secs / 86400) as i64;
        let (year, _month, _day) = civil_from_days(days);
        let days_since_jan1 = days.saturating_sub(days_from_civil(year, 1, 1));
        Self {
            year: year as u16,
            milliseconds: since_epoch.subsec_millis() as u16,
            seconds: (days_since_jan1 as u32)
                .saturating_mul(86400)
                .saturating_add((secs % 86400) as u32),
        }
    }
}

impl HlDate {
    /// Wire length in bytes: `year(2) | milliseconds(2) | seconds(4)`.
    pub const LEN: usize = 8;

    /// Encode as the 8-byte wire representation.
    pub fn encode(&self) -> [u8; Self::LEN] {
        ArrayWriter::new()
            .u16(self.year)
            .u16(self.milliseconds)
            .u32(self.seconds)
            .finish()
    }

    /// Decode from the 8-byte wire representation.
    pub const fn decode(buf: [u8; Self::LEN]) -> Self {
        let mut r = ArrayReader::new(buf);
        let date = Self {
            year: r.u16(),
            milliseconds: r.u16(),
            seconds: r.u32(),
        };
        r.finish();
        date
    }
}

/// The wire date of the wall-clock time `local`. Milliseconds past 999
/// count as 999.
///
/// # Errors
///
/// A year before 1 or past 65535 has no wire date.
#[cfg(feature = "chrono")]
impl TryFrom<NaiveDateTime> for HlDate {
    type Error = TryFromIntError;

    fn try_from(local: NaiveDateTime) -> Result<Self, Self::Error> {
        let year = u16::try_from(local.year())?;
        let year = NonZeroU16::try_from(year)?;
        Ok(Self {
            year: year.get(),
            milliseconds: u16::try_from((local.nanosecond() / 1_000_000).min(999)).unwrap_or(999),
            seconds: local
                .ordinal0()
                .saturating_mul(86400)
                .saturating_add(local.num_seconds_from_midnight()),
        })
    }
}

/// The wall-clock time of `date`. Milliseconds past 999 count as 999.
#[cfg(feature = "chrono")]
impl From<HlDate> for NaiveDateTime {
    fn from(date: HlDate) -> Self {
        let seconds = days_from_civil(i64::from(date.year), 1, 1)
            .saturating_mul(86400)
            .saturating_add(i64::from(date.seconds));
        let nanos = u32::from(date.milliseconds.min(999)).saturating_mul(1_000_000);
        DateTime::from_timestamp(seconds, nanos)
            .unwrap_or_default()
            .naive_utc()
    }
}

#[cfg(feature = "chrono")]
impl HlDate {
    /// The instant of this wall-clock time in `zone`. The earlier of two
    /// times counts. A time that `zone` skips moves later by the length of
    /// the gap.
    pub fn to_utc(self, zone: &impl TimeZone) -> DateTime<Utc> {
        let local = NaiveDateTime::from(self);
        if let Some(at) = zone.from_local_datetime(&local).earliest() {
            return at.with_timezone(&Utc);
        }
        let day_before = local.checked_sub_days(Days::new(1)).unwrap_or(local);
        let before = zone.offset_from_utc_datetime(&day_before).fix();
        before
            .from_local_datetime(&local)
            .single()
            .map_or_else(|| local.and_utc(), |at| at.with_timezone(&Utc))
    }
}

/// The locale of [`HlDate`]'s `Display`, from [`HlDate::set_locale`].
#[cfg(feature = "locale")]
static LOCALE: OnceLock<chrono::Locale> = OnceLock::new();

#[cfg(feature = "locale")]
impl HlDate {
    /// Show each date in `locale`. Only the first call has an effect.
    pub fn set_locale(locale: chrono::Locale) {
        let _ = LOCALE.set(locale);
    }

    /// The date and time as `locale` writes them, with `%x %X`.
    pub fn localized(&self, locale: chrono::Locale) -> impl fmt::Display + use<> {
        NaiveDateTime::from(*self)
            .and_utc()
            .format_localized("%x %X", locale)
    }
}

/// The date and time as the server sent them. With the `locale` feature,
/// in the locale of `HlDate::set_locale`, else as `YYYY-MM-DD HH:MM:SS`.
impl fmt::Display for HlDate {
    #[cfg(feature = "locale")]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let locale = LOCALE.get().copied().unwrap_or(chrono::Locale::POSIX);
        write!(f, "{}", self.localized(locale))
    }

    #[cfg(not(feature = "locale"))]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days =
            days_from_civil(self.year.into(), 1, 1).saturating_add(i64::from(self.seconds / 86400));
        let (year, month, day) = civil_from_days(days);
        let time = self.seconds % 86400;
        let (hour, minute, second) = (time / 3600, time / 60 % 60, time % 60);
        write!(
            f,
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAP_DAY: HlDate = HlDate {
        year: 2024,
        milliseconds: 0,
        seconds: 59 * 86400 + 13 * 3600 + 5 * 60 + 7,
    };

    #[cfg(not(feature = "locale"))]
    #[test]
    fn display_writes_the_date_and_time() {
        assert_eq!(LEAP_DAY.to_string(), "2024-02-29 13:05:07");
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn naive_date_time_adds_the_seconds_to_the_start_of_the_year() {
        let local = NaiveDateTime::from(LEAP_DAY);
        assert_eq!(local.to_string(), "2024-02-29 13:05:07");
        assert_eq!(HlDate::try_from(local), Ok(LEAP_DAY));
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn try_from_naive_date_time_cuts_the_milliseconds_of_a_leap_second_at_999() {
        let local = chrono::NaiveDate::from_ymd_opt(2016, 12, 31)
            .and_then(|day| day.and_hms_milli_opt(23, 59, 59, 1500))
            .unwrap();
        assert_eq!(
            HlDate::try_from(local).map(|date| date.milliseconds),
            Ok(999)
        );
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn try_from_naive_date_time_refuses_a_year_outside_1_to_65535() {
        for year in [0, -1, 65536] {
            let local = chrono::NaiveDate::from_ymd_opt(year, 1, 1)
                .and_then(|day| day.and_hms_opt(0, 0, 0))
                .unwrap();
            assert!(HlDate::try_from(local).is_err(), "{year}");
        }
        assert!(HlDate::try_from(NaiveDateTime::MIN).is_err());
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn naive_date_time_cuts_the_milliseconds_at_999() {
        let date = HlDate {
            milliseconds: u16::MAX,
            ..LEAP_DAY
        };
        assert_eq!(
            NaiveDateTime::from(date)
                .and_utc()
                .timestamp_subsec_millis(),
            999
        );
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn to_utc_takes_the_offset_off_the_wall_clock() {
        let east = chrono::FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        let at = LEAP_DAY.to_utc(&east);
        assert_eq!(at.to_rfc3339(), "2024-02-29T07:35:07+00:00");
        assert_eq!(
            HlDate::try_from(at.with_timezone(&east).naive_local()),
            Ok(LEAP_DAY)
        );
    }

    /// UTC+1 until 2024-03-31 01:00 UTC, then UTC+2. The wall clock
    /// skips from 02:00 to 03:00.
    #[cfg(feature = "chrono")]
    #[derive(Clone, Copy)]
    struct SpringForward;

    #[cfg(feature = "chrono")]
    impl SpringForward {
        fn at(hour: u32, minute: u32) -> NaiveDateTime {
            chrono::NaiveDate::from_ymd_opt(2024, 3, 31)
                .unwrap()
                .and_hms_opt(hour, minute, 0)
                .unwrap()
        }

        fn offset(hours: i32) -> chrono::FixedOffset {
            chrono::FixedOffset::east_opt(hours * 3600).unwrap()
        }
    }

    #[cfg(feature = "chrono")]
    impl TimeZone for SpringForward {
        type Offset = chrono::FixedOffset;

        fn from_offset(_: &Self::Offset) -> Self {
            Self
        }

        fn offset_from_local_date(
            &self,
            local: &chrono::NaiveDate,
        ) -> chrono::MappedLocalTime<Self::Offset> {
            self.offset_from_local_datetime(&local.and_time(chrono::NaiveTime::MIN))
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> chrono::MappedLocalTime<Self::Offset> {
            if *local < Self::at(2, 0) {
                chrono::MappedLocalTime::Single(Self::offset(1))
            } else if *local < Self::at(3, 0) {
                chrono::MappedLocalTime::None
            } else {
                chrono::MappedLocalTime::Single(Self::offset(2))
            }
        }

        fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> Self::Offset {
            self.offset_from_utc_datetime(&utc.and_time(chrono::NaiveTime::MIN))
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
            Self::offset(if *utc < Self::at(1, 0) { 1 } else { 2 })
        }
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn to_utc_moves_a_skipped_time_later_by_the_gap() {
        let skipped = HlDate::try_from(SpringForward::at(2, 30)).unwrap();
        let at = skipped.to_utc(&SpringForward);
        assert_eq!(at.to_rfc3339(), "2024-03-31T01:30:00+00:00");
        assert_eq!(
            at.with_timezone(&SpringForward).naive_local(),
            SpringForward::at(3, 30)
        );
    }

    #[cfg(feature = "locale")]
    #[test]
    fn localized_follows_the_locale() {
        let us = LEAP_DAY.localized(chrono::Locale::en_US).to_string();
        assert_eq!(us, "02/29/2024 01:05:07 PM");
        let de = LEAP_DAY.localized(chrono::Locale::de_DE).to_string();
        assert_eq!(de, "29.02.2024 13:05:07");
    }

    #[test]
    fn days_from_civil_round_trips_through_civil_from_days() {
        for days in [0, 1, 365, 366, 10957, 19723, -1, -365] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "for {days} days");
        }
    }

    #[test]
    fn epoch_is_1970_01_01() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }

    #[test]
    fn from_system_time_counts_seconds_from_january_1() {
        // 2024-03-01 00:00:01.5 UTC, 60 days into the leap year.
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_709_251_201_500);
        assert_eq!(
            HlDate::from(time),
            HlDate {
                year: 2024,
                milliseconds: 500,
                seconds: 60 * 86400 + 1,
            }
        );
    }
}
