//! [`SliceReader`]: the read side of [`crate::wire::VecWriter`].

use crate::Decode;
use crate::error::{ProtoError, Result};
use crate::text_encoding;
use crate::wire::{NoEncoding, WithEncoding};

/// A cursor over a borrowed buffer of unknown length. Each read checks
/// that its bytes are there and fails with [`ProtoError::UnexpectedEof`]
/// if not. [`SliceReader::pstring`] exists only after
/// [`SliceReader::with_encoding`].
#[derive(Debug)]
pub struct SliceReader<'a, E = NoEncoding> {
    buf: &'a [u8],
    pos: usize,
    encoding: E,
}

impl<'a> SliceReader<'a> {
    /// Start reading from the front of `buf`.
    pub const fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            encoding: NoEncoding,
        }
    }

    /// Attach the text encoding that [`SliceReader::pstring`] decodes with.
    pub const fn with_encoding(
        self,
        encoding: text_encoding::Encoding,
    ) -> SliceReader<'a, WithEncoding> {
        SliceReader {
            buf: self.buf,
            pos: self.pos,
            encoding: WithEncoding(encoding),
        }
    }
}

impl<'a, E> SliceReader<'a, E> {
    /// Read the next `len` bytes.
    pub fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.saturating_add(len);
        let bytes = self.buf.get(self.pos..end).ok_or_else(|| self.eof(end))?;
        self.pos = end;
        Ok(bytes)
    }

    /// Read exactly `N` bytes.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let end = self.pos.saturating_add(N);
        let array = self.rest().first_chunk().ok_or_else(|| self.eof(end))?;
        self.pos = end;
        Ok(*array)
    }

    /// Read one byte.
    pub fn u8(&mut self) -> Result<u8> {
        self.array().map(u8::from_be_bytes)
    }

    /// Read a big-endian `u16`.
    pub fn u16(&mut self) -> Result<u16> {
        self.array().map(u16::from_be_bytes)
    }

    /// Read a big-endian `u32`.
    pub fn u32(&mut self) -> Result<u32> {
        self.array().map(u32::from_be_bytes)
    }

    /// Read a [`Decode`] value.
    ///
    /// A value with text needs [`SliceReader::with_encoding`] first:
    ///
    /// ```compile_fail,E0277
    /// # use hotline_proto::{types::NewsArticleSummary, wire::SliceReader};
    /// SliceReader::new(&[]).get::<NewsArticleSummary>();
    /// ```
    pub fn get<T: Decode<E>>(&mut self) -> Result<T> {
        T::decode_from(self)
    }

    /// Read the bytes of a Pascal-style string: a 1-byte length, then that
    /// many bytes.
    pub fn pstring_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.u8()?;
        self.bytes(usize::from(len))
    }

    /// The bytes not read yet.
    pub(crate) fn rest(&self) -> &'a [u8] {
        self.buf.get(self.pos..).unwrap_or_default()
    }

    /// The error for a read that ends at `end`.
    const fn eof(&self, end: usize) -> ProtoError {
        ProtoError::UnexpectedEof {
            needed: end,
            available: self.buf.len(),
        }
    }
}

impl SliceReader<'_, WithEncoding> {
    /// Read a Pascal-style string: a 1-byte length, then that many bytes in
    /// the attached encoding.
    pub fn pstring(&mut self) -> Result<String> {
        let bytes = self.pstring_bytes()?;
        Ok(self.encoding.0.decode(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::HlDate;
    use crate::wire::{VecWriter, Writer};

    #[test]
    fn reads_back_what_a_vec_writer_wrote() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .u8(1)
            .u16(0x1234)
            .u32(0x9abc_def0)
            .with_encoding(encoding)
            .pstring("caf\u{e9}")
            .bytes(b"xy")
            .finish();

        let mut r = SliceReader::new(&buf).with_encoding(encoding);
        assert_eq!(r.u8()?, 1);
        assert_eq!(r.u16()?, 0x1234);
        assert_eq!(r.u32()?, 0x9abc_def0);
        assert_eq!(r.pstring()?, "caf\u{e9}");
        assert_eq!(r.array::<2>()?, *b"xy");
        assert!(r.rest().is_empty());
        Ok(())
    }

    #[test]
    fn get_reads_a_fixed_value_with_or_without_an_encoding() -> anyhow::Result<()> {
        let date = HlDate {
            year: 2026,
            milliseconds: 5,
            seconds: 60,
        };
        let buf = VecWriter::new().put(&date).put(&date).finish();
        let mut r = SliceReader::new(&buf);
        assert_eq!(r.get::<HlDate>()?, date);
        let mut r = r.with_encoding(text_encoding::DEFAULT);
        assert_eq!(r.get::<HlDate>()?, date);
        assert!(r.rest().is_empty());
        Ok(())
    }

    #[test]
    fn a_read_past_the_end_is_an_error() {
        let mut r = SliceReader::new(&[0, 1, 2]);
        assert!(matches!(
            r.u32(),
            Err(ProtoError::UnexpectedEof {
                needed: 4,
                available: 3
            })
        ));
    }

    #[test]
    fn a_read_of_usize_max_bytes_is_an_error() -> anyhow::Result<()> {
        let mut r = SliceReader::new(&[0, 1, 2]);
        r.u8()?;
        assert!(matches!(
            r.bytes(usize::MAX),
            Err(ProtoError::UnexpectedEof { .. })
        ));
        Ok(())
    }

    #[test]
    fn pstring_bytes_reads_the_bytes_without_an_encoding() -> anyhow::Result<()> {
        let mut r = SliceReader::new(&[3, 0x8e, b'a', b'b', 9]);
        assert_eq!(r.pstring_bytes()?, [0x8e, b'a', b'b']);
        assert_eq!(r.rest(), [9]);
        Ok(())
    }

    #[test]
    fn a_pstring_longer_than_the_buffer_is_an_error() {
        let mut r = SliceReader::new(&[5, b'a']).with_encoding(text_encoding::DEFAULT);
        assert!(r.pstring().is_err());
    }
}
