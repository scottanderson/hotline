//! A `Transaction` is one complete message on the wire: a fixed-size
//! prefix (opcode, transaction ID, error flag, two length fields),
//! followed by a field count, followed by the fields themselves.
//!
//! ```text
//!  off  size  field      meaning
//!   0    1    flag       reserved, 0
//!   1    1    is_reply   nonzero on a reply
//!   2    2    type       opcode (see crate::opcode), 0 on a reply
//!   4    4    id         transaction ID
//!   8    4    error      bit 0 = error; rest reserved/unused on the wire
//!  12    4    total_size total size across every part of a split transaction
//!  16    4    data_size  count below plus every field's bytes, this frame only
//!  20    2    count      number of field chunks that follow (== fields.len())
//!  22    …    fields     `count` back-to-back `Field` chunks: tag(2) len(2) data(len)
//! ```
//!
//! `Transaction` holds `opcode`, `id`, `error`, and `fields`; `total_size`/`data_size`
//! aren't kept since [`Transaction::encode`] recomputes them from `fields`
//! every time. `count` isn't stored either; it's always `fields.len()`.
//!
//! Streaming decode needs `data_size` *before* the fields are readable, so
//! [`TransactionHeader`] holds just the raw prefix. Reading proceeds
//! [`TransactionHeader::decode`], then
//! [`TransactionHeader::finish_decode`] once the body bytes are in hand,
//! producing the real `Transaction`.
//!
//! The wire's `type` value is resolved into a [`TransactionType`] once,
//! at decode time, and stored under `r#type`. A transaction's [`Kind`]
//! tells what it stores there: a [`Request`] stores its [`Opcode`], and a
//! [`Reply`] stores nothing.

use std::borrow::Cow;
use std::fmt;

mod header;
mod kind;
mod trans_counter;
pub use header::TransactionHeader;
pub use kind::{AnyKind, Kind, Reply, Request};
pub use trans_counter::TransCounter;

use crate::Access;
use crate::error::{ProtoError, Result};
use crate::field::FieldId;
use crate::field::{Built, Field, FieldList, Received};
use crate::opcode::{Opcode, TransactionType};
use crate::text_encoding::Encoding;
use crate::types::{FileNameWithInfo, HlPath, UserFlags, UserNameWithInfo};
use crate::wire::{ArrayWriter, Placeholder};

/// A complete transaction: fixed fields plus its field list. `fields.len()`
/// *is* the wire's `count`; there is no separate count to keep in sync.
/// Assumes a single-part transaction (`total_size == data_size` on the wire); see the
/// [module docs](self) for `total_size`/`data_size` and [`TransactionHeader`].
///
/// A [`Built`] transaction is one to send. A [`Received`] transaction was
/// read off the wire. A built transaction gets its encoding at
/// [`Transaction::encode`]. A received one keeps the encoding it was read
/// with.
///
/// `K` is what the transaction is known to be. Only a received [`Request`]
/// has a [`Transaction::reply`].
#[derive(Clone, PartialEq, Eq)]
pub struct Transaction<S = Built<'static>, K: Kind = AnyKind> {
    /// The decoded wire `type` value. See the [module docs](self) for details.
    r#type: K::Type,
    /// Transaction ID: set by the sender on a request, echoed on the reply.
    /// On a built transaction that is not a reply, `0` means not set, until
    /// [`Transaction::with_next_id`] sets it.
    id: u32,
    /// Bit 0 is the error flag; the rest is reserved on the wire.
    error: u32,
    /// The fields themselves.
    pub fields: FieldList<S>,
}

impl<'a> Transaction<Built<'a>, Request> {
    /// Build a request transaction from a set of fields.
    pub const fn request(opcode: Opcode, fields: Vec<Field<Built<'a>>>) -> Self {
        Self {
            r#type: opcode,
            id: 0,
            error: 0,
            fields: FieldList::new(fields),
        }
    }

