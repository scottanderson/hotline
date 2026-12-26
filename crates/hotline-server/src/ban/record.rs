use std::net::IpAddr;
use std::time::SystemTime;

/// One address's ban: when it was imposed and, unless permanent, when it lifts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BanRecord {
    /// The banned address.
    pub ip: IpAddr,
    /// `None` means the ban never expires.
    #[serde(with = "until_rfc3339")]
    pub until: Option<SystemTime>,
    /// Why the address is banned. Empty when no one gave a reason.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl BanRecord {
    /// A ban on `ip` until `until`, or a permanent one if `None`, with no note.
    pub const fn new(ip: IpAddr, until: Option<SystemTime>) -> Self {
        Self {
            ip,
            until,
            note: String::new(),
        }
    }

    /// Whether the ban still applies now.
    pub fn is_active(&self) -> bool {
        self.until.is_none_or(|until| until > SystemTime::now())
    }
}

/// Serializes `Option<SystemTime>` as an RFC 3339 (ISO 8601) timestamp
/// string.
mod until_rfc3339 {
    use std::time::SystemTime;

    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(clippy::ref_option, reason = "serde passes the field by reference")]
    pub(crate) fn serialize<S: Serializer>(
        until: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        until
            .map(|t| DateTime::<Utc>::from(t).to_rfc3339_opts(SecondsFormat::Secs, true))
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|s| DateTime::parse_from_rfc3339(&s).map(SystemTime::from))
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn addr() -> IpAddr {
        IpAddr::from([192, 0, 2, 1])
    }

    #[test]
    fn until_serializes_as_an_rfc3339_timestamp_and_round_trips() -> anyhow::Result<()> {
        let record = BanRecord::new(
            addr(),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        );
        let json = serde_json::to_string(&record)?;
        assert_eq!(json, r#"{"ip":"192.0.2.1","until":"2023-11-14T22:13:20Z"}"#);
        assert_eq!(serde_json::from_str::<BanRecord>(&json)?, record);
        Ok(())
    }

    #[test]
    fn a_permanent_ban_serializes_until_as_null() -> anyhow::Result<()> {
        let record = BanRecord::new(addr(), None);
        let json = serde_json::to_string(&record)?;
        assert_eq!(json, r#"{"ip":"192.0.2.1","until":null}"#);
        assert_eq!(serde_json::from_str::<BanRecord>(&json)?, record);
        Ok(())
    }

    #[test]
    fn a_note_round_trips() -> anyhow::Result<()> {
        let record = BanRecord {
            note: "spam".into(),
            ..BanRecord::new(addr(), None)
        };
        let json = serde_json::to_string(&record)?;
        assert_eq!(json, r#"{"ip":"192.0.2.1","until":null,"note":"spam"}"#);
        assert_eq!(serde_json::from_str::<BanRecord>(&json)?, record);
        Ok(())
    }
}
