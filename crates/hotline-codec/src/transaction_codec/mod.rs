mod decode_state;
mod error;
mod partial;
mod request_sink;
mod role;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::marker::PhantomData;

use bytes::{Buf, BytesMut};
use decode_state::DecodeState;
pub use error::CodecError;
use hotline_proto::text_encoding::{Encoding, EncodingHandle};
use hotline_proto::{
    Built, Incoming, Kind, Outgoing, StampedRequest, TransCounter, Transaction, TransactionHeader,
};
use partial::Partial;
pub use request_sink::RequestSink;
pub use role::{Client, Role, Server};
use tokio_util::codec::{Decoder, Encoder};

/// Cap on a transaction's declared total size (`total_size`) and on each part's
/// declared size (`data_size`), on a server's connection.
const SERVER_MAX_TRANSACTION_LEN: u32 = 512 * 1024;

/// The same cap on a client's connection.
const CLIENT_MAX_TRANSACTION_LEN: u32 = 2 * 1024 * 1024;

/// Cap on the bytes one connection may hold in reassembly. A decoder-side
/// safety bound; openline has none.
const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// The capacity that the encode buffer keeps after a larger transaction.
const SCRATCH_KEEP: usize = 64 * 1024;

/// Partial ids that fit in [`MAX_PENDING_BYTES`]. Each holds under twice the size cap.
const fn max_pending_partials(max_transaction_len: u32) -> usize {
    let per_partial = (max_transaction_len as usize).saturating_mul(2);
    match MAX_PENDING_BYTES.checked_div(per_partial) {
        Some(partials) => partials,
        None => 0,
    }
}

/// A [`tokio_util::codec::Decoder`]/[`tokio_util::codec::Encoder`] for [`Transaction`].
/// See [`TransactionCodec::for_client`]/[`for_server`](TransactionCodec::for_server).
#[derive(Debug)]
pub struct TransactionCodec<R: Role> {
    state: DecodeState,
    /// Gives the `id` of each outgoing transaction that is not a reply.
    next_id: TransCounter,
    /// This connection's active text encoding, owned by whoever sets up the connection.
    encoding: EncodingHandle,
    /// Split transactions awaiting their remaining parts, keyed by
    /// `(is_reply, id)`.
    partials: HashMap<(bool, u32), Partial>,
    /// Cap on an incoming `total_size`/`data_size`; the two ends use different values.
    max_transaction_len: u32,
    /// The buffer that each outgoing transaction is encoded into.
    scratch: Vec<u8>,
    /// Cap on `partials`' size, derived from `max_transaction_len`.
    max_pending_partials: usize,
    role: PhantomData<R>,
}

impl TransactionCodec<Client> {
    /// A codec for a client's connection: incoming bytes were sent by
    /// the server it's connected to (replies to this client's own
    /// requests, or unsolicited pushes).
    pub fn for_client(encoding: EncodingHandle) -> Self {
        Self {
            state: DecodeState::default(),
            next_id: TransCounter::new(),
            encoding,
            partials: HashMap::new(),
            scratch: Vec::new(),
            max_transaction_len: CLIENT_MAX_TRANSACTION_LEN,
            max_pending_partials: max_pending_partials(CLIENT_MAX_TRANSACTION_LEN),
            role: PhantomData,
        }
    }
}

impl TransactionCodec<Server> {
    /// A codec for a server's connection: incoming bytes were sent by
    /// the client on the other end (requests).
    pub fn for_server(encoding: EncodingHandle) -> Self {
        Self {
            state: DecodeState::default(),
            next_id: TransCounter::new(),
            encoding,
            partials: HashMap::new(),
            scratch: Vec::new(),
            max_transaction_len: SERVER_MAX_TRANSACTION_LEN,
            max_pending_partials: max_pending_partials(SERVER_MAX_TRANSACTION_LEN),
            role: PhantomData,
        }
    }
}

impl<R: Role> TransactionCodec<R> {
    /// This codec's active text encoding.
    fn encoding(&self) -> Encoding {
        self.encoding.get()
    }
}