    /// Build a server-initiated transaction.
    pub const fn push(opcode: Opcode, fields: Vec<Field<Built<'a>>>) -> Self {
        Self::request(opcode, fields)
    }

    /// This transaction with `id`. A codec gives a transaction that is not
    /// a reply its own ID when it encodes it.
    #[cfg(any(test, feature = "test-util"))]
    pub const fn with_id(mut self, id: u32) -> Self {
        self.id = id;
        self
    }

    /// This request with the next `id` of `counter`.
    pub const fn with_next_id(mut self, counter: &mut TransCounter) -> Self {
        self.id = counter.next_trans();
        self
    }
}

impl<'a> Transaction<Built<'a>> {
    /// Give this transaction the next `id` of `counter`, unless it is a
    /// reply.
    pub const fn with_next_id(mut self, counter: &mut TransCounter) -> Self {
        if let TransactionType::Request(_) = self.r#type {
            self.id = counter.next_trans();
        }
        self
    }
}

impl<'a, K: Kind> Transaction<Built<'a>, K> {
    /// Append the full transaction to `out`: 20-byte fixed prefix, then
    /// [`FieldList::encode`]'s output as the body.
    ///
    /// Fails if `fields.len()` or any field's data exceeds a `u16`
    /// (65535), reachable with attacker-controlled input. On `Err`, `out`
    /// keeps its length from before the call.
    pub fn encode_into(&self, encoding: &'static Encoding, out: &mut Vec<u8>) -> Result<()> {
        let start = out.len();
        let prefix = Placeholder::new(out);
        let body_start = out.len();
        if let Err(e) = FieldList::encode_into(&self.fields, encoding, out) {
            out.truncate(start);
            return Err(e);
        }
        let body_len = out.len().saturating_sub(body_start);
        let Ok(len) = u32::try_from(body_len) else {
            out.truncate(start);
            return Err(ProtoError::TooLong {
                what: "fields len",
                len: body_len,
            });
        };
        let flag = 0;
        let (is_reply, r#type) = match self.r#type() {
            TransactionType::Reply => (true, 0),
            TransactionType::Request(opcode) => (false, u16::from(opcode)),
        };
        let header = ArrayWriter::<{ TransactionHeader::LEN }>::new()
            .u8(flag)
            .u8(is_reply.into())
            .u16(r#type)
            .u32(self.id)
            .u32(self.error)
            .u32(len)
            .u32(len)
            .finish();
        prefix.fill(out, header);
        Ok(())
    }

    /// The bytes that [`Transaction::encode_into`] appends, in a new `Vec`.
    pub fn encode(&self, encoding: &'static Encoding) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.encode_into(encoding, &mut out)?;
        Ok(out)
    }

    /// This transaction as a peer reads it after [`Transaction::encode`]
    /// with `encoding`.
    pub fn received(&self, encoding: &'static Encoding) -> Transaction<Received, K> {
        Transaction {
            r#type: self.r#type,
            id: self.id,
            error: self.error,
            fields: self.fields.received(encoding),
        }
    }
}

impl<S, K: Kind> Transaction<S, K> {
    /// This transaction's type.
    pub fn r#type(&self) -> TransactionType {
        K::transaction_type(self.r#type)
    }

    /// `true` if this transaction is a reply.
    pub fn is_reply(&self) -> bool {
        matches!(self.r#type(), TransactionType::Reply)
    }

    /// `true` if bit 0 of `error` is set.
    pub const fn is_error(&self) -> bool {
        self.error & 1 != 0
    }

    /// The transaction ID: client-assigned and nonzero on a request,
    /// echoed back on the matching reply.
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Find the first field with the given ID, if present.
    pub fn field(&self, id: FieldId) -> Option<&Field<S>> {
        self.fields.field(id)
    }

    /// Find all fields with the given ID.
    pub fn fields(&self, id: FieldId) -> impl Iterator<Item = &Field<S>> {
        self.fields.fields(id)
    }
}

impl<S> Transaction<S, Request> {
    /// This request's opcode.
    pub const fn opcode(&self) -> Opcode {
        self.r#type
    }
}

impl<S> From<Transaction<S, Request>> for Transaction<S> {
    fn from(tx: Transaction<S, Request>) -> Self {
        Self {
            r#type: TransactionType::Request(tx.r#type),
            id: tx.id,
            error: tx.error,
            fields: tx.fields,
        }
    }
}

impl<S> TryFrom<Transaction<S>> for Transaction<S, Request> {
    /// The transaction, a reply.
    type Error = Transaction<S, Reply>;

