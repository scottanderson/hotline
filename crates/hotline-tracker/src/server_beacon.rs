use hotline_proto::Encode;
use hotline_proto::text_encoding::Encoding;
use hotline_proto::wire::{VecWriter, Writer};

/// Message type for a beacon that registers or refreshes a server.
const TYPE_ADD: u16 = 1;

/// A server's periodic UDP beacon to a tracker.
#[derive(Debug, Clone)]
pub struct ServerBeacon {
    /// Server's Hotline (TCP) listening port.
    pub port: u16,
    /// Number of connected users.
    pub user_count: u16,
    /// Random per-server ID the tracker uses to correlate updates.
    pub pass_id: u32,
    /// Server name.
    pub name: Box<str>,
    /// Server description.
    pub description: Box<str>,
    /// Tracker password, empty if the tracker takes unauthenticated
    /// registrations.
    pub password: Box<str>,
}

impl Encode for ServerBeacon {
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.encode(encoding));
    }

    /// Encode the UDP payload sent to the tracker. Cuts each of
    /// `name`/`description`/`password` to 255 bytes.
    fn encode(&self, encoding: Encoding) -> Vec<u8> {
        VecWriter::new()
            .u16(TYPE_ADD)
            .u16(self.port)
            .u16(self.user_count)
            .u16(0) // flags
            .u32(self.pass_id)
            .with_encoding(encoding)
            .pstring(&self.name)
            .pstring(&self.description)
            .pstring(&self.password)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use hotline_proto::text_encoding;

    use super::*;

    /// A beacon is `type | port | userCount | flags | passID`, then three
    /// pstrings, in that order and with nothing between them.
    #[test]
    fn server_beacon_encodes_fields_in_order() {
        let beacon = ServerBeacon {
            port: 5500,
            user_count: 2,
            pass_id: 0xdead_beef,
            name: "Test".into(),
            description: "Desc".into(),
            password: "pw".into(),
        };

        let bytes = beacon.encode(text_encoding::DEFAULT);

        let mut expected = vec![
            0x00, 0x01, // type: add
            0x15, 0x7c, // port 5500
            0x00, 0x02, // user count
            0x00, 0x00, // flags
            0xde, 0xad, 0xbe, 0xef, // pass ID
        ];
        expected.extend([4, b'T', b'e', b's', b't']);
        expected.extend([4, b'D', b'e', b's', b'c']);
        expected.extend([2, b'p', b'w']);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn server_beacon_encode_cuts_a_field_to_255_bytes() {
        let encoding = text_encoding::DEFAULT;
        let beacon = ServerBeacon {
            port: 0,
            user_count: 0,
            pass_id: 0,
            name: "x".repeat(256).into(),
            description: Box::default(),
            password: Box::default(),
        };
        let bytes = beacon.encode(encoding);
        assert_eq!(bytes[12], 255);
        assert_eq!(bytes.len(), 12 + 256 + 1 + 1);
    }
}
