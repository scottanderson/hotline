use hotline_proto::text_encoding::Encoding;
use hotline_proto::wire::{ArrayReader, SliceReader, VecWriter, Writer};

use crate::{REPLY_HEADER_LEN, Result, TrackedServer, TrackerError, decode_reply_header};

/// Message type a tracker stamps on each chunk of its server list.
const TYPE_SERVER_LIST: u16 = 1;

/// `msg_type(2) | data_size(2) | total_servers(2) | chunk_servers(2)`,
/// the header on each chunk of a reply.
pub const CHUNK_HEADER_LEN: usize = 8;

/// `msg_type(2) | data_size(2)`, the chunk bytes `data_size` does not count.
const DATA_SIZE_END: usize = 4;

/// The header on one chunk of a tracker's server-list reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChunkHeader {
    /// Bytes after this field, so the chunk spans `DATA_SIZE_END + data_size`.
    data_size: u16,
    /// Servers across every chunk of this reply.
    total_servers: u16,
    /// Servers in this chunk alone.
    chunk_servers: u16,
}

impl ChunkHeader {
    fn decode(buf: &[u8]) -> Result<Self> {
        let prefix: [u8; CHUNK_HEADER_LEN] = buf
            .get(..CHUNK_HEADER_LEN)
            .map(TryInto::try_into)
            .and_then(std::result::Result::ok)
            .ok_or(TrackerError::UnexpectedEof {
                needed: CHUNK_HEADER_LEN,
                available: buf.len(),
            })?;

        let mut r = ArrayReader::new(prefix);
        let msg_type = r.u16();
        let data_size = r.u16();
        let total_servers = r.u16();
        let chunk_servers = r.u16();
        r.finish();

        if msg_type != TYPE_SERVER_LIST {
            return Err(TrackerError::UnexpectedMessageType(msg_type));
        }
        // `data_size` spans `total_servers` and `chunk_servers` as well.
        if usize::from(data_size) < CHUNK_HEADER_LEN - DATA_SIZE_END {
            return Err(TrackerError::MalformedChunk {
                declared: data_size,
                servers: chunk_servers,
            });
        }
        Ok(Self {
            data_size,
            total_servers,
            chunk_servers,
        })
    }
}

/// A tracker's decoded reply to [`crate::encode_client_request_v1`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerList {
    /// How many servers the tracker says it holds, which can exceed
    /// `servers.len()` when the reply was cut short.
    pub total: u16,
    /// Every server decoded, across all of the reply's chunks.
    pub servers: Vec<TrackedServer>,
}

/// Decode a whole tracker reply: the `HTRK` header, then one or more
/// chunks of server entries.
///
/// A tracker splits its list into chunks of at most 8192 bytes.
pub fn decode_server_list(buf: &[u8], encoding: Encoding) -> Result<ServerList> {
    decode_reply_header(buf)?;

    let mut offset = REPLY_HEADER_LEN;
    let mut total = 0;
    let mut servers = Vec::new();

    while offset < buf.len() {
        let header = ChunkHeader::decode(buf.get(offset..).unwrap_or_default())?;
        total = header.total_servers;

        let end = offset
            .saturating_add(DATA_SIZE_END)
            .saturating_add(usize::from(header.data_size));
        let entries = buf
            .get(offset.saturating_add(CHUNK_HEADER_LEN)..end)
            .ok_or(TrackerError::UnexpectedEof {
                needed: end,
                available: buf.len(),
            })?;

        let mut r = SliceReader::new(entries).with_encoding(encoding);
        for _ in 0..header.chunk_servers {
            let server =
                TrackedServer::decode(&mut r).map_err(|_| TrackerError::MalformedChunk {
                    declared: header.data_size,
                    servers: header.chunk_servers,
                })?;
            servers.push(server);
        }
        offset = end;
    }

    Ok(ServerList { total, servers })
}

/// The most bytes in one chunk that a tracker sends, with its header.
const MAX_CHUNK_LEN: usize = 8192;

/// One server in the list that a tracker sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listing<'a> {
    /// Server's IPv4 address.
    pub ip: [u8; 4],
    /// Server's Hotline (base) port.
    pub port: u16,
    /// Number of users currently connected.
    pub user_count: u16,
    /// The flags from the server's beacon.
    pub flags: u16,
    /// Server name, as the server sent it.
    pub name: &'a [u8],
    /// Server description, as the server sent it.
    pub description: &'a [u8],
}

impl Listing<'_> {
    /// The bytes of the entry. Cuts each text at 255 bytes.
    fn encode(&self) -> Vec<u8> {
        VecWriter::new()
            .bytes(&self.ip)
            .u16(self.port)
            .u16(self.user_count)
            .u16(self.flags)
            .pstring_bytes(self.name)
            .pstring_bytes(self.description)
            .finish()
    }
}