    fn try_from(tx: Transaction<S>) -> std::result::Result<Self, Self::Error> {
        let Transaction {
            r#type,
            id,
            error,
            fields,
        } = tx;
        match r#type {
            TransactionType::Request(opcode) => Ok(Transaction {
                r#type: opcode,
                id,
                error,
                fields,
            }),
            TransactionType::Reply => Err(Transaction {
                r#type: (),
                id,
                error,
                fields,
            }),
        }
    }
}

impl Transaction<Received, Request> {
    /// Build a reply to this request transaction, carrying `fields`.
    pub const fn reply(&self, fields: Vec<Field>) -> Transaction {
        Transaction {
            r#type: TransactionType::Reply,
            id: self.id,
            error: 0,
            fields: FieldList::new(fields),
        }
    }

    /// Build an error reply to this (request) transaction: the error flag
    /// set and a [`myField_ErrorText`] (100) field carrying `message`.
    /// [`myField_ErrorText`] (100) is server-only, only a server ever sends
    /// one of these.
    ///
    /// [`myField_ErrorText`]: crate::FieldId::ErrorText
    pub fn reply_error(&self, message: impl Into<Cow<'static, str>>) -> Transaction {
        Transaction {
            r#type: TransactionType::Reply,
            id: self.id,
            error: 1,
            fields: FieldList::new(vec![Field::string(FieldId::ErrorText, message)]),
        }
    }
}

impl<K: Kind> Transaction<Received, K> {
    /// `id`'s field as text, if present.
    pub fn string(&self, id: FieldId) -> Option<String> {
        self.fields.string(id)
    }

    /// `id`'s field as text plus its byte length, if present.
    /// See [`Field::as_string_len`].
    pub fn string_len(&self, id: FieldId) -> Option<(String, usize)> {
        self.fields.string_len(id)
    }

    /// The first [`myField_UserNameWithInfo`] (300) field, decoded (`None` if
    /// absent, `Some(Err(_))` if malformed).
    ///
    /// [`myField_UserNameWithInfo`]: crate::FieldId::UserNameWithInfo
    pub fn user_list_entry(&self) -> Option<Result<UserNameWithInfo>> {
        self.field(FieldId::UserNameWithInfo)
            .map(|f| UserNameWithInfo::decode(f.as_bytes(), f.encoding()))
    }

    /// Every [`myField_UserNameWithInfo`] (300) field, decoded; fails on the
    /// first that doesn't decode.
    ///
    /// [`myField_UserNameWithInfo`]: crate::FieldId::UserNameWithInfo
    pub fn user_list_entries(&self) -> Result<Vec<UserNameWithInfo>> {
        self.fields(FieldId::UserNameWithInfo)
            .map(|f| UserNameWithInfo::decode(f.as_bytes(), f.encoding()))
            .collect()
    }