impl<R: Role> Decoder for TransactionCodec<R> {
    type Item = Incoming;
    type Error = CodecError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        loop {
            match std::mem::take(&mut self.state) {
                DecodeState::Prefix => {
                    let Some(&prefix) = src.first_chunk() else {
                        return Ok(None);
                    };
                    src.advance(TransactionHeader::LEN);
                    let header = TransactionHeader::decode(&prefix);
                    let sizes = [header.total_size(), header.data_size()];
                    if sizes.contains(&0) {
                        return Err(CodecError::ZeroLength);
                    }
                    let max = self.max_transaction_len;
                    if let Some(len) = sizes.into_iter().find(|&l| l > max) {
                        return Err(CodecError::TooLarge { len, max });
                    }
                    self.state = DecodeState::Body(header);
                    // loop: the body may already be in this segment too
                }
                DecodeState::Body(header) => {
                    let need = header.data_size() as usize;
                    if src.len() < need {
                        self.state = DecodeState::Body(header);
                        return Ok(None);
                    }
                    let part_body = src.split_to(need);

                    let key = (header.is_reply(), header.id());

                    // Common case: whole in one part, with no part pending under this id.
                    if header.total_size() == header.data_size()
                        && !self.partials.contains_key(&key)
                    {
                        return Ok(Some(header.finish_decode(&part_body, self.encoding())?));
                    }

                    // Split transaction: accumulate the parts under one id.
                    let total_size = header.total_size() as usize;

                    let pending = self.partials.len();
                    let partial = match self.partials.entry(key) {
                        Entry::Occupied(mut entry) => {
                            let existing = entry.get_mut();
                            existing.header = header;
                            existing.body.extend_from_slice(&part_body);
                            entry
                        }
                        Entry::Vacant(entry) => {
                            let max = self.max_pending_partials;
                            if pending >= max {
                                return Err(CodecError::TooManyPendingPartials { max });
                            }
                            entry.insert_entry(Partial {
                                header,
                                body: part_body.to_vec(),
                            })
                        }
                    };
                    if partial.get().body.len() < total_size {
                        continue;
                    }
                    let Partial { header, body } = partial.remove();
                    return Ok(Some(header.finish_decode(&body, self.encoding())?));
                }
            }
        }
    }
}

impl<R: Role> TransactionCodec<R> {
    /// Encode `item` into `dst`, or leave `dst` as it is on an error.
    fn encode_frame<'a>(
        &mut self,
        item: &Transaction<impl Kind<FieldState = Built<'a>>>,
        dst: &mut BytesMut,
    ) -> Result<(), CodecError> {
        self.scratch.clear();
        item.encode_into(self.encoding(), &mut self.scratch)?;
        dst.extend_from_slice(&self.scratch);
        self.scratch.shrink_to(SCRATCH_KEEP);
        Ok(())
    }
}

/// Encodes a request with its `id`.
impl Encoder<Transaction<StampedRequest<'_>>> for TransactionCodec<Client> {
    type Error = CodecError;

    fn encode(
        &mut self,
        item: Transaction<StampedRequest<'_>>,
        dst: &mut BytesMut,
    ) -> Result<(), Self::Error> {
        self.encode_frame(&item, dst)
    }
}

impl<T: Into<Outgoing>> Encoder<T> for TransactionCodec<Server> {
    type Error = CodecError;

    fn encode(&mut self, item: T, dst: &mut BytesMut) -> Result<(), Self::Error> {
        match item.into() {
            Outgoing::Request(request) => {
                let request = request.with_next_id(&mut self.next_id);
                self.encode_frame(&request, dst)
            }
            Outgoing::Reply(reply) => self.encode_frame(&reply, dst),
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use hotline_proto::Field;
    use hotline_proto::FieldId;
    use hotline_proto::wire::VecWriter;
    use hotline_proto::{Opcode, OutgoingRequest};

    use super::*;

    #[test]
    fn server_codec_stamps_each_push_with_an_increasing_trans() {
        let push = Transaction::request(Opcode::ChatMsg, vec![]);

        let mut buf = BytesMut::new();
        let mut server = TransactionCodec::for_server(EncodingHandle::default());
        server.encode(push.clone(), &mut buf).unwrap();
        server.encode(push, &mut buf).unwrap();

        let mut client = TransactionCodec::for_client(EncodingHandle::default());
        let first = client.decode(&mut buf).unwrap().unwrap();
        let second = client.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first.id(), 1);
        assert_eq!(second.id(), 2);
    }

    #[test]
    fn server_codec_keeps_the_id_of_a_reply() {
        let reply = Transaction::request(Opcode::Login, vec![])
            .with_id(42)
            .received(hotline_proto::text_encoding::DEFAULT)
            .reply(vec![]);

        let mut buf = BytesMut::new();
        let mut server = TransactionCodec::for_server(EncodingHandle::default());
        server.encode(reply, &mut buf).unwrap();

        let mut client = TransactionCodec::for_client(EncodingHandle::default());
        let decoded = client.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(decoded, Incoming::Reply(_)));
        assert_eq!(decoded.id(), 42);
    }

