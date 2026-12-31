use std::borrow::Cow;

use super::xor_ff;
use crate::TryEncode;
use crate::error::Result;
use crate::numbers::encode;
use crate::types::HlPath;
use crate::wire::{TextWriter, Writer};

/// The value of a [`Built`](super::Built) field, kept as its real type
/// until [`Field::try_encode`](crate::TryEncode::try_encode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue<'a> {
    /// Text, held as UTF-8, written on the wire as whatever encoding the
    /// caller passes to [`Field::try_encode`](crate::TryEncode::try_encode) (see
    /// [`Field::as_string`](super::Field::as_string)).
    Text(Cow<'a, str>),
    /// XOR-0xFF obfuscated text, used for `LOGIN`/`PASSWORD` on the wire.
    ObfuscatedText(Cow<'a, str>),
    /// A 16-bit field (`UID`, `ICON`, length prefixes, ...).
    U16(u16),
    /// A 32-bit field (file/transfer sizes, chat/thread IDs, ...).
    U32(u32),
    /// The 64-bit [`myField_UserAccess`] (110) bitmask, the only genuinely 64-bit
    /// field on the wire.
    ///
    /// [`myField_UserAccess`]: crate::FieldId::UserAccess
    U64(u64),
    /// A file or news path. Its names are written as [`Self::Text`] is.
    Path(&'a HlPath),
    /// Any other data, such as a packed record or an image.
    Bytes(Vec<u8>),
}

impl TryEncode for FieldValue<'_> {
    /// Append the wire bytes to `w`; text fields are encoded as the
    /// encoding of `w`.
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        let encoding = w.encoding();
        let out = w.vec();
        match self {
            Self::Text(s) => encoding.encode_into(s, out),
            Self::ObfuscatedText(s) => {
                let start = out.len();
                encoding.encode_into(s, out);
                if let Some(text) = out.get_mut(start..) {
                    xor_ff(text);
                }
            }
            Self::U16(v) => out.extend_from_slice(&v.to_be_bytes()),
            Self::U32(v) => out.extend_from_slice(&encode(*v)),
            Self::U64(v) => out.extend_from_slice(&v.to_be_bytes()),
            Self::Path(path) => path.try_encode_into(w)?,
            Self::Bytes(b) => out.extend_from_slice(b),
        }
        Ok(())
    }
}
