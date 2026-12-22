//! [`TextWriter`]: a [`Writer`] with a text encoding.

use crate::TryEncode;
use crate::error::{ProtoError, Result};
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

    /// Write the `u16` count of `items`, then each item.
    ///
    /// # Errors
    ///
    /// [`ProtoError::TooLong`] for `what` if there are more than
    /// `u16::MAX` items, or the error of an item. On `Err`, the buffer can
    /// end with a part of the list.
    pub fn count_prefixed(
        &mut self,
        what: &'static str,
        items: &[impl TryEncode],
    ) -> Result<&mut Self> {
        let len = items.len();
        let count = u16::try_from(len).map_err(|_| ProtoError::TooLong { what, len })?;
        self.u16(count).try_put(items)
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

#[cfg(test)]
mod tests {
    use crate::text_encoding;
    use crate::types::NewsFlavor;
    use crate::wire::Writer;

    #[test]
    fn count_prefixed_writes_the_count_then_each_item() -> anyhow::Result<()> {
        let flavors = [
            NewsFlavor {
                mime_type: "a".into(),
                size: 1,
            },
            NewsFlavor {
                mime_type: "bc".into(),
                size: 2,
            },
        ];
        let mut buf = Vec::new();
        buf.with_encoding(text_encoding::DEFAULT)
            .count_prefixed("flavors", &flavors)?;
        assert_eq!(buf, b"\x00\x02\x01a\x00\x01\x02bc\x00\x02");
        Ok(())
    }
}