    /// One user from separate fields: [`myField_UserID`] (103),
    /// [`myField_UserIconID`] (104), [`myField_UserFlags`] (112), and
    /// [`myField_UserName`] (102). `None` without a user ID.
    ///
    /// [`myField_UserID`]: crate::FieldId::UserID
    /// [`myField_UserIconID`]: crate::FieldId::UserIconID
    /// [`myField_UserFlags`]: crate::FieldId::UserFlags
    /// [`myField_UserName`]: crate::FieldId::UserName
    pub fn user_entry(&self) -> Option<UserNameWithInfo> {
        Some(UserNameWithInfo {
            user_id: self.field(FieldId::UserID).map(Field::as_u16)?,
            icon: self.icon().unwrap_or_default(),
            flags: self
                .field(FieldId::UserFlags)
                .map(Field::as_u16)
                .map_or_else(UserFlags::empty, UserFlags::from_bits_retain),
            name: self.name().unwrap_or_default().into(),
        })
    }

    /// Every [`myField_FileNameWithInfo`] (200) field, decoded; fails on the
    /// first that doesn't decode.
    ///
    /// [`myField_FileNameWithInfo`]: crate::FieldId::FileNameWithInfo
    pub fn file_list_entries(&self) -> Result<Vec<FileNameWithInfo>> {
        self.fields(FieldId::FileNameWithInfo)
            .map(|f| FileNameWithInfo::decode(f.as_bytes(), f.encoding()))
            .collect()
    }

    /// A path field, [`myField_FilePath`] (202) or [`myField_FileNewPath`] (212),
    /// decoded.
    ///
    /// [`myField_FilePath`]: crate::FieldId::FilePath
    /// [`myField_FileNewPath`]: crate::FieldId::FileNewPath
    pub fn file_path(&self, id: FieldId) -> Option<Result<HlPath>> {
        self.field(id)
            .map(|f| HlPath::decode(f.as_bytes(), f.encoding()))
    }

    /// The [`myField_UserLogin`] (105) field, deobfuscated, if present.
    ///
    /// [`myField_UserLogin`]: crate::FieldId::UserLogin
    pub fn login(&self) -> Option<String> {
        self.field(FieldId::UserLogin)
            .map(Field::as_deobfuscated_string)
    }

    /// The [`myField_UserPassword`] (106) field, deobfuscated, if present.
    ///
    /// [`myField_UserPassword`]: crate::FieldId::UserPassword
    pub fn password(&self) -> Option<String> {
        self.field(FieldId::UserPassword)
            .map(Field::as_deobfuscated_string)
    }

    /// The [`myField_UserName`] (102) field, if present.
    ///
    /// [`myField_UserName`]: crate::FieldId::UserName
    pub fn name(&self) -> Option<String> {
        self.string(FieldId::UserName)
    }

    /// The [`myField_UserIconID`] (104) field, if present.
    ///
    /// [`myField_UserIconID`]: crate::FieldId::UserIconID
    pub fn icon(&self) -> Option<u16> {
        self.field(FieldId::UserIconID).map(Field::as_u16)
    }

    /// The [`myField_NewsPath`] (325) field, decoded.
    ///
    /// [`myField_NewsPath`]: crate::FieldId::NewsPath
    pub fn news_path(&self) -> Option<Result<HlPath>> {
        self.file_path(FieldId::NewsPath)
    }

    /// The [`myField_NewsArtID`] (326) field, if present.
    ///
    /// [`myField_NewsArtID`]: crate::FieldId::NewsArtID
    pub fn news_article_id(&self) -> Option<u32> {
        self.field(FieldId::NewsArtID).map(Field::as_u32)
    }

    /// The [`myField_NewsCatName`] (322) field, if present.
    ///
    /// [`myField_NewsCatName`]: crate::FieldId::NewsCatName
    pub fn news_category_name(&self) -> Option<String> {
        self.string(FieldId::NewsCatName)
    }

    /// The [`myField_NewsArtTitle`] (328) field, if present.
    ///
    /// [`myField_NewsArtTitle`]: crate::FieldId::NewsArtTitle
    pub fn news_article_title(&self) -> Option<String> {
        self.string(FieldId::NewsArtTitle)
    }

    /// The [`myField_NewsArtDataFlav`] (327) field, if present.
    ///
    /// [`myField_NewsArtDataFlav`]: crate::FieldId::NewsArtDataFlav
    pub fn news_article_flavor(&self) -> Option<String> {
        self.string(FieldId::NewsArtDataFlav)
    }

