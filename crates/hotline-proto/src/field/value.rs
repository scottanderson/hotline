use std::borrow::Cow;

use crate::numbers::encode;
use crate::text_encoding::{self, Encoding};

use super::xor_ff;

/// The value of a [`Built`](super::Built) field, kept as its real type
/// until [`Field::encode`](super::Field::encode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    /// Text, held as UTF-8, written on the wire as whatever encoding the
    /// caller passes to [`Field::encode`](super::Field::encode) (see
    /// [`Field::as_string`](super::Field::as_string)).
    Text(Cow<'static, str>),
    /// XOR-0xFF obfuscated text, used for `LOGIN`/`PASSWORD` on the wire.
    ObfuscatedText(Cow<'static, str>),
    /// A 16-bit field (`UID`, `ICON`, length prefixes, ...).
    U16(u16),
    /// A 32-bit field (file/transfer sizes, chat/thread IDs, ...).
    U32(u32),
    /// The 64-bit [`myField_UserAccess`] (110) bitmask, the only genuinely 64-bit
    /// field on the wire.
    ///
    /// [`myField_UserAccess`]: crate::FieldId::UserAccess
    U64(u64),
    /// Any other data, such as a packed record or an image.
    Bytes(Vec<u8>),
}

impl FieldValue {
    /// Encode to wire bytes; text fields are encoded as `encoding`.
    pub(super) fn encode(&self, encoding: &'static Encoding) -> Vec<u8> {
        match self {
            Self::Text(s) => text_encoding::encode(encoding, s),
            Self::ObfuscatedText(s) => xor_ff(&text_encoding::encode(encoding, s)),
            Self::U16(v) => v.to_be_bytes().to_vec(),
            Self::U32(v) => encode(*v).to_vec(),
            Self::U64(v) => v.to_be_bytes().to_vec(),
            Self::Bytes(b) => b.clone(),
        }
    }
}
