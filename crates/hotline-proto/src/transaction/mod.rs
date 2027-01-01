//! A `Transaction` is one complete message on the wire: a fixed-size
//! prefix (opcode, transaction ID, error code, two length fields),
//! followed by a field count, followed by the fields themselves.
//!
//! ```text
//!  off  size  field      meaning
//!   0    1    flag       reserved, 0
//!   1    1    is_reply   nonzero on a reply
//!   2    2    type       opcode (see crate::opcode), 0 on a reply
//!   4    4    id         transaction ID
//!   8    4    error      nonzero on an error reply
//!  12    4    total_size total size across every part of a split transaction
//!  16    4    data_size  count below plus every field's bytes, this frame only
//!  20    2    count      number of field chunks that follow (== fields.len())
//!  22    …    fields     `count` back-to-back `Field` chunks: tag(2) len(2) data(len)
//! ```
//!
//! `Transaction` holds `opcode`, `id`, `error`, and `fields`.
//! [`Transaction::try_encode`] computes `total_size`, `data_size` and
//! `count` from `fields`.
//!
//! Streaming decode needs `data_size` *before* the fields are readable, so
//! [`TransactionHeader`] holds just the raw prefix. Reading proceeds
//! [`TransactionHeader::decode`], then
//! [`TransactionHeader::finish_decode`] once the body bytes are in hand,
//! producing the real `Transaction`.
//!
//! The wire's `type` value is read once, at decode time, and stored
//! under `r#type`. A transaction's [`Kind`] tells what it stores there:
//! a request stores its [`Opcode`], and a reply stores nothing.
//! The kind also tells if it stores an `id` and an `error`: an
//! [`OutgoingRequest`] stores no `id`, and a request stores no `error`.

use std::borrow::Cow;
use std::fmt;

mod encode;
mod header;
mod incoming;
mod kind;
mod outgoing;
mod trans_counter;
pub use header::TransactionHeader;
pub use incoming::Incoming;
use kind::sealed::{WireType, WireU32};
pub use kind::{
    IncomingReply, IncomingRequest, Kind, OutgoingReply, OutgoingRequest, StampedRequest,
};
pub use outgoing::Outgoing;
pub use trans_counter::TransCounter;

use crate::TryEncode;
use crate::consts::Access;
use crate::error::{ProtoError, Result};
use crate::field::FieldId;
use crate::field::{Built, Field, Fields, Received};
use crate::opcode::Opcode;
use crate::types::{FileNameWithInfo, HlPath, UserFlags, UserNameWithInfo};
use crate::wire::{Placeholder, TextWriter, Writer};

/// A complete transaction: fixed fields plus its field list. Assumes a
/// single-part transaction (`total_size == data_size` on the wire); see
/// [`TransactionHeader`] for `total_size` and `data_size`.
///
/// A transaction to send has [`Built`] fields, and gets its encoding at
/// [`Transaction::try_encode`]. A transaction read off the wire has
/// [`Received`] fields, which keep the encoding they were read with.
///
/// `K` is what the transaction is known to be. Only an [`IncomingRequest`]
/// has a [`Transaction::reply`].
#[derive(Clone, PartialEq, Eq)]
pub struct Transaction<K: Kind> {
    /// The decoded wire `type` value. See the [module docs](self) for details.
    r#type: K::Type,
    /// Transaction ID: set by the sender on a request, echoed on the reply.
    /// An [`OutgoingRequest`] has none, until [`Transaction::with_next_id`]
    /// gives it an ID.
    id: K::Id,
    /// Nonzero on an error reply. A request has none.
    error: K::Error,
    /// The fields themselves.
    fields: Vec<Field<K::FieldState>>,
}

impl<'a> Transaction<OutgoingRequest<'a>> {
    /// This request's opcode.
    pub const fn opcode(&self) -> Opcode {
        self.r#type
    }

    /// Build a request transaction from a set of fields.
    pub const fn request(opcode: Opcode, fields: Vec<Field<Built<'a>>>) -> Self {
        Self {
            r#type: opcode,
            id: (),
            error: (),
            fields,
        }
    }

    /// This request with `id`.
    #[cfg(any(test, feature = "test-util"))]
    pub fn with_id(self, id: u32) -> Transaction<StampedRequest<'a>> {
        Transaction {
            r#type: self.r#type,
            id,
            error: (),
            fields: self.fields,
        }
    }

    /// This request with the next `id` of `counter`.
    pub fn with_next_id(self, counter: &mut TransCounter) -> Transaction<StampedRequest<'a>> {
        Transaction {
            r#type: self.r#type,
            id: counter.next_trans(),
            error: (),
            fields: self.fields,
        }
    }
}