    #[test]
    fn client_codec_encodes_each_request_with_its_id() {
        let request = Transaction::request(Opcode::ChatSend, vec![]);
        let handle = EncodingHandle::default();
        let mut client = TransactionCodec::for_client(handle.clone());
        let mut server = TransactionCodec::for_server(handle);

        let mut buf = BytesMut::new();
        let first = request.clone().with_next_id(&mut client.next_id);
        let second = request.with_next_id(&mut client.next_id);
        client.encode(first, &mut buf).unwrap();
        client.encode(second, &mut buf).unwrap();

        let first = server.decode(&mut buf).unwrap().unwrap();
        let second = server.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first.id(), 1);
        assert_eq!(second.id(), 2);
    }

    #[test]
    fn encode_leaves_the_frame_buffer_on_an_error() {
        let ok = Transaction::request(Opcode::ChatMsg, vec![]);
        let too_long = Transaction::request(
            Opcode::ChatMsg,
            vec![Field::bytes(FieldId::Data, vec![0; 65536])],
        );
        let mut server = TransactionCodec::for_server(EncodingHandle::default());
        let mut buf = BytesMut::new();
        server.encode(ok, &mut buf).unwrap();
        let before = buf.clone();

        assert!(server.encode(too_long, &mut buf).is_err());
        assert_eq!(buf, before);
    }

    #[test]
    fn changing_the_encoding_handle_affects_the_very_next_decode_and_encode() {
        let sjis = hotline_proto::text_encoding::Encoding::from_label("shift-jis").unwrap();
        let konnichiwa = "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}"; // "こんにちは"

        let handle = EncodingHandle::default();
        let mut client = TransactionCodec::for_client(handle.clone());
        let mut server = TransactionCodec::for_server(handle.clone());

        // Encoded and decoded as Mac OS Roman by default: lossy.
        let mut buf = BytesMut::new();
        let tx = Transaction::request(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, konnichiwa)],
        );
        let tx = tx.with_next_id(&mut client.next_id);
        client.encode(tx, &mut buf).unwrap();
        let decoded = server.decode(&mut buf).unwrap().unwrap();
        assert_ne!(
            decoded.field(FieldId::Data).unwrap().as_string(),
            konnichiwa
        );

        // Affects both directions from the next call on.
        handle.set(sjis);
        let mut buf = BytesMut::new();
        let tx = Transaction::request(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, konnichiwa)],
        );
        let tx = tx.with_next_id(&mut client.next_id);
        client.encode(tx, &mut buf).unwrap();
        let decoded = server.decode(&mut buf).unwrap().unwrap();
        assert_eq!(
            decoded.field(FieldId::Data).unwrap().as_string(),
            konnichiwa
        );
    }

    #[test]
    fn round_trips_a_whole_transaction_in_one_go() {
        let mut codec = TransactionCodec::for_client(EncodingHandle::default());
        let tx = Transaction::request(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, "hello")],
        )
        .with_next_id(&mut codec.next_id);

        let mut buf = BytesMut::new();
        codec.encode(tx.clone(), &mut buf).unwrap();

        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        // A decoded field holds bytes, so compare interpreted values.
        assert_eq!(decoded.id(), tx.id());
        assert_eq!(decoded.field(FieldId::Data).unwrap().as_string(), "hello");
        assert!(buf.is_empty(), "decode should consume exactly one frame");
    }

    /// Feeds bytes one at a time to verify `decode` correctly reports
    /// "not enough yet" until the full frame is buffered.
    fn feed_byte_by_byte(tx: &Transaction<OutgoingRequest<'_>>) -> Incoming {
        let encoding = hotline_proto::text_encoding::DEFAULT;
        let encoded = tx.encode(encoding).unwrap();
        let mut buf = BytesMut::new();
        let mut codec = TransactionCodec::for_server(EncodingHandle::default());

        for &byte in &encoded[..encoded.len() - 1] {
            buf.extend_from_slice(&[byte]);
            assert!(
                codec.decode(&mut buf).unwrap().is_none(),
                "must not decode a partial frame"
            );
        }
        buf.extend_from_slice(&[*encoded.last().unwrap()]);
        codec
            .decode(&mut buf)
            .unwrap()
            .expect("full frame now buffered")
    }

    #[test]
    fn decodes_correctly_when_bytes_arrive_one_at_a_time() {
        let tx = Transaction::request(
            Opcode::Login,
            vec![
                Field::string(FieldId::UserName, "RustHL"),
                Field::string(
                    FieldId::Data,
                    "a slightly longer field to cross a few byte boundaries",
                ),
            ],
        );
        let decoded = feed_byte_by_byte(&tx);
        assert_eq!(decoded.id(), tx.id());
        assert_eq!(
            decoded.field(FieldId::UserName).unwrap().as_string(),
            "RustHL"
        );
        assert_eq!(
            decoded.field(FieldId::Data).unwrap().as_string(),
            "a slightly longer field to cross a few byte boundaries"
        );
    }

    #[test]
    fn decodes_two_back_to_back_transactions_from_one_buffer() {
        let mut codec = TransactionCodec::for_client(EncodingHandle::default());
        let first = Transaction::request(Opcode::KeepConnectionAlive, vec![])
            .with_next_id(&mut codec.next_id);
        let second = Transaction::request(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, "second frame")],
        )
        .with_next_id(&mut codec.next_id);

        let mut buf = BytesMut::new();
        codec.encode(first.clone(), &mut buf).unwrap();
        codec.encode(second.clone(), &mut buf).unwrap();

        let decoded_first = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(decoded_first.id(), first.id());

        let decoded_second = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(decoded_second.id(), second.id());
        assert_eq!(
            decoded_second.field(FieldId::Data).unwrap().as_string(),
            "second frame"
        );
        assert!(buf.is_empty());
    }

    /// Encodes one raw part of `tx`: a 20-byte prefix with `total_size` set to
    /// `total_size` and `data_size` set to `part_body`'s size, then those bytes.
    fn encode_one_part(
        tx: &Transaction<impl Kind<Type = Opcode>>,
        total_size: u32,
        part_body: &[u8],
    ) -> BytesMut {
        let flag = 0;
        let is_reply = 0;
        let part = VecWriter::with_capacity(TransactionHeader::LEN + part_body.len())
            .u8(flag)
            .u8(is_reply)
            .u16(u16::from(tx.opcode()))
            .u32(tx.id())
            .u32(tx.is_error().into())
            .u32(total_size)
            .u32(part_body.len().try_into().unwrap())
            .bytes(part_body)
            .finish();
        BytesMut::from(Bytes::from(part))
    }

    /// Encodes `tx` as raw wire bytes split into several parts (each with
    /// its own 20-byte prefix), `total_size` set to the whole body's size and
    /// `data_size` set to that part's own chunk size, the way openline's
    /// transport splits a transaction across `SetSessionSendSize`.
    fn encode_as_parts<'a>(
        tx: &Transaction<impl Kind<FieldState = Built<'a>, Type = Opcode>>,
        chunk_sizes: &[usize],
    ) -> BytesMut {
        let encoding = hotline_proto::text_encoding::DEFAULT;
        let whole = tx.encode(encoding).unwrap();
        let body = &whole[TransactionHeader::LEN..];
        assert_eq!(
            body.len(),
            chunk_sizes.iter().sum::<usize>(),
            "chunk_sizes must cover the whole body"
        );
        let total_size = body.len() as u32;

        let mut buf = BytesMut::new();
        let mut offset = 0;
        for &size in chunk_sizes {
            let part = encode_one_part(tx, total_size, &body[offset..offset + size]);
            buf.extend_from_slice(&part);
            offset += size;
        }
        buf
    }

    /// A bodyless 20-byte prefix with `total_size` and `data_size` set literally, for
    /// the decoder's size guard.
    fn encode_prefix_with_sizes(total_size: u32, data_size: u32) -> BytesMut {
        let flag = 0;
        let is_reply = 0;
        let r#type = u16::from(Opcode::Login);
        let id = 1;
        let error = 0;
        let prefix = VecWriter::with_capacity(TransactionHeader::LEN)
            .u8(flag)
            .u8(is_reply)
            .u16(r#type)
            .u32(id)
            .u32(error)
            .u32(total_size)
            .u32(data_size)
            .finish();
        BytesMut::from(Bytes::from(prefix))
    }

    #[test]
    fn reassembles_a_transaction_split_across_two_parts() {
        let encoding = hotline_proto::text_encoding::DEFAULT;
        let tx = Transaction::request(
            Opcode::Login,
            vec![
                Field::string(FieldId::UserName, "RustHL"),
                Field::string(FieldId::Data, "a body long enough to split in two"),
            ],
        );
        let whole_body_len = tx.encode(encoding).unwrap().len() - TransactionHeader::LEN;
        let split_at = whole_body_len / 2;
        let both_parts = encode_as_parts(&tx, &[split_at, whole_body_len - split_at]);
        let first_part_len = TransactionHeader::LEN + split_at;

        let mut codec = TransactionCodec::for_server(EncodingHandle::default());
        let mut buf = BytesMut::from(&both_parts[..first_part_len]);
        assert!(
            codec.decode(&mut buf).unwrap().is_none(),
            "must not decode after only the first part"
        );
        buf.extend_from_slice(&both_parts[first_part_len..]);
        let decoded = codec
            .decode(&mut buf)
            .unwrap()
            .expect("second part completes the transaction");

        assert_eq!(decoded.id(), tx.id());
        assert_eq!(
            decoded.field(FieldId::UserName).unwrap().as_string(),
            "RustHL"
        );
        assert_eq!(
            decoded.field(FieldId::Data).unwrap().as_string(),
            "a body long enough to split in two"
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn reassembled_transaction_decodes_identically_to_the_same_transaction_sent_whole() {
        let encoding = hotline_proto::text_encoding::DEFAULT;
        let mut client = TransactionCodec::for_client(encoding.into());
        let tx = Transaction::request(
            Opcode::Login,
            vec![Field::string(FieldId::Data, "split vs whole")],
        )
        .with_next_id(&mut client.next_id);
        let whole_body_len = tx.encode(encoding).unwrap().len() - TransactionHeader::LEN;
        let mut server = TransactionCodec::for_server(encoding.into());

        let mut whole_buf = BytesMut::new();
        client.encode(tx.clone(), &mut whole_buf).unwrap();
        let from_whole = server.decode(&mut whole_buf).unwrap().unwrap();

        let both_parts = encode_as_parts(&tx, &[1, whole_body_len - 1]);
        let first_part_len = TransactionHeader::LEN + 1;
        let mut split_buf = BytesMut::from(&both_parts[..first_part_len]);
        assert!(server.decode(&mut split_buf).unwrap().is_none());
        split_buf.extend_from_slice(&both_parts[first_part_len..]);
        let from_split = server.decode(&mut split_buf).unwrap().unwrap();

        // `Transaction` has no `Debug` impl, so compare field by field.
        assert_eq!(from_whole.id(), from_split.id());
        assert_eq!(from_whole.is_error(), from_split.is_error());
        assert_eq!(
            from_whole.field(FieldId::Data).unwrap().as_string(),
            from_split.field(FieldId::Data).unwrap().as_string()
        );
    }

    #[test]
    fn rejects_a_declared_len_above_the_cap() {
        let oversized = SERVER_MAX_TRANSACTION_LEN + 1;
        let mut buf = encode_prefix_with_sizes(oversized, oversized);

        let mut codec = TransactionCodec::for_server(EncodingHandle::default());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::TooLarge { len, max }
            if len == oversized && max == SERVER_MAX_TRANSACTION_LEN));
    }

    #[test]
    fn reports_the_part_size_that_broke_the_cap() {
        let oversized = SERVER_MAX_TRANSACTION_LEN + 1;
        let mut buf = encode_prefix_with_sizes(16, oversized);

        let mut codec = TransactionCodec::for_server(EncodingHandle::default());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::TooLarge { len, .. } if len == oversized));
    }

    /// A client's cap is the transport default, not the server's own
    /// tighter override, so a reply over 512 KB must still decode.
    #[test]
    fn a_client_accepts_a_len_above_the_server_cap() {
        let big = SERVER_MAX_TRANSACTION_LEN + 1;
        let mut buf = encode_prefix_with_sizes(big, big);

        let mut codec = TransactionCodec::for_client(EncodingHandle::default());
        assert!(
            codec.decode(&mut buf).unwrap().is_none(),
            "body still pending"
        );

        let over = CLIENT_MAX_TRANSACTION_LEN + 1;
        let mut buf = encode_prefix_with_sizes(over, over);
        let mut codec = TransactionCodec::for_client(EncodingHandle::default());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::TooLarge { max, .. }
            if max == CLIENT_MAX_TRANSACTION_LEN));
    }

    #[test]
    fn rejects_a_zero_len_with_a_non_zero_len2() {
        let mut buf = encode_prefix_with_sizes(0, 16);

        let mut codec = TransactionCodec::for_server(EncodingHandle::default());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::ZeroLength));
    }

    #[test]
    fn rejects_a_zero_len2() {
        let mut buf = encode_prefix_with_sizes(16, 0);

        let mut codec = TransactionCodec::for_server(EncodingHandle::default());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::ZeroLength));
    }

    #[test]
    fn a_whole_transaction_reusing_a_pending_trans_appends_to_that_partial() {
        let encoding = hotline_proto::text_encoding::DEFAULT;
        let tx = Transaction::request(
            Opcode::Login,
            vec![Field::string(FieldId::Data, "a body long enough to split")],
        );
        let whole = tx.encode(encoding).unwrap();
        let body = &whole[TransactionHeader::LEN..];

        let mut codec = TransactionCodec::for_server(EncodingHandle::default());
        let mut buf = encode_one_part(&tx, body.len() as u32, &body[..1]);
        assert!(
            codec.decode(&mut buf).unwrap().is_none(),
            "first part alone must not complete the transaction"
        );

        // The rest of the body, sent as a whole transaction reusing that id.
        let tail = &body[1..];
        let mut buf = encode_one_part(&tx, tail.len() as u32, tail);
        let decoded = codec
            .decode(&mut buf)
            .unwrap()
            .expect("appends to the pending partial and completes it");

        assert_eq!(decoded.id(), tx.id());
        assert_eq!(
            decoded.field(FieldId::Data).unwrap().as_string(),
            "a body long enough to split"
        );
        assert!(codec.partials.is_empty(), "no partial may be stranded");
        assert!(buf.is_empty());
    }

    #[test]
    fn rejects_too_many_concurrently_pending_partial_transactions() {
        let mut codec = TransactionCodec::for_server(EncodingHandle::default());

        let max = max_pending_partials(SERVER_MAX_TRANSACTION_LEN);
        for id in 0..max as u32 {
            let tx = Transaction::request(Opcode::Login, vec![]).with_id(id);
            let body_len = tx
                .encode(hotline_proto::text_encoding::DEFAULT)
                .unwrap()
                .len()
                - TransactionHeader::LEN;
            // A single-byte first part, leaving the rest pending forever.
            let mut buf = encode_as_parts(&tx, &[1, body_len - 1]);
            let mut part1 = buf.split_to(TransactionHeader::LEN + 1);
            assert!(
                codec.decode(&mut part1).unwrap().is_none(),
                "first part alone must not complete the transaction"
            );
        }

        // One more distinct id, past the cap, must be rejected outright.
        let tx = Transaction::request(Opcode::Login, vec![]).with_id(max as u32);
        let body_len = tx
            .encode(hotline_proto::text_encoding::DEFAULT)
            .unwrap()
            .len()
            - TransactionHeader::LEN;
        let mut buf = encode_as_parts(&tx, &[1, body_len - 1]);
        let mut part1 = buf.split_to(TransactionHeader::LEN + 1);

        let err = codec.decode(&mut part1).unwrap_err();
        assert!(matches!(err, CodecError::TooManyPendingPartials { max: m } if m == max));
    }
}
