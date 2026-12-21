use hotline_proto::wire::{SliceReader, WithEncoding};
use hotline_proto::{Decode, Result};

/// One entry in a tracker's server list reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedServer {
    /// Server's IPv4 address.
    pub ip: [u8; 4],
    /// Server's Hotline (base) port.
    pub port: u16,
    /// Number of users currently connected.
    pub user_count: u16,
    /// Server name.
    pub name: Box<str>,
    /// Server description.
    pub description: Box<str>,
}

impl Decode<WithEncoding> for TrackedServer {
    /// Read one entry of a tracker's server list from `r`.
    fn decode_from(r: &mut SliceReader<'_, WithEncoding>) -> Result<Self> {
        let ip = r.array()?;
        let port = r.u16()?;
        let user_count = r.u16()?;
        let _reserved = r.u16()?;
        let name = r.pstring()?;
        let description = r.pstring()?;
        Ok(Self {
            ip,
            port,
            user_count,
            name: name.into_boxed_str(),
            description: description.into_boxed_str(),
        })
    }
}

#[cfg(test)]
mod tests {
    use hotline_proto::text_encoding;
    use hotline_proto::wire::{VecWriter, Writer};

    use super::*;

    #[test]
    fn tracked_server_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(&[127, 0, 0, 1])
            .u16(5500)
            .u16(3)
            .u16(0)
            .with_encoding(encoding)
            .pstring("Test Server")
            .pstring("A description")
            .u8(9)
            .finish();

        let mut r = SliceReader::new(&buf).with_encoding(encoding);
        let server = r.get::<TrackedServer>()?;
        assert_eq!(r.u8()?, 9);
        assert_eq!(server.ip, [127, 0, 0, 1]);
        assert_eq!(server.port, 5500);
        assert_eq!(&*server.name, "Test Server");
        assert_eq!(&*server.description, "A description");
        Ok(())
    }
}