impl<'a, K: Kind<FieldState = Built<'a>>> Transaction<K> {
    /// The body of [`TryEncode::try_encode_into`].
    pub(super) fn write_frame(&self, w: &mut TextWriter<'_>) -> Result<()> {
        let prefix = Placeholder::new(w.vec());
        Fields(&self.fields).try_encode_into(w)?;
        let len = prefix.body_len(w.vec());
        let len = u32::try_from(len).map_err(|_| ProtoError::TooLong {
            what: "fields len",
            len,
        })?;
        let header = TransactionHeader {
            is_reply: <K::Type as WireType>::IS_REPLY,
            r#type: self.r#type.to_wire(),
            id: self.id.to_wire(),
            error: self.error.to_wire(),
            total_size: len,
            data_size: len,
        };
        prefix.fill(w.vec(), header.encode());
        Ok(())
    }

    /// This transaction as a peer reads it after [`TryEncode::try_encode`]
    /// with `encoding`.
    #[cfg(any(test, feature = "test-util"))]
    pub fn received(
        &self,
        encoding: crate::text_encoding::Encoding,
    ) -> Result<Transaction<K::Incoming>> {
        let fields = Fields(&self.fields).received(encoding)?;
        Ok(Transaction {
            r#type: self.r#type,
            id: self.id.to_wire(),
            error: self.error,
            fields,
        })
    }
}

impl<K: Kind> Transaction<K> {
    /// Find the first field with the given ID, if present.
    pub fn field(&self, id: FieldId) -> Option<&Field<K::FieldState>> {
        Fields(&self.fields).field(id)
    }

    /// Find all fields with the given ID.
    pub fn fields(&self, id: FieldId) -> impl Iterator<Item = &Field<K::FieldState>> {
        Fields(&self.fields).fields(id)
    }

    /// All the fields, in wire order.
    pub const fn field_list(&self) -> &[Field<K::FieldState>] {
        self.fields.as_slice()
    }
}

impl<K: Kind<Id = u32>> Transaction<K> {
    /// The transaction ID: set by the sender of a request, and echoed on
    /// its reply.
    pub const fn id(&self) -> u32 {
        self.id
    }
}

impl<K: Kind<Error = u32>> Transaction<K> {
    /// `true` if `error` is nonzero.
    pub const fn is_error(&self) -> bool {
        self.error != 0
    }
}

impl Transaction<IncomingRequest> {
    /// This request's opcode.
    pub const fn opcode(&self) -> Opcode {
        self.r#type
    }

    /// Build a reply to this request transaction, carrying `fields`.
    pub const fn reply(&self, fields: Vec<Field>) -> Transaction<OutgoingReply> {
        Transaction {
            r#type: (),
            id: self.id,
            error: 0,
            fields,
        }
    }

    /// Build an error reply to this (request) transaction: the error flag
    /// set and a [`myField_ErrorText`] (100) field carrying `message`.
    /// [`myField_ErrorText`] (100) is server-only, only a server ever sends
    /// one of these.
    ///
    /// [`myField_ErrorText`]: crate::FieldId::ErrorText
    pub fn reply_error(&self, message: impl Into<Cow<'static, str>>) -> Transaction<OutgoingReply> {
        Transaction {
            r#type: (),
            id: self.id,
            error: 1,
            fields: vec![Field::string(FieldId::ErrorText, message)],
        }
    }
}

impl<K: Kind<FieldState = Received>> Transaction<K> {
    /// `id`'s field as text, if present.
    pub fn string(&self, id: FieldId) -> Option<String> {
        Fields(&self.fields).string(id)
    }

    /// `id`'s field as text, or `None` if it is absent or empty.
    pub fn non_empty_string(&self, id: FieldId) -> Option<String> {
        self.string(id).filter(|text| !text.is_empty())
    }

    /// `id`'s field as text plus the byte length of the text on the wire, if
    /// present.
    pub fn string_len(&self, id: FieldId) -> Option<(String, usize)> {
        Fields(&self.fields).string_len(id)
    }

