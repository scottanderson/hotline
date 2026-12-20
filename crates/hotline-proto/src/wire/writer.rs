//! [`Writer`]: the writer of wire buffers. See the [module
//! docs](crate::wire).

use crate::error::{ProtoError, Result};
use crate::text_encoding;
use crate::wire::{FixedEncode, Placeholder, TextWriter};

/// A writer of a `Vec<u8>` in a chain of `&mut` calls:
/// `VecWriter::new().u32(x).u16(y).finish()`, or `out.u32(x).u16(y)`
/// to append to `out`.
pub trait Writer: sealed::Sealed {
    /// The buffer that this writer appends to.
    fn vec(&mut self) -> &mut Vec<u8>;

    /// Write a big-endian `u8`.
    fn u8(&mut self, value: u8) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u16`.
    fn u16(&mut self, value: u16) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u32`.
    fn u32(&mut self, value: u32) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u64`.
    fn u64(&mut self, value: u64) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write raw bytes, such as a magic number.
    fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.vec().extend_from_slice(bytes);
        self
    }

    /// Write the wire bytes of `value`.
    fn put<const LEN: usize>(&mut self, value: &impl FixedEncode<LEN>) -> &mut Self {
        self.bytes(&value.encode())
    }

    /// Write a Pascal-style string of `bytes`: a 1-byte length prefix, then
    /// the first 255 bytes at most.
    fn pstring_bytes(&mut self, bytes: &[u8]) -> &mut Self {
        let bytes = bytes.get(..usize::from(u8::MAX)).unwrap_or(bytes);
        let len = u8::try_from(bytes.len()).unwrap_or(u8::MAX);
        self.u8(len).bytes(bytes)
    }

    /// Write zero bytes up to offset `at`. Write nothing if more than
    /// `at` bytes are written already.
    ///
    /// # Panics
    /// In debug builds, panics if more than `at` bytes are written
    /// already.
    fn pad_to(&mut self, at: usize) -> &mut Self {
        let out = self.vec();
        debug_assert!(out.len() <= at, "pad_to went back");
        if out.len() < at {
            out.resize(at, 0);
        }
        self
    }

    /// Write zero bytes up to the next multiple of `n` bytes. Write
    /// nothing if `n` is zero.
    fn align(&mut self, n: usize) -> &mut Self {
        let len = self.vec().len();
        let at = len.checked_next_multiple_of(n).unwrap_or(len);
        self.pad_to(at)
    }

    /// Attach the text encoding `pstring` writes with for the rest of
    /// this builder's chain.
    fn with_encoding(&mut self, encoding: text_encoding::Encoding) -> TextWriter<'_>
    where
        Self: sealed::Plain,
    {
        TextWriter::new(self.vec(), encoding)
    }

    /// Finish and return the completed buffer.
    fn finish(&mut self) -> Vec<u8> {
        std::mem::take(self.vec())
    }

    /// Write the `u16` byte length of the block that `block` writes, then
    /// the block.
    ///
    /// # Errors
    ///
    /// The error of `block`, or [`ProtoError::TooLong`] for `what` if the
    /// block is longer than `u16::MAX` bytes. On `Err`, the buffer can end
    /// with a part of the block.
    fn len_prefixed_block(
        &mut self,
        what: &'static str,
        block: impl FnOnce(&mut Self) -> Result<&mut Self>,
    ) -> Result<&mut Self> {
        let prefix = Placeholder::new(self.vec());
        block(self)?;
        let len = prefix.body_len(self.vec());
        let len = u16::try_from(len).map_err(|_| ProtoError::TooLong { what, len })?;
        prefix.fill(self.vec(), len.to_be_bytes());
        Ok(self)
    }

    /// Write the `u16` count of `items`, then each item with `item`.
    ///
    /// # Errors
    ///
    /// [`ProtoError::TooLong`] for `what` if there are more than
    /// `u16::MAX` items.
    fn count_prefixed_with<T>(
        &mut self,
        what: &'static str,
        items: &[T],
        mut item: impl for<'w> FnMut(&'w mut Self, &T) -> &'w mut Self,
    ) -> Result<&mut Self> {
        let len = items.len();
        let count = u16::try_from(len).map_err(|_| ProtoError::TooLong { what, len })?;
        self.u16(count);
        for i in items {
            item(self, i);
        }
        Ok(self)
    }
}

/// A [`Writer`] that makes a `Vec<u8>`, for a buffer of variable size.
pub type VecWriter = Vec<u8>;

impl Writer for Vec<u8> {
    fn vec(&mut self) -> &mut Vec<u8> {
        self
    }
}

/// The traits that keep [`Writer`] to the types of this crate.
mod sealed {
    use crate::wire::TextWriter;

    /// A type that implements [`Writer`](super::Writer).
    pub trait Sealed {}

    /// A writer with no text encoding.
    pub trait Plain {}

    impl Sealed for Vec<u8> {}
    impl Sealed for TextWriter<'_> {}
    impl Plain for Vec<u8> {}
}

#[cfg(test)]
mod tests {
    use crate::ProtoError;
    use crate::htxf::ForkHeader;
    use crate::text_encoding;
    use crate::wire::{ArrayWriter, VecWriter, Writer};

    #[test]
    fn writes_fields_in_order() {
        let bytes = ArrayWriter::new()
            .u16(0x1234)
            .u16(0x5678)
            .u32(0x9abc_def0)
            .finish();
        assert_eq!(bytes, [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0]);
    }

    #[test]
    #[should_panic]
    fn overrunning_the_buffer_panics_instead_of_corrupting_it() {
        let _ = ArrayWriter::<2>::new().u32(1); // 4 bytes into a 2-byte buffer
    }

    #[test]
    #[should_panic]
    fn finishing_early_panics_in_debug_builds() {
        let _ = ArrayWriter::<4>::new().u16(1).finish(); // only 2 of 4 bytes written
    }

    #[test]
    fn put_writes_a_fixed_value_on_each_writer() {
        let header = ForkHeader {
            fork_type: *b"DATA",
            data_size: 7,
        };
        let fixed: [u8; ForkHeader::LEN] = ArrayWriter::new().put(&header).finish();
        assert_eq!(fixed, header.encode());
        assert_eq!(VecWriter::new().put(&header).finish(), fixed);
        let mut out = VecWriter::new();
        out.with_encoding(text_encoding::DEFAULT).put(&header);
        assert_eq!(out, fixed);
    }

    #[test]
    fn pad_to_writes_zeros_up_to_an_offset() {
        let fixed: [u8; 4] = ArrayWriter::new().u8(1).pad_to(3).pad_to(3).u8(2).finish();
        assert_eq!(fixed, [1, 0, 0, 2]);
        let grown = VecWriter::new().u8(1).pad_to(3).pad_to(3).u8(2).finish();
        assert_eq!(grown, fixed);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic]
    fn pad_to_panics_in_debug_builds_when_the_writer_is_past_the_offset() {
        let _ = VecWriter::new().u16(1).pad_to(1);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic]
    fn pad_to_panics_in_debug_builds_past_the_end_of_an_array() {
        let _ = ArrayWriter::<2>::new().pad_to(3);
    }

    #[test]
    fn align_writes_zeros_up_to_a_multiple() {
        let buf = VecWriter::new().u8(1).align(4).u32(2).align(4).finish();
        assert_eq!(buf, [1, 0, 0, 0, 0, 0, 0, 2]);
    }

    #[test]
    fn align_to_zero_writes_nothing() {
        let buf = VecWriter::new().u8(1).align(0).finish();
        assert_eq!(buf, [1]);
    }

    #[test]
    fn vec_writer_builds_variable_length_buffers() {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .bytes(&[127, 0, 0, 1])
            .u16(5500)
            .u16(3)
            .u16(0)
            .with_encoding(encoding)
            .pstring("Test Server")
            .pstring("A description")
            .finish();

        assert_eq!(&buf[0..4], &[127, 0, 0, 1]);
        assert_eq!(u16::from_be_bytes([buf[4], buf[5]]), 5500);
        assert_eq!(buf[10], 11); // "Test Server".len()
        assert_eq!(&buf[11..22], b"Test Server");
    }

    #[test]
    fn pstring_cuts_a_string_at_a_whole_character_to_255_bytes() -> anyhow::Result<()> {
        let utf8 = text_encoding::Encoding::from_label("utf-8").map_err(anyhow::Error::msg)?;
        let s = format!("{}\u{e9}", "x".repeat(254));
        let buf = VecWriter::new().with_encoding(utf8).pstring(&s).finish();
        assert_eq!(buf[0], 254);
        assert_eq!(buf.len(), 255);
        Ok(())
    }

    #[test]
    fn pstring_accepts_exactly_255_bytes() {
        let encoding = text_encoding::DEFAULT;
        let exactly_max = "x".repeat(255);
        let buf = VecWriter::new()
            .with_encoding(encoding)
            .pstring(&exactly_max)
            .finish();
        assert_eq!(buf[0], 255);
        assert_eq!(buf.len(), 256);
    }

    #[test]
    fn wstring_cuts_at_a_whole_character() -> anyhow::Result<()> {
        let utf8 = text_encoding::Encoding::from_label("utf-8").map_err(anyhow::Error::msg)?;
        let buf = VecWriter::new()
            .with_encoding(utf8)
            .wstring("a\u{e9}", 2)
            .finish();
        assert_eq!(buf, [0, 1, b'a']);
        Ok(())
    }

    #[test]
    fn count_prefixed_with_writes_the_count_then_each_item() -> anyhow::Result<()> {
        let buf = VecWriter::new()
            .count_prefixed_with("items", &[7u8, 9], |w, &i| w.u8(i))?
            .finish();
        assert_eq!(buf, [0, 2, 7, 9]);
        Ok(())
    }

    #[test]
    fn len_prefixed_block_writes_the_length_of_the_block_before_it() -> anyhow::Result<()> {
        let buf = VecWriter::new()
            .u8(9)
            .len_prefixed_block("outer", |w| {
                w.u16(1).len_prefixed_block("inner", |w| Ok(w.bytes(b"ab")))
            })?
            .finish();
        assert_eq!(buf, [9, 0, 6, 0, 1, 0, 2, b'a', b'b']);
        Ok(())
    }

    #[test]
    fn len_prefixed_block_keeps_the_encoding_in_the_block() -> anyhow::Result<()> {
        let buf = VecWriter::new()
            .with_encoding(text_encoding::DEFAULT)
            .len_prefixed_block("block", |w| Ok(w.pstring("ab")))?
            .finish();
        assert_eq!(buf, [0, 3, 2, b'a', b'b']);
        Ok(())
    }

    #[test]
    fn len_prefixed_block_refuses_a_block_too_long_for_a_u16() {
        let mut w = Vec::new();
        let result = w.len_prefixed_block("block", |w| Ok(w.bytes(&[0; 65_536])));
        assert!(matches!(
            result,
            Err(ProtoError::TooLong {
                what: "block",
                len: 65_536
            })
        ));
    }

    #[test]
    fn pstring_bytes_writes_the_length_then_the_bytes() {
        let buf = VecWriter::new().pstring_bytes(&[0x8e, b'a']).finish();
        assert_eq!(buf, [2, 0x8e, b'a']);
    }

    #[test]
    fn pstring_bytes_cuts_at_255_bytes() {
        let buf = VecWriter::new().pstring_bytes(&[7; 256]).finish();
        assert_eq!(buf[0], 255);
        assert_eq!(buf.len(), 256);
    }
}
