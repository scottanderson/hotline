//! `Field`: the `(id, size, data)` records that make up a transaction's
//! parameter list.
//!
//! Field tags live as [`FieldId`], which `Field` stores directly;
//! direction is a property of the transaction, not the field.
//!
//! A field is in one of two states. A [`Built`] field holds a typed
//! [`FieldValue`], so `Debug` shows the real value, and its text stays text
//! until [`Field::try_encode`]. A [`Received`] field holds the bytes read off the
//! wire and the connection's encoding, until a reader such as
//! [`Field::as_string`] interprets them.

use std::borrow::Cow;

use smallvec::SmallVec;

use crate::TryEncode;
use crate::error::{ProtoError, Result};
use crate::numbers::decode as decode_number;
use crate::text_encoding::Encoding;
use crate::types::HlPath;
use crate::wire::{ArrayReader, ArrayWriter, Placeholder, TextWriter, Writer};

mod field_list;
mod id;
mod value;
pub use field_list::Fields;
pub use id::FieldId;
pub use value::FieldValue;

/// The state of a field built to send: its typed value. Its text can
/// borrow for `'a`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built<'a>(FieldValue<'a>);

/// The state of a field read off the wire: its bytes, and the encoding
/// of the connection that read them.
#[derive(Clone, PartialEq, Eq)]
pub struct Received {
    bytes: SmallVec<[u8; 24]>,
    encoding: Encoding,
}

impl std::fmt::Debug for Received {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Received").field(&self.bytes).finish()
    }
}

/// Byte length of the fixed prefix before a field's variable-length
/// data: `field_id(2) | field_size(2)`.
const PREFIX_LEN: usize = 4;

/// A single transaction parameter, [`Built`] or [`Received`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field<S = Built<'static>> {
    /// Field tag.
    pub id: FieldId,
    /// The payload in this state.
    state: S,
}

impl<'a> Field<Built<'a>> {
    /// Build a field from an already-typed value.
    const fn new(id: FieldId, value: FieldValue<'a>) -> Self {
        Self {
            id,
            state: Built(value),
        }
    }

    /// The typed value.
    pub const fn value(&self) -> &FieldValue<'a> {
        &self.state.0
    }

    /// Build a field from raw bytes, e.g. a packed record
    /// ([`myField_FileNameWithInfo`] (200), [`myField_UserNameWithInfo`] (300))
    /// that has its own
    /// internal encoding.
    ///
    /// [`myField_FileNameWithInfo`]: crate::FieldId::FileNameWithInfo
    /// [`myField_UserNameWithInfo`]: crate::FieldId::UserNameWithInfo
    pub fn bytes(id: FieldId, data: impl Into<Vec<u8>>) -> Self {
        Self::new(id, FieldValue::Bytes(data.into()))
    }

    /// Build a 16-bit integer field ([`myField_UserID`] (103),
    /// [`myField_UserIconID`] (104), [`myField_ChatSubject`] (115) length
    /// prefixes, etc). Used where the exact wire width is confirmed fixed.
    ///
    /// [`myField_UserID`]: crate::FieldId::UserID
    /// [`myField_UserIconID`]: crate::FieldId::UserIconID
    /// [`myField_ChatSubject`]: crate::FieldId::ChatSubject
    pub const fn u16(id: FieldId, value: u16) -> Self {
        Self::new(id, FieldValue::U16(value))
    }

    /// Build the 64-bit [`myField_UserAccess`] (110) bitmask field. It always
    /// takes 8 bytes.
    ///
    /// [`myField_UserAccess`]: crate::FieldId::UserAccess
    pub const fn u64(id: FieldId, value: u64) -> Self {
        Self::new(id, FieldValue::U64(value))
    }

    /// Build a generic unsigned integer field, in the smaller of a 2-byte or
    /// 4-byte representation. Use for anything wider than 16 bits (a
    /// chat/thread ID, a file size, ...); use [`Field::u16`] instead for
    /// a field confirmed fixed at exactly 2 bytes.
    pub const fn u32(id: FieldId, value: u32) -> Self {
        Self::new(id, FieldValue::U32(value))
    }

    /// Build a string field, written to the wire in the encoding that
    /// [`Field::try_encode`] gets. A `&str` is kept without a copy.
    pub fn string(id: FieldId, value: impl Into<Cow<'a, str>>) -> Self {
        Self::new(id, FieldValue::Text(value.into()))
    }

    /// [`Field::string`], or `None` for no string or an empty one.
    pub fn non_empty_string(id: FieldId, value: impl Into<Option<&'a str>>) -> Option<Self> {
        let value = value.into()?;
        if value.is_empty() {
            return None;
        }
        Some(Self::string(id, value))
    }

    /// Build a `LOGIN`/`PASSWORD`-style field: text obfuscated with
    /// Hotline's symmetric XOR-0xFF transform.
    pub fn obfuscated_string(id: FieldId, value: impl Into<Cow<'a, str>>) -> Self {
        Self::new(id, FieldValue::ObfuscatedText(value.into()))
    }

    /// Build a path field, such as [`myField_FilePath`] (202) or
    /// [`myField_NewsPath`] (325), written to the wire in the encoding
    /// that [`Field::try_encode`] gets. `None` at the root, which has no
    /// path field.
    ///
    /// [`myField_FilePath`]: crate::FieldId::FilePath
    /// [`myField_NewsPath`]: crate::FieldId::NewsPath
    pub const fn path(id: FieldId, path: &'a HlPath) -> Option<Self> {
        if path.components.is_empty() {
            return None;
        }
        Some(Self::new(id, FieldValue::Path(path)))
    }

    /// The field that `build` makes from `id` and the value, or `None` for no
    /// value.
    pub fn maybe<T>(
        build: impl FnOnce(FieldId, T) -> Self,
        id: FieldId,
        value: Option<T>,
    ) -> Option<Self> {
        Some(build(id, value?))
    }

    /// The bytes before `len` bytes of data: `field_id (2) | field_size (2)`.
    fn header(&self, len: usize) -> Result<[u8; PREFIX_LEN]> {
        let size = u16::try_from(len).map_err(|_| ProtoError::TooLong {
            what: "field data",
            len,
        })?;
        let header = ArrayWriter::new().u16(self.id.into()).u16(size).finish();
        Ok(header)
    }

    /// This field as a peer reads it after [`Field::try_encode`] with `encoding`.
    #[cfg(test)]
    pub(crate) fn received(&self, encoding: Encoding) -> Result<Field<Received>> {
        let encoded = self.try_encode(encoding)?;
        let (field, _) = Field::decode(&encoded, encoding)?;
        Ok(field)
    }
}

