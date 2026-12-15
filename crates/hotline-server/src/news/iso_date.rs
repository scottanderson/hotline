//! Convert an article date to and from an ISO 8601 string, e.g.
//! `"2024-01-15T12:34:56.789Z"`. Plug the read side in with
//! `#[serde(with = "iso_date")]`. [`to_string`] is the plain,
//! `serde`-free form. Call `to_string` directly on the write side.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer};

/// Format `date` as an ISO 8601 string in UTC, with milliseconds.
pub(crate) fn to_string(date: &DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<DateTime<Utc>, D::Error> {
    let s = String::deserialize(deserializer)?;
    DateTime::parse_from_rfc3339(&s)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|_| serde::de::Error::custom(format!("expected an ISO 8601 date-time, got {s:?}")))
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use chrono::{DateTime, Utc};

    use super::to_string;

    #[derive(serde::Deserialize)]
    struct Wrapper(#[serde(with = "super")] DateTime<Utc>);

    #[test]
    fn date_round_trips_through_an_iso_8601_string() -> anyhow::Result<()> {
        let date = DateTime::from_timestamp(1_709_644_455, 789_000_000)
            .context("the time is out of range")?;

        let text = to_string(&date);

        assert_eq!(text, "2024-03-05T13:14:15.789Z");
        let json = serde_json::Value::String(text);
        let Wrapper(round_tripped) = serde_json::from_value(json)?;
        assert_eq!(round_tripped, date);
        Ok(())
    }

    #[test]
    fn date_with_too_many_seconds_is_an_error() {
        let json = serde_json::Value::String("2024-03-05T99999999:00:00.000Z".into());
        assert!(serde_json::from_value::<Wrapper>(json).is_err());
    }
}