/// The chunks of a tracker's reply to a client, after the reply header.
/// A chunk takes the next server while it stays within 8192 bytes. The
/// last chunk can hold no server. Cuts each text at 255 bytes.
pub fn encode_server_list(servers: &[Listing<'_>]) -> Vec<u8> {
    let total = servers.len() as u16;
    let mut out = Vec::new();
    let mut entries = Vec::new();
    let mut count: u16 = 0;
    for server in servers {
        let entry = server.encode();
        let len = CHUNK_HEADER_LEN
            .saturating_add(entries.len())
            .saturating_add(entry.len());
        if len > MAX_CHUNK_LEN {
            out.extend(encode_chunk(total, count, &entries));
            entries.clear();
            count = 0;
        }
        entries.extend(entry);
        count = count.saturating_add(1);
    }
    out.extend(encode_chunk(total, count, &entries));
    out
}

/// One chunk of `count` servers in `entries`, of `total` in the list.
fn encode_chunk(total: u16, count: u16, entries: &[u8]) -> Vec<u8> {
    let data_size = CHUNK_HEADER_LEN
        .saturating_sub(DATA_SIZE_END)
        .saturating_add(entries.len()) as u16;
    VecWriter::new()
        .u16(TYPE_SERVER_LIST)
        .u16(data_size)
        .u16(total)
        .u16(count)
        .bytes(entries)
        .finish()
}

#[cfg(test)]
mod tests {
    use hotline_proto::text_encoding;
    use hotline_proto::wire::{VecWriter, Writer};

    use super::*;

    /// One chunk's worth of entry bytes, as a tracker would write them.
    fn entries(servers: &[(&str, &str)]) -> Vec<u8> {
        let encoding = text_encoding::DEFAULT;
        let mut out = Vec::new();
        for (name, description) in servers {
            out.extend(
                VecWriter::new()
                    .bytes(&[10, 0, 0, 1])
                    .u16(5500)
                    .u16(7)
                    .u16(0)
                    .with_encoding(encoding)
                    .pstring(name)
                    .pstring(description)
                    .finish(),
            );
        }
        out
    }

    fn chunk(total: u16, servers: &[(&str, &str)]) -> anyhow::Result<Vec<u8>> {
        let mut writer = VecWriter::new();
        writer
            .u16(TYPE_SERVER_LIST)
            .len_prefixed_block("chunk", |w| {
                let count = servers.len() as u16; // len_prefixed_block fails before this wraps
                Ok(w.u16(total).u16(count).bytes(&entries(servers)))
            })?;
        Ok(writer)
    }

    #[test]
    fn a_single_chunk_reply_decodes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .bytes(&chunk(2, &[("One", "first"), ("Two", "second")])?)
            .finish();

        let list = decode_server_list(&buf, encoding)?;

        assert_eq!(list.total, 2);
        assert_eq!(list.servers.len(), 2);
        assert_eq!(&*list.servers[0].name, "One");
        assert_eq!(&*list.servers[1].description, "second");
        Ok(())
    }

    /// A tracker splits a long list, so the decoder reads past the first
    /// chunk.
    #[test]
    fn a_split_reply_decodes_every_chunk() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .bytes(&chunk(3, &[("One", "first")])?)
            .bytes(&chunk(3, &[("Two", "second"), ("Three", "third")])?)
            .finish();

        let list = decode_server_list(&buf, encoding)?;

        assert_eq!(list.total, 3);
        let names: Vec<_> = list.servers.iter().map(|s| &*s.name).collect();
        assert_eq!(names, ["One", "Two", "Three"]);
        Ok(())
    }

    #[test]
    fn an_empty_list_decodes_to_no_servers() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .bytes(&chunk(0, &[])?)
            .finish();

        let list = decode_server_list(&buf, encoding)?;

        assert_eq!(list.total, 0);
        assert!(list.servers.is_empty());
        Ok(())
    }

    #[test]
    fn a_truncated_entry_is_rejected() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .bytes(&chunk(1, &[("One", "first")])?)
            .finish();
        buf.truncate(buf.len() - 3);

        assert!(matches!(
            decode_server_list(&buf, encoding),
            Err(TrackerError::UnexpectedEof { .. })
        ));
        Ok(())
    }

    /// `data_size` frames the chunk, so padding after the last entry
    /// must not shift where the next chunk is read from.
    #[test]
    fn padding_after_a_chunks_entries_is_skipped() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let padding = [0; 3];
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .u16(TYPE_SERVER_LIST)
            .len_prefixed_block("chunk", |w| {
                Ok(w.u16(2)
                    .u16(1)
                    .bytes(&entries(&[("One", "first")]))
                    .bytes(&padding))
            })?
            .bytes(&chunk(2, &[("Two", "second")])?)
            .finish();

        let list = decode_server_list(&buf, encoding)?;

        let names: Vec<_> = list.servers.iter().map(|s| &*s.name).collect();
        assert_eq!(names, ["One", "Two"]);
        Ok(())
    }

    /// mhxd's own chunk splitting compares a hash bucket index with a
    /// server count, so a chunk's size and its entry count can disagree.
    #[test]
    fn entries_overrunning_their_chunk_are_rejected() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .u16(TYPE_SERVER_LIST)
            .len_prefixed_block("chunk", |w| {
                Ok(w.u16(2)
                    .u16(2) // one more entry than the chunk holds
                    .bytes(&entries(&[("One", "first")])))
            })?
            .finish();

        assert!(matches!(
            decode_server_list(&buf, encoding),
            Err(TrackerError::MalformedChunk { servers: 2, .. })
        ));
        Ok(())
    }

    /// `data_size` counts from just past itself, so it must cover at
    /// least `total_servers` and `chunk_servers`.
    #[test]
    fn a_chunk_declaring_less_than_its_own_header_is_rejected() {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .u16(TYPE_SERVER_LIST)
            .u16(0)
            .u16(1)
            .u16(1)
            .finish();

        assert!(matches!(
            decode_server_list(&buf, encoding),
            Err(TrackerError::MalformedChunk { .. })
        ));
    }

    /// Every byte past the magic comes from an unauthenticated peer, so
    /// no input may panic. The chunk type is held valid so the sweep
    /// reaches the entry walk.
    #[test]
    fn arbitrary_chunk_headers_error_but_never_panic() {
        let encoding = text_encoding::DEFAULT;
        let mut seed = 0x1234_5678_9abc_def0_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };

        for _ in 0..20_000 {
            let mut buf = b"HTRK\x00\x01".to_vec();
            for _ in 0..=(next() % 3) {
                buf.extend([0, 1]); // a chunk this decoder accepts
                let data_size = [next() % 2, next()];
                let total_servers = [next() % 2, next()];
                let chunk_servers = [0, next() % 4];
                buf.extend(data_size);
                buf.extend(total_servers);
                buf.extend(chunk_servers);
                buf.extend((0..next() % 32).map(|_| next()));
            }
            let _ = decode_server_list(&buf, encoding);
        }
    }

    #[test]
    fn an_unknown_message_type_is_rejected() {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(b"HTRK")
            .u16(1)
            .u16(9)
            .u16(4)
            .u16(0)
            .u16(0)
            .finish();

        assert!(matches!(
            decode_server_list(&buf, encoding),
            Err(TrackerError::UnexpectedMessageType(9))
        ));
    }

    fn listing(name: &[u8]) -> Listing<'_> {
        Listing {
            ip: [10, 0, 0, 1],
            port: 5500,
            user_count: 7,
            flags: 1,
            name,
            description: b"desc",
        }
    }

    #[test]
    fn encode_server_list_round_trips_through_the_decoder() -> anyhow::Result<()> {
        let servers = [listing(b"One"), listing(b"Two")];
        let mut buf = b"HTRK\x00\x01".to_vec();
        buf.extend(encode_server_list(&servers));

        let list = decode_server_list(&buf, text_encoding::DEFAULT)?;

        assert_eq!(list.total, 2);
        assert_eq!(&*list.servers[1].name, "Two");
        assert_eq!(list.servers[1].ip, [10, 0, 0, 1]);
        assert_eq!(list.servers[1].user_count, 7);
        Ok(())
    }

    #[test]
    fn encode_server_list_writes_the_flags_after_the_user_count() {
        let bytes = encode_server_list(&[listing(b"One")]);
        assert_eq!(bytes[CHUNK_HEADER_LEN + 8..][..2], [0, 1]);
    }

    #[test]
    fn encode_server_list_of_no_server_is_one_empty_chunk() {
        assert_eq!(encode_server_list(&[]), [0, 1, 0, 4, 0, 0, 0, 0]);
    }

    #[test]
    fn encode_server_list_starts_a_chunk_past_8192_bytes() -> anyhow::Result<()> {
        // Each entry is 12 + 255 + 4 = 271 bytes, so 30 fill 8138 bytes.
        let name = [b'n'; 255];
        let servers = vec![listing(&name); 31];

        let bytes = encode_server_list(&servers);

        let first = ChunkHeader::decode(&bytes)?;
        assert_eq!(first.chunk_servers, 30);
        assert_eq!(first.total_servers, 31);
        let second_at = DATA_SIZE_END + usize::from(first.data_size);
        assert_eq!(second_at, CHUNK_HEADER_LEN + 30 * 271);
        let second = ChunkHeader::decode(&bytes[second_at..])?;
        assert_eq!(second.chunk_servers, 1);
        Ok(())
    }
}