    /// The [`myField_Data`] (101) bytes, empty if absent.
    ///
    /// [`myField_Data`]: crate::FieldId::Data
    pub fn data_bytes(&self) -> &[u8] {
        self.field(FieldId::Data)
            .map(Field::as_bytes)
            .unwrap_or_default()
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

impl<K: Kind> fmt::Debug for Transaction<K> {
    /// Looks each field's name up via [`crate::field::FieldId`].
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Transaction");
        if <K::Type as WireType>::IS_REPLY {
            out.field("type", &format_args!("reply"));
        } else {
            out.field("type", &self.r#type);
        }
        if self.id.to_wire() != 0 {
            out.field("id", &self.id);
        }
        if self.error.to_wire() != 0 {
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
    use anyhow::Context;

    use super::*;
    use crate::field::FieldId;
    use crate::opcode::Opcode;
    use crate::text_encoding;
    use crate::wire::{VecWriter, Writer};

    /// A transaction with no fields, decoded from a header with `flag` and
    /// `is_reply` before the 16-bit `opcode`.
    fn decode_empty(flag: u8, is_reply: u8, opcode: Opcode) -> anyhow::Result<Incoming> {
        let mut prefix = [0; TransactionHeader::LEN];
        prefix[0] = flag;
        prefix[1] = is_reply;
        prefix[2..4].copy_from_slice(&u16::from(opcode).to_be_bytes());
        let incoming =
            TransactionHeader::decode(&prefix).finish_decode(&[0, 0], text_encoding::DEFAULT)?;
        Ok(incoming)
    }

    #[test]
    fn non_empty_string_is_none_for_an_absent_or_empty_field() -> anyhow::Result<()> {
        let fields = vec![
            Field::string(FieldId::UserName, ""),
            Field::string(FieldId::Data, "hi"),
        ];
        let request = Transaction::request(Opcode::ChatMsg, fields)
            .with_id(1)
            .received(text_encoding::DEFAULT)?;
        assert_eq!(request.non_empty_string(FieldId::ChatSubject), None);
        assert_eq!(request.non_empty_string(FieldId::UserName), None);
        assert_eq!(request.non_empty_string(FieldId::Data), Some("hi".into()));
        Ok(())
    }

    #[test]
    fn header_decode_does_not_read_the_flag_byte() -> anyhow::Result<()> {
        let incoming = decode_empty(1, 0, Opcode::ChatMsg)?;
        assert_eq!(incoming.opcode(), Some(Opcode::ChatMsg));
        Ok(())
    }

    #[test]
    fn header_decode_reads_any_reply_byte_as_a_reply() -> anyhow::Result<()> {
        for is_reply in [1, 0xFF] {
            let incoming = decode_empty(0, is_reply, Opcode::Login)?;
            assert_eq!(incoming.opcode(), None);
        }
        Ok(())
    }

    #[test]
    fn header_decode_keeps_an_unrecognized_opcode() -> anyhow::Result<()> {
        let incoming = decode_empty(0, 0, Opcode::from(0xDEAD))?;
        assert_eq!(incoming.opcode(), Some(Opcode::Unknown(0xDEAD)));
        Ok(())
    }

    #[test]
    fn header_encode_writes_what_decode_reads() {
        let prefix = [0, 1, 0, 7, 0, 0, 0, 9, 0, 0, 0, 1, 0, 0, 0, 6, 0, 0, 0, 6];
        assert_eq!(TransactionHeader::decode(&prefix).encode(), prefix);
    }

    #[test]
    fn is_error_reads_any_nonzero_error() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        for error in [1, 2, 0x8000_0000] {
            let header = TransactionHeader {
                is_reply: true,
                r#type: 0,
                id: 1,
                error,
                total_size: 2,
                data_size: 2,
            };
            let bytes = VecWriter::new().put(&header).u16(0).finish();
            assert!(Incoming::decode(&bytes, encoding)?.is_error());
        }
        Ok(())
    }

    #[test]
    fn prefix_is_20_bytes_full_frame_is_more() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(Opcode::KeepConnectionAlive, vec![]).with_id(0);
        assert_eq!(TransactionHeader::LEN, 20);
        // Full wire output is prefix(20) + count(2) + fields(0 here).
        assert_eq!(tx.try_encode(encoding)?.len(), TransactionHeader::LEN + 2);
        Ok(())
    }

    #[test]
    fn field_count_is_never_stored_only_derived() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        for n in [0, 1, 5] {
            let fields = (0..n)
                .map(|i| Field::string(FieldId::Data, format!("msg{i}")))
                .collect::<Vec<_>>();
            let tx = Transaction::request(Opcode::ChatSend, fields).with_id(0);
            let decoded = decoded(&tx.try_encode(encoding)?)?
                .into_request()
                .context("not a request")?;
            assert_eq!(decoded.fields.len(), n);
        }
        Ok(())
    }

    #[test]
    fn transaction_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(
            Opcode::Login,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "guest"),
                Field::obfuscated_string(FieldId::UserPassword, ""),
                Field::u16(FieldId::Vers, 151),
            ],
        )
        .with_id(0);
        let bytes = tx.try_encode(encoding)?;
        let prefix: [u8; TransactionHeader::LEN] = bytes[..TransactionHeader::LEN].try_into()?;
        let header = TransactionHeader::decode(&prefix);
        assert_eq!(
            bytes.len(),
            TransactionHeader::LEN + header.data_size as usize,
            "data_size must equal count(2) + all field bytes"
        );

        let decoded = decoded(&bytes)?.into_request().context("not a request")?;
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
        Ok(())
    }

    #[test]
    fn streaming_decode_matches_one_shot_decode() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, "hello")],
        )
        .with_id(0);
        let bytes = tx.try_encode(encoding)?;

        let prefix: [u8; TransactionHeader::LEN] = bytes[..TransactionHeader::LEN].try_into()?;
        let header = TransactionHeader::decode(&prefix);
        let body =
            &bytes[TransactionHeader::LEN..TransactionHeader::LEN + header.data_size as usize];
        let streamed = header.finish_decode(body, encoding)?;

        assert_eq!(streamed, decoded(&bytes)?);
        Ok(())
    }

    /// `bytes` decoded in the default encoding.
    fn decoded(bytes: &[u8]) -> anyhow::Result<Incoming> {
        let incoming = Incoming::decode(bytes, text_encoding::DEFAULT)?;
        Ok(incoming)
    }

    #[test]
    fn decode_gives_a_request_its_opcode() -> anyhow::Result<()> {
        let bytes = Transaction::request(Opcode::Login, vec![])
            .with_id(42)
            .try_encode(text_encoding::DEFAULT)?;
        let request = decoded(&bytes)?.into_request().context("not a request")?;
        assert_eq!(request.opcode(), Opcode::Login);
        assert_eq!(request.id(), 42);
        Ok(())
    }

    #[test]
    fn decode_gives_a_reply_its_id() -> anyhow::Result<()> {
        let bytes = Transaction::request(Opcode::Login, vec![])
            .with_id(42)
            .received(text_encoding::DEFAULT)?
            .reply(vec![])
            .try_encode(text_encoding::DEFAULT)?;
        let reply = decoded(&bytes)?.into_reply().context("not a reply")?;
        assert_eq!(reply.id(), 42);
        Ok(())
    }

    #[test]
    fn error_reply_shape() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let request = Transaction::request(Opcode::KeepConnectionAlive, vec![])
            .with_id(42)
            .received(encoding)?;
        let tx = request.reply_error("nope");
        assert_eq!(tx.id, 42);
        assert!(tx.is_error());
        assert_eq!(
            tx.received(encoding)?
                .string(FieldId::ErrorText)
                .context("no ErrorText field")?,
            "nope"
        );
        Ok(())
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

        let tx = Transaction::request(Opcode::ChatMsg, vec![Field::string(FieldId::Data, relay)])
            .with_id(0);
        assert!(matches!(
            tx.try_encode(encoding),
            Err(ProtoError::TooLong {
                what: "field data",
                ..
            })
        ));
    }

    #[test]
    fn data_size_includes_the_count_field_itself() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let tx = Transaction::request(Opcode::ChatSend, vec![Field::string(FieldId::Data, "hi")])
            .with_id(0);
        let bytes = tx.try_encode(encoding)?;
        let prefix: [u8; TransactionHeader::LEN] = bytes[..TransactionHeader::LEN].try_into()?;
        let header = TransactionHeader::decode(&prefix);
        let field_bytes = 4 + 2; // one field header + "hi"
        assert_eq!(header.data_size, field_bytes + 2);
        Ok(())
    }

    #[test]
    fn transaction_debug_shows_known_field_names_regardless_of_direction() -> anyhow::Result<()> {
        let request = Transaction::request(
            Opcode::SetFileInfo,
            vec![Field::string(FieldId::FileNewName, "new.txt")],
        );
        let request_debug = format!("{request:?}");
        assert!(request_debug.contains("myField_FileNewName"));
        assert!(!request_debug.contains("(unrecognized field id)"));

        let reply = request
            .received(text_encoding::DEFAULT)?
            .reply_error("boom");
        let reply_debug = format!("{reply:?}");
        assert!(reply_debug.contains("myField_ErrorText"));
        assert!(!reply_debug.contains("(unrecognized field id)"));
        Ok(())
    }
}