    /// The [`myField_NewsArtFlags`] (334) field, if present.
    ///
    /// [`myField_NewsArtFlags`]: crate::FieldId::NewsArtFlags
    pub fn news_article_flags(&self) -> Option<u32> {
        self.field(FieldId::NewsArtFlags).map(Field::as_u32)
    }

    /// The [`myField_NewsArtRecurseDel`] (337) field: whether a delete
    /// should recurse into child articles.
    ///
    /// [`myField_NewsArtRecurseDel`]: crate::FieldId::NewsArtRecurseDel
    pub fn news_article_recurse_delete(&self) -> bool {
        self.field(FieldId::NewsArtRecurseDel)
            .map(Field::as_u32)
            .unwrap_or(0)
            != 0
    }

    /// The [`myField_NewsArtData`] (333) field's raw bytes, if present.
    ///
    /// [`myField_NewsArtData`]: crate::FieldId::NewsArtData
    pub fn news_article_data(&self) -> Option<Vec<u8>> {
        self.field(FieldId::NewsArtData)
            .map(|f| f.as_bytes().to_vec())
    }

    /// The [`myField_UserAccess`] (110) field, if present, with each bit
    /// kept, also a bit that no flag defines.
    ///
    /// [`myField_UserAccess`]: crate::FieldId::UserAccess
    pub fn access(&self) -> Option<Access> {
        self.field(FieldId::UserAccess)
            .and_then(Field::as_u64)
            .map(Access::from_bits_retain)
    }