impl TryEncode for Field<Built<'_>> {
    /// Append `field_id (2) | field_size (2) | data` to `w`.
    ///
    /// Fails if the encoded value is longer than 65535 bytes (the length
    /// prefix is a `u16`), reachable with attacker-controlled input.
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        match &self.state.0 {
            FieldValue::U16(value) => {
                let header = self.header(size_of_val(value))?;
                w.bytes(&header).u16(*value);
            }
            FieldValue::Bytes(data) => {
                let header = self.header(data.len())?;
                w.bytes(&header).bytes(data);
            }
            FieldValue::Text(text) if w.encoding().is_verbatim(text) => {
                let header = self.header(text.len())?;
                w.bytes(&header).bytes(text.as_bytes());
            }
            value => {
                let prefix = Placeholder::new(w.vec());
                value.try_encode_into(w)?;
                let header = self.header(prefix.body_len(w.vec()))?;
                prefix.fill(w.vec(), header);
            }
        }
        Ok(())
    }
}

impl Field<Received> {
    /// The encoding of the connection that read this field.
    pub const fn encoding(&self) -> Encoding {
        self.state.encoding
    }

    /// Interpret this field as deobfuscated text.
    pub fn as_deobfuscated_string(&self) -> String {
        let mut bytes = self.state.bytes.to_vec();
        xor_ff(&mut bytes);
        self.encoding().decode(&bytes)
    }

    /// Interpret this field's data as `u16`: the low 16 bits of
    /// [`Field::as_u32`].
    pub fn as_u16(&self) -> u16 {
        self.as_u32() as u16
    }

    /// Interpret this field's data as `u32`: a 1 or 2 byte payload, or the
    /// first 4 bytes of a payload of 4 or more. Any other length reads as 0.
    pub fn as_u32(&self) -> u32 {
        decode_number(&self.state.bytes)
    }

    /// Interpret this field's data as the 64-bit [`myField_UserAccess`] (110)
    /// bitmask.
    /// `None` unless the payload is exactly 8 bytes.
    ///
    /// [`myField_UserAccess`]: crate::FieldId::UserAccess
    pub fn as_u64(&self) -> Option<u64> {
        let bytes: [u8; 8] = self.as_bytes().try_into().ok()?;
        Some(u64::from_be_bytes(bytes))
    }

    /// Interpret this field's data as text in [`Field::encoding`]. The wire
    /// has no mandated text encoding; a legacy client picks its own,
    /// communicated out of band from the field itself (see
    /// `hotline_codec::TransactionCodec`).
    pub fn as_string(&self) -> String {
        self.encoding().decode(&self.state.bytes)
    }

