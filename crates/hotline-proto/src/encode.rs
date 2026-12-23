//! The [`Encode`] and [`TryEncode`] traits.

use crate::error::Result;
use crate::text_encoding::Encoding;
use crate::wire::{TextWriter, Writer};

/// The room to start a buffer for `value` with: 3 times its size in
/// memory, which holds most texts. A longer value grows the buffer.
const fn room(value: &impl ?Sized) -> usize {
    size_of_val(value).saturating_mul(3)
}

/// A value that goes on the wire as it is, and always encodes, such as a
/// [`FieldValue`] or a [`FileNameWithInfo`].
///
/// [`FieldValue`]: crate::FieldValue
/// [`FileNameWithInfo`]: crate::types::FileNameWithInfo
pub trait Encode {
    /// Write the wire bytes of this value to `w`, with each text in the
    /// encoding of `w`.
    fn encode_into(&self, w: &mut TextWriter<'_>);

    /// The bytes that [`Encode::encode_into`] appends, in a new `Vec`.
    fn encode(&self, encoding: Encoding) -> Vec<u8> {
        let mut out = Vec::with_capacity(room(self));
        self.encode_into(&mut out.with_encoding(encoding));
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
    /// Write the wire bytes of this value to `w`, with each text in the
    /// encoding of `w`.
    ///
    /// Fails if a count or a length does not fit its prefix, reachable
    /// with attacker-controlled input. On `Err`, the buffer of `w` can end
    /// with a part of the value, so the caller discards it.
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()>;

    /// The bytes that [`TryEncode::try_encode_into`] appends, in a new
    /// `Vec`.
    fn try_encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(room(self));
        self.try_encode_into(&mut out.with_encoding(encoding))?;
        Ok(out)
    }
}

impl<T: Encode + ?Sized> TryEncode for T {
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        self.encode_into(w);
        Ok(())
    }

    fn try_encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        Ok(self.encode(encoding))
    }
}

/// Writes each item in order, with no count.
impl<T: TryEncode> TryEncode for [T] {
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        self.iter().try_for_each(|item| item.try_encode_into(w))
    }
}

/// Writes each item in order, with no count.
impl<T: TryEncode> TryEncode for Vec<T> {
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        self.as_slice().try_encode_into(w)
    }
}