    /// The [`myField_Vers`] (160) field, if present.
    ///
    /// [`myField_Vers`]: crate::FieldId::Vers
    pub fn client_version(&self) -> Option<u16> {
        self.field(FieldId::Vers).map(Field::as_u16)
    }
}

impl Transaction<Received> {
    /// Decode a complete, single-part transaction (prefix + body) from
    /// one contiguous buffer.
    pub fn decode(buf: &[u8], encoding: &'static Encoding) -> Result<Self> {
        let prefix: &[u8; TransactionHeader::LEN] = buf
            .get(..TransactionHeader::LEN)
            .map(TryInto::try_into)
            .and_then(std::result::Result::ok)
            .ok_or(ProtoError::UnexpectedEof {
                needed: TransactionHeader::LEN,
                available: buf.len(),
            })?;
        let header = TransactionHeader::decode(prefix);
        let body_end = (header.data_size() as usize).saturating_add(TransactionHeader::LEN);
        let body = buf
            .get(TransactionHeader::LEN..body_end)
            .ok_or(ProtoError::UnexpectedEof {
                needed: body_end,
                available: buf.len(),
            })?;
        header.finish_decode(body, encoding)
    }
}

impl<S: fmt::Debug, K: Kind> fmt::Debug for Transaction<S, K> {
    /// Looks each field's name up via [`crate::field::FieldId`].
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Transaction");
        out.field("type", &self.r#type());
        if self.id != 0 {
            out.field("id", &self.id);
        }
        if self.error != 0 {
            out.field("error", &self.error);
        }
        out.field(
            "fields",
            &self
                .fields
                .iter()
                .map(|field| (field.id, field.id.original_name(), field))
                .collect::<Vec<_>>(),
        )
        .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::FieldId;
    use crate::opcode::Opcode;
    use crate::text_encoding;

    /// A header with `flag` and `is_reply` before the 16-bit `opcode`.
    fn header(flag: u8, is_reply: u8, opcode: Opcode) -> TransactionHeader {
        let mut prefix = [0; TransactionHeader::LEN];
        prefix[0] = flag;
        prefix[1] = is_reply;
        prefix[2..4].copy_from_slice(&u16::from(opcode).to_be_bytes());
        TransactionHeader::decode(&prefix)
    }

    #[test]
    fn header_decode_does_not_read_the_flag_byte() {
        let header = header(1, 0, Opcode::ChatMsg);
        assert_eq!(
            TransactionType::from(&header),
            TransactionType::Request(Opcode::ChatMsg)
        );
    }

    #[test]
    fn header_decode_reads_any_reply_byte_as_a_reply() {
        for is_reply in [1, 0xFF] {
            let header = header(0, is_reply, Opcode::Login);
            assert_eq!(TransactionType::from(&header), TransactionType::Reply);
        }
    }

    #[test]
    fn header_decode_keeps_an_unrecognized_opcode() {
        let header = header(0, 0, Opcode::from(0xDEAD));
        assert_eq!(
            TransactionType::from(&header),
            TransactionType::Request(Opcode::Unknown(0xDEAD))
        );
    }

    #[test]
    fn prefix_is_20_bytes_full_frame_is_more() {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(Opcode::KeepConnectionAlive, vec![]);
        assert_eq!(TransactionHeader::LEN, 20);
        // Full wire output is prefix(20) + count(2) + fields(0 here).
        assert_eq!(
            tx.encode(encoding).unwrap().len(),
            TransactionHeader::LEN + 2
        );
    }

    #[test]
    fn field_count_is_never_stored_only_derived() {
        let encoding = text_encoding::DEFAULT;
        for n in [0, 1, 5] {
            let fields = (0..n)
                .map(|i| Field::string(FieldId::Data, format!("msg{i}")))
                .collect::<Vec<_>>();
            let tx = Transaction::request(Opcode::ChatSend, fields);
            let decoded = Transaction::decode(&tx.encode(encoding).unwrap(), encoding).unwrap();
            assert_eq!(decoded.fields.len(), n);
        }
    }

    #[test]
    fn transaction_round_trips() {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(
            Opcode::Login,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "guest"),
                Field::obfuscated_string(FieldId::UserPassword, ""),
                Field::u16(FieldId::Vers, 151),
            ],
        );
        let bytes = tx.encode(encoding).unwrap();
        let prefix: [u8; TransactionHeader::LEN] =
            bytes[..TransactionHeader::LEN].try_into().unwrap();
        let header = TransactionHeader::decode(&prefix);
        assert_eq!(
            bytes.len(),
            TransactionHeader::LEN + header.data_size() as usize,
            "data_size() must equal count(2) + all field bytes"
        );

        let decoded = Transaction::decode(&bytes, encoding).unwrap();
        // A decoded field holds bytes, so compare interpreted values.
        assert_eq!(decoded.id, tx.id);
        assert_eq!(decoded.fields.len(), tx.fields.len());
        assert_eq!(
            decoded
                .field(FieldId::UserLogin)
                .map(|f| f.as_deobfuscated_string())
                .as_deref(),
            Some("guest")
        );
    }