    /// [`Field::as_string`] plus the byte length of the text on the wire.
    pub(crate) fn as_string_len(&self) -> (String, usize) {
        (self.as_string(), self.state.bytes.len())
    }

    /// The raw bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.state.bytes
    }

    /// Interpret this field's data as a path.
    pub fn as_path(&self) -> Result<HlPath> {
        HlPath::decode(self.as_bytes(), self.encoding())
    }

    /// Interpret this field's data as a nested [`Fields`] list.
    pub fn as_field_list(&self) -> Result<Vec<Self>> {
        Fields::decode(self.as_bytes(), self.encoding())
    }

    /// Decode one field from the front of `buf`, returning the field and
    /// the number of bytes consumed.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<(Self, usize)> {
        let prefix: [u8; PREFIX_LEN] = buf
            .get(..PREFIX_LEN)
            .map(TryInto::try_into)
            .and_then(std::result::Result::ok)
            .ok_or(ProtoError::UnexpectedEof {
                needed: PREFIX_LEN,
                available: buf.len(),
            })?;
        let mut r = ArrayReader::new(prefix);
        let id = r.u16();
        let size = r.u16() as usize;
        r.finish();

        let total = size.saturating_add(PREFIX_LEN);
        let bytes = buf
            .get(PREFIX_LEN..total)
            .ok_or(ProtoError::UnexpectedEof {
                needed: total,
                available: buf.len(),
            })?;
        Ok((
            Self {
                id: FieldId::from(id),
                state: Received {
                    bytes: SmallVec::from_slice(bytes),
                    encoding,
                },
            },
            total,
        ))
    }
}

