use hotline_proto::wire::SliceReader;

use crate::server_beacon::TYPE_ADD;

/// A server's beacon as a tracker reads it. The texts keep the bytes that
/// the server sent, as the tracker sends them on unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// Server's Hotline (TCP) listening port.
    pub port: u16,
    /// Number of connected users.
    pub user_count: u16,
    /// Flags that the tracker sends on in its list.
    pub flags: u16,
    /// Random per-server ID that lets a server keep its name.
    pub pass_id: u32,
    /// Server name.
    pub name: Box<[u8]>,
    /// Server description.
    pub description: Box<[u8]>,
    /// Tracker password.
    pub password: Box<[u8]>,
}

impl Registration {
    /// Read a beacon datagram. `None` for another message type, or for a
    /// datagram that ends before the last text does.
    pub fn decode(datagram: &[u8]) -> Option<Self> {
        let mut r = SliceReader::new(datagram);
        let msg_type = r.u16().ok()?;
        if msg_type != TYPE_ADD {
            return None;
        }
        let port = r.u16().ok()?;
        let user_count = r.u16().ok()?;
        let flags = r.u16().ok()?;
        let pass_id = r.u32().ok()?;
        let name = r.pstring_bytes().ok()?;
        let description = r.pstring_bytes().ok()?;
        let password = r.pstring_bytes().ok()?;
        Some(Self {
            port,
            user_count,
            flags,
            pass_id,
            name: name.into(),
            description: description.into(),
            password: password.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::{Encode, text_encoding};

    use super::*;
    use crate::ServerBeacon;

    fn beacon() -> ServerBeacon {
        ServerBeacon {
            port: 5500,
            user_count: 3,
            pass_id: 0xdead_beef,
            name: "Name".into(),
            description: "Desc".into(),
            password: "pw".into(),
        }
    }

    #[test]
    fn decode_reads_each_field_of_a_beacon() -> anyhow::Result<()> {
        let datagram = beacon().encode(text_encoding::DEFAULT);

        let registration = Registration::decode(&datagram).context("not a beacon")?;

        assert_eq!(
            registration,
            Registration {
                port: 5500,
                user_count: 3,
                flags: 0,
                pass_id: 0xdead_beef,
                name: (*b"Name").into(),
                description: (*b"Desc").into(),
                password: (*b"pw").into(),
            }
        );
        Ok(())
    }

    #[test]
    fn decode_keeps_the_bytes_of_each_text() -> anyhow::Result<()> {
        let mut datagram = vec![0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        datagram.extend([1, 0xff, 0, 0]);

        let registration = Registration::decode(&datagram).context("not a beacon")?;

        assert_eq!(&*registration.name, [0xff]);
        Ok(())
    }

    #[test]
    fn decode_refuses_a_datagram_of_14_bytes() {
        let mut datagram = vec![0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        datagram.extend([0, 0]);
        assert_eq!(Registration::decode(&datagram), None);
        datagram.push(0);
        assert!(Registration::decode(&datagram).is_some());
    }

    #[test]
    fn decode_refuses_another_message_type() {
        let mut datagram = beacon().encode(text_encoding::DEFAULT);
        datagram[1] = 2;
        assert_eq!(Registration::decode(&datagram), None);
    }

    #[test]
    fn decode_refuses_a_text_past_the_end() {
        let mut datagram = beacon().encode(text_encoding::DEFAULT);
        datagram.pop();
        assert_eq!(Registration::decode(&datagram), None);
    }
}
