//! The [`Encode`] and [`TryEncode`] traits.

use crate::error::Result;
use crate::text_encoding::Encoding;

/// A value that goes on the wire as it is, and always encodes, such as a
/// [`FieldValue`] or a [`FileNameWithInfo`].
///
/// [`FieldValue`]: crate::FieldValue
/// [`FileNameWithInfo`]: crate::types::FileNameWithInfo
pub trait Encode {
    /// Append the wire bytes of this value to `out`, with each text in
    /// `encoding`.
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>);

    /// The bytes that [`Encode::encode_into`] appends, in a new `Vec`.
    fn encode(&self, encoding: Encoding) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(encoding, &mut out);
        out
    }
}

/// A value that goes on the wire as it is, and can fail to encode, such
/// as a [`Field`], a [`Fields`], an [`HlPath`], a [`StampedRequest`], or
/// an [`OutgoingReply`]. Each [`Encode`] value is also a `TryEncode`
/// value.
///
/// [`Field`]: crate::Field
/// [`Fields`]: crate::Fields
/// [`HlPath`]: crate::types::HlPath
/// [`StampedRequest`]: crate::StampedRequest
/// [`OutgoingReply`]: crate::OutgoingReply
pub trait TryEncode {
    /// Append the wire bytes of this value to `out`, with each text in
    /// `encoding`.
    ///
    /// Fails if a count or a length does not fit its prefix, reachable
    /// with attacker-controlled input. On `Err`, `out` can end with a part
    /// of the value, so the caller discards it.
    fn try_encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()>;

    /// The bytes that [`TryEncode::try_encode_into`] appends, in a new
    /// `Vec`.
    fn try_encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.try_encode_into(encoding, &mut out)?;
        Ok(out)
    }
}

impl<T: Encode + ?Sized> TryEncode for T {
    fn try_encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()> {
        self.encode_into(encoding, out);
        Ok(())
    }

    fn try_encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        Ok(self.encode(encoding))
    }
}