/// XOR every byte with `0xFF`, in place. Symmetric, so the same function
/// encodes and decodes.
fn xor_ff(bytes: &mut [u8]) {
    bytes.iter_mut().for_each(|b| *b = !*b);
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;
    use crate::field::id::FieldId;
    use crate::text_encoding;

    #[test]
    fn field_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let f = Field::string(FieldId::UserName, "RustHL");
        let encoded = f.try_encode(encoding)?;
        let (decoded, consumed) = Field::decode(&encoded, encoding)?;
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.as_string(), "RustHL");
        Ok(())
    }

    #[test]
    fn mac_roman_mappable_text_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        // e-acute exists in Mac OS Roman, so it round-trips exactly.
        let f = Field::string(FieldId::Data, "h\u{e9}llo");
        let (decoded, _) = Field::decode(&f.try_encode(encoding)?, encoding)?;
        assert_eq!(decoded.as_string(), "h\u{e9}llo");
        Ok(())
    }

    #[test]
    fn path_field_uses_the_encoding_of_try_encode() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::new(["caf\u{e9}"]);
        let f = Field::path(FieldId::FilePath, &path).context("no field")?;
        let (decoded, _) = Field::decode(&f.try_encode(encoding)?, encoding)?;
        assert_eq!(decoded.as_bytes(), path.try_encode(encoding)?);
        Ok(())
    }

    #[test]
    fn non_empty_string_gives_no_field_for_an_empty_string() {
        let id = FieldId::FileNewName;
        assert_eq!(Field::non_empty_string(id, None), None);
        assert_eq!(Field::non_empty_string(id, ""), None);
        assert_eq!(
            Field::non_empty_string(id, "a"),
            Some(Field::string(id, "a"))
        );
    }

    #[test]
    fn path_gives_no_field_for_the_root() {
        assert_eq!(Field::path(FieldId::FilePath, &HlPath::default()), None);
    }

    #[test]
    fn text_outside_mac_roman_falls_back_to_question_mark() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        // An emoji has no Mac OS Roman encoding, so it's lossy.
        let f = Field::string(FieldId::Data, "hello \u{1f389}");
        let (decoded, _) = Field::decode(&f.try_encode(encoding)?, encoding)?;
        assert_eq!(decoded.as_string(), "hello ?");
        Ok(())
    }

    #[test]
    fn encode_into_appends_after_the_bytes_in_out() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let f = Field::obfuscated_string(FieldId::UserLogin, "guest");
        let mut out = vec![1, 2];
        out.with_encoding(encoding).try_put(&f)?;
        assert_eq!(out[..2], [1, 2]);
        assert_eq!(out[2..], f.try_encode(encoding)?);
        Ok(())
    }

    #[test]
    fn encode_rejects_data_over_65535_bytes_instead_of_truncating() {
        let encoding = text_encoding::DEFAULT;
        let f = Field::bytes(FieldId::Data, vec![0u8; 65536]);
        assert!(matches!(
            f.try_encode(encoding),
            Err(ProtoError::TooLong {
                what: "field data",
                len: 65536
            })
        ));
    }

    #[test]
    fn received_rejects_more_than_65535_fields() {
        let fields = vec![Field::u16(FieldId::Data, 0); 65536];
        let received = Fields(&fields).received(text_encoding::DEFAULT);
        assert!(matches!(
            received,
            Err(ProtoError::TooLong {
                what: "field count",
                len: 65536
            })
        ));
    }

    #[test]
    fn u16_field_round_trips() -> anyhow::Result<()> {
        let f = Field::u16(FieldId::UserID, 42);
        assert_eq!(*f.value(), FieldValue::U16(42));
        assert_eq!(f.received(text_encoding::DEFAULT)?.as_u16(), 42);
        Ok(())
    }

    #[test]
    fn as_u16_keeps_the_low_16_bits() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let one = Field::bytes(FieldId::UserID, vec![7]);
        assert_eq!(one.received(encoding)?.as_u16(), 7);
        let four = Field::bytes(FieldId::UserID, vec![0, 0, 0, 42]);
        assert_eq!(four.received(encoding)?.as_u16(), 42);
        let wide = Field::bytes(FieldId::UserID, vec![0, 1, 0, 2]);
        assert_eq!(wide.received(encoding)?.as_u16(), 2);
        Ok(())
    }

    #[test]
    fn u64_field_round_trips() -> anyhow::Result<()> {
        let f = Field::u64(FieldId::UserAccess, u64::MAX);
        assert_eq!(f.received(text_encoding::DEFAULT)?.as_u64(), Some(u64::MAX));
        Ok(())
    }

    #[test]
    fn u32_field_picks_smallest_unsigned_width() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let small = Field::u32(FieldId::ChatID, 7);
        assert_eq!(small.try_encode(encoding)?.len(), 4 + 2);
        assert_eq!(small.received(encoding)?.as_u32(), 7);

        let large = Field::u32(FieldId::FileSize, u32::MAX);
        assert_eq!(large.try_encode(encoding)?.len(), 4 + 4);
        assert_eq!(large.received(encoding)?.as_u32(), u32::MAX);
        Ok(())
    }

    #[test]
    fn as_u32_reads_the_first_4_bytes_of_a_longer_payload() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let short = Field::bytes(FieldId::ChatID, vec![0, 7]);
        assert_eq!(short.received(encoding)?.as_u32(), 7);

        let long = Field::bytes(FieldId::ChatID, vec![0, 0, 0, 7]);
        assert_eq!(long.received(encoding)?.as_u32(), 7);

        let longer = Field::bytes(FieldId::ChatID, vec![0, 0, 0, 7, 0, 9]);
        assert_eq!(longer.received(encoding)?.as_u32(), 7);
        Ok(())
    }

    #[test]
    fn obfuscated_string_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let f = Field::obfuscated_string(FieldId::UserLogin, "guest");
        // On the wire it must NOT be the plaintext bytes.
        assert_ne!(f.try_encode(encoding)?[4..], *b"guest");
        assert_eq!(f.received(encoding)?.as_deobfuscated_string(), "guest");
        Ok(())
    }

    #[test]
    fn decoded_field_debug_shows_raw_bytes_not_a_guess() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let f = Field::string(FieldId::UserName, "x");
        let (decoded, _) = Field::decode(&f.try_encode(encoding)?, encoding)?;
        let debug = format!("{decoded:?}");
        // Decode can't know this was text: it stays bytes until
        // something calls as_string() on it.
        assert!(debug.contains("Received([120])"));
        Ok(())
    }

    #[test]
    fn locally_built_field_debug_shows_its_real_type() {
        let f = Field::u16(FieldId::UserID, 42);
        let debug = format!("{f:?}");
        assert!(debug.contains("U16(42)"));
    }

    #[test]
    fn field_id_name_lookup() {
        assert_eq!(FieldId::UserName.original_name(), "myField_UserName");
    }

    #[test]
    fn decoding_an_unrecognized_field_id_preserves_its_wire_value() -> anyhow::Result<()> {
        let f = Field::bytes(FieldId::Unknown(9999), vec![1, 2, 3]);
        let (decoded, _) = Field::decode(
            &f.try_encode(text_encoding::DEFAULT)?,
            text_encoding::DEFAULT,
        )?;
        assert_eq!(decoded.id, FieldId::Unknown(9999));
        Ok(())
    }
}
