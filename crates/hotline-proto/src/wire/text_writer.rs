//! [`TextWriter`]: a [`Writer`] with a text encoding.

use crate::TryEncode;
use crate::error::Result;
use crate::text_encoding;
use crate::wire::{Placeholder, Writer};

/// A [`Writer`] that also writes text in the encoding that
/// [`Writer::with_encoding`] attached.
#[derive(Debug)]
pub struct TextWriter<'a> {
    out: &'a mut Vec<u8>,
    encoding: text_encoding::Encoding,
}

impl<'a> TextWriter<'a> {
    /// Start a writer that writes text to `out` in `encoding`.
    pub(crate) const fn new(out: &'a mut Vec<u8>, encoding: text_encoding::Encoding) -> Self {
        Self { out, encoding }
    }

    /// The encoding of each text that this writer writes.
    pub(crate) const fn encoding(&self) -> text_encoding::Encoding {
        self.encoding
    }

    /// Write a Pascal-style string: a 1-byte length prefix followed by
    /// `s` encoded as the encoding [`Writer::with_encoding`]
    /// attached, and cut at a whole character to at most 255 bytes.
    pub fn pstring(&mut self, s: &str) -> &mut Self {
        let out = &mut *self.out;
        let prefix = Placeholder::new(out);
        let max = u8::MAX;
        self.encoding.encode_truncated_into(s, max.into(), out);
        let len = u8::try_from(prefix.body_len(out)).unwrap_or(max);
        prefix.fill(out, [len]);
        self
    }

    /// Write a [`TryEncode`] value, with each text in the encoding
    /// [`Writer::with_encoding`] attached.
    ///
    /// # Errors
    ///
    /// The error of [`TryEncode::try_encode_into`]. On `Err`, the buffer
    /// can end with a part of `value`.
    pub fn try_put(&mut self, value: &(impl TryEncode + ?Sized)) -> Result<&mut Self> {
        value.try_encode_into(self)?;
        Ok(self)
    }

    /// Write `s` with a 2-byte length prefix, encoded as the encoding
    /// [`Writer::with_encoding`] attached, and cut at a whole character to
    /// at most `max` bytes.
    pub(crate) fn wstring(&mut self, s: &str, max: u16) -> &mut Self {
        let out = &mut *self.out;
        let prefix = Placeholder::new(out);
        self.encoding.encode_truncated_into(s, max.into(), out);
        let len = u16::try_from(prefix.body_len(out)).unwrap_or(max);
        prefix.fill(out, len.to_be_bytes());
        self
    }
}

impl Writer for TextWriter<'_> {
    fn vec(&mut self) -> &mut Vec<u8> {
        self.out
    }
}