    #[test]
    fn streaming_decode_matches_one_shot_decode() {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, "hello")],
        );
        let bytes = tx.encode(encoding).unwrap();

        let prefix: [u8; TransactionHeader::LEN] =
            bytes[..TransactionHeader::LEN].try_into().unwrap();
        let header = TransactionHeader::decode(&prefix);
        let body =
            &bytes[TransactionHeader::LEN..TransactionHeader::LEN + header.data_size() as usize];
        let streamed = header.finish_decode(body, encoding).unwrap();

        assert_eq!(streamed, Transaction::decode(&bytes, encoding).unwrap());
    }

    /// `bytes` decoded in the default encoding.
    fn decoded(bytes: &[u8]) -> Transaction<Received> {
        Transaction::decode(bytes, text_encoding::DEFAULT).unwrap()
    }

    #[test]
    fn try_from_gives_a_request_its_opcode() {
        let bytes = Transaction::request(Opcode::Login, vec![])
            .with_id(42)
            .encode(text_encoding::DEFAULT)
            .unwrap();
        let request = Transaction::<Received, Request>::try_from(decoded(&bytes)).unwrap();
        assert_eq!(request.opcode(), Opcode::Login);
        assert_eq!(request.id(), 42);
    }

    #[test]
    fn try_from_gives_back_a_reply() {
        let bytes = Transaction::request(Opcode::Login, vec![])
            .with_id(42)
            .received(text_encoding::DEFAULT)
            .reply(vec![])
            .encode(text_encoding::DEFAULT)
            .unwrap();
        let reply = Transaction::<Received, Request>::try_from(decoded(&bytes)).unwrap_err();
        assert_eq!(reply.r#type(), TransactionType::Reply);
        assert_eq!(reply.id(), 42);
    }

    #[test]
    fn reply_carries_task_reply_sentinel_not_zero() {
        let request = Transaction::request(Opcode::KeepConnectionAlive, vec![])
            .with_id(42)
            .received(text_encoding::DEFAULT);
        let tx = request.reply(vec![]);
        assert_eq!(tx.r#type(), TransactionType::Reply);
        assert!(tx.is_reply());
    }

    #[test]
    fn error_reply_shape() {
        let encoding = text_encoding::DEFAULT;
        let request = Transaction::request(Opcode::KeepConnectionAlive, vec![])
            .with_id(42)
            .received(encoding);
        let tx = request.reply_error("nope");
        assert_eq!(tx.id, 42);
        assert!(tx.is_error());
        assert!(tx.is_reply());
        assert_eq!(
            tx.received(encoding).string(FieldId::ErrorText).unwrap(),
            "nope"
        );
    }

    /// Two fields individually within the u16 limit, combined into one
    /// relayed field that isn't; `encode()` must fail, not truncate.
    #[test]
    fn oversized_relay_field_fails_to_encode_instead_of_corrupting_the_wire() {
        let encoding = text_encoding::DEFAULT;
        let long_nick = "n".repeat(60_000);
        let long_message = "m".repeat(60_000);
        let relay = format!("{long_nick}: {long_message}");
        assert!(relay.len() > u16::MAX as usize);

        let tx = Transaction::push(Opcode::ChatMsg, vec![Field::string(FieldId::Data, relay)]);
        assert!(matches!(
            tx.encode(encoding),
            Err(ProtoError::TooLong {
                what: "field data",
                ..
            })
        ));
    }

    #[test]
    fn encode_into_keeps_out_when_a_later_field_fails() {
        let tx = Transaction::push(
            Opcode::ChatMsg,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::bytes(FieldId::Data, vec![0u8; 65536]),
            ],
        );
        let mut out = vec![1, 2];
        assert!(tx.encode_into(text_encoding::DEFAULT, &mut out).is_err());
        assert_eq!(out, [1, 2]);
    }

    #[test]
    fn len2_includes_the_count_field_itself() {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(Opcode::ChatSend, vec![Field::string(FieldId::Data, "hi")]);
        let bytes = tx.encode(encoding).unwrap();
        let prefix: [u8; TransactionHeader::LEN] =
            bytes[..TransactionHeader::LEN].try_into().unwrap();
        let header = TransactionHeader::decode(&prefix);
        let field_bytes = 4 + 2; // one field header + "hi"
        assert_eq!(header.data_size(), field_bytes + 2);
    }

    #[test]
    fn transaction_debug_shows_known_field_names_regardless_of_direction() {
        let request = Transaction::request(
            Opcode::SetFileInfo,
            vec![Field::string(FieldId::FileNewName, "new.txt")],
        );
        let request_debug = format!("{request:?}");
        assert!(request_debug.contains("myField_FileNewName"));
        assert!(!request_debug.contains("(unrecognized field id)"));

        let reply = request.received(text_encoding::DEFAULT).reply_error("boom");
        let reply_debug = format!("{reply:?}");
        assert!(reply_debug.contains("myField_ErrorText"));
        assert!(!reply_debug.contains("(unrecognized field id)"));
    }
}
