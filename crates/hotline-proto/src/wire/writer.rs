//! [`Writer`]: the writer of wire buffers. See the [module
//! docs](crate::wire).

use crate::error::{ProtoError, Result};
use crate::text_encoding;
use crate::wire::{Fixed, Placeholder, Storage, TextWriter};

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

    /// Write raw bytes (e.g. a magic number, or another type's own
    /// fixed-size `encode()` output).
    fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.vec().extend_from_slice(bytes);
        self
    }

    /// Write zero bytes up to offset `at`.
    ///
    /// # Panics
    /// If more than `at` bytes are written already.
    fn pad_to(&mut self, at: usize) -> &mut Self {
        let out = self.vec();
        assert!(out.len() <= at, "pad_to went back");
        out.resize(at, 0);
        self
    }

    /// Write zero bytes up to the next multiple of `n` bytes.
    ///
    /// # Panics
    /// If `n` is zero.
    fn align(&mut self, n: usize) -> &mut Self {
        let at = self.vec().len().next_multiple_of(n);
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
    /// block is longer than `u16::MAX` bytes.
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
}

impl<const N: usize> Fixed<N> {
    /// Write a big-endian `u8`.
    pub fn u8(mut self, value: u8) -> Self {
        self.append(&value.to_be_bytes());
        self
    }

    /// Write a big-endian `u16`.
    pub fn u16(mut self, value: u16) -> Self {
        self.append(&value.to_be_bytes());
        self
    }

    /// Write a big-endian `u32`.
    pub fn u32(mut self, value: u32) -> Self {
        self.append(&value.to_be_bytes());
        self
    }

    /// Write a big-endian `u64`.
    pub fn u64(mut self, value: u64) -> Self {
        self.append(&value.to_be_bytes());
        self
    }

    /// Write raw bytes (e.g. a magic number, or another type's own
    /// fixed-size `encode()` output).
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        self.append(bytes);
        self
    }

    /// Write zero bytes up to offset `at`.
    ///
    /// # Panics
    /// If more than `at` bytes are written already, or past the end of a
    /// fixed buffer.
    pub fn pad_to(mut self, at: usize) -> Self {
        let written = self.written();
        assert!(written <= at, "pad_to went back");
        self.zeros(at.saturating_sub(written));
        self
    }

    /// Write zero bytes up to the next multiple of `n` bytes.
    ///
    /// # Panics
    /// If `n` is zero, or past the end of a fixed buffer.
    pub fn align(self, n: usize) -> Self {
        let at = self.len().next_multiple_of(n);
        self.pad_to(at)
    }

    /// The number of bytes written.
    pub fn len(&self) -> usize {
        self.written()
    }

    /// Whether no byte is written yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A writer that makes a `[u8; N]`. A write past the end panics.
pub type ArrayWriter<const N: usize> = Fixed<N>;

/// A [`Writer`] that makes a `Vec<u8>`, for a buffer of variable size.
pub type VecWriter = Vec<u8>;

impl<const N: usize> ArrayWriter<N> {
    /// Start a new writer over an all-zero `N`-byte buffer.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<const N: usize> Fixed<N> {
    /// Finish and return the completed buffer.
    ///
    /// # Panics
    /// In debug builds, panics if fewer than `N` bytes were written -
    /// catching a forgotten field at the call site instead of silently
    /// shipping a zero-padded buffer.
    pub fn finish(self) -> [u8; N] {
        debug_assert!(
            self.pos == N,
            "ArrayWriter finished after writing fewer than N bytes"
        );
        self.buf
    }
}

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
    fn len_counts_the_bytes_written() {
        let mut w = Vec::new();
        assert!(w.is_empty());
        let w = w.u8(1).u16(2);
        assert_eq!((w.len(), w.is_empty()), (3, false));
    }

    #[test]
    fn pad_to_writes_zeros_up_to_an_offset() {
        let fixed: [u8; 4] = ArrayWriter::new().u8(1).pad_to(3).pad_to(3).u8(2).finish();
        assert_eq!(fixed, [1, 0, 0, 2]);
        let grown = VecWriter::new().u8(1).pad_to(3).pad_to(3).u8(2).finish();
        assert_eq!(grown, fixed);
    }

    #[test]
    #[should_panic]
    fn pad_to_panics_when_the_writer_is_past_the_offset() {
        let _ = VecWriter::new().u16(1).pad_to(1);
    }

    #[test]
    #[should_panic]
    fn pad_to_panics_past_the_end_of_an_array() {
        let _ = ArrayWriter::<2>::new().pad_to(3);
    }

    #[test]
    fn align_writes_zeros_up_to_a_multiple() {
        let buf = VecWriter::new().u8(1).align(4).u32(2).align(4).finish();
        assert_eq!(buf, [1, 0, 0, 0, 0, 0, 0, 2]);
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
    fn pstring_cuts_a_string_at_a_whole_character_to_255_bytes() {
        let utf8 = text_encoding::Encoding::from_label("utf-8").unwrap();
        let s = format!("{}\u{e9}", "x".repeat(254));
        let buf = VecWriter::new().with_encoding(utf8).pstring(&s).finish();
        assert_eq!(buf[0], 254);
        assert_eq!(buf.len(), 255);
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
    fn wstring_cuts_at_a_whole_character() {
        let utf8 = text_encoding::Encoding::from_label("utf-8").unwrap();
        let buf = VecWriter::new()
            .with_encoding(utf8)
            .wstring("a\u{e9}", 2)
            .finish();
        assert_eq!(buf, [0, 1, b'a']);
    }

    #[test]
    fn len_prefixed_block_writes_the_length_of_the_block_before_it() {
        let buf = VecWriter::new()
            .u8(9)
            .len_prefixed_block("outer", |w| {
                w.u16(1).len_prefixed_block("inner", |w| Ok(w.bytes(b"ab")))
            })
            .unwrap()
            .finish();
        assert_eq!(buf, [9, 0, 6, 0, 1, 0, 2, b'a', b'b']);
    }

    #[test]
    fn len_prefixed_block_keeps_the_encoding_in_the_block() {
        let buf = VecWriter::new()
            .with_encoding(text_encoding::DEFAULT)
            .len_prefixed_block("block", |w| Ok(w.pstring("ab")))
            .unwrap()
            .finish();
        assert_eq!(buf, [0, 3, 2, b'a', b'b']);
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
}
