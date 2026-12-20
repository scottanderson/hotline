//! [`ArrayWriter`]: the writer of an `N`-byte array.

use crate::wire::FixedEncode;

/// A writer of an `N`-byte array in a chain of `&mut` calls:
/// `ArrayWriter::new().u32(x).u16(y).finish()`.
#[derive(Debug)]
pub struct ArrayWriter<const N: usize> {
    buf: [u8; N],
    pos: usize,
}

impl<const N: usize> ArrayWriter<N> {
    /// Start a new writer over an all-zero `N`-byte buffer.
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            pos: 0,
        }
    }

    /// Write a big-endian `u8`.
    pub const fn u8(&mut self, value: u8) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u16`.
    pub const fn u16(&mut self, value: u16) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u32`.
    pub const fn u32(&mut self, value: u32) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u64`.
    pub const fn u64(&mut self, value: u64) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write raw bytes, such as a magic number.
    ///
    /// # Panics
    /// Panics if fewer than `bytes.len()` bytes remain in the buffer.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "a wire struct writes its own fixed size"
    )]
    pub const fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        let rest = self.buf.split_at_mut(self.pos).1;
        rest.split_at_mut(bytes.len()).0.copy_from_slice(bytes);
        self.pos += bytes.len();
        self
    }

    /// Write the wire bytes of `value`.
    ///
    /// # Panics
    /// Panics if fewer bytes remain in the buffer than `value` encodes to.
    pub fn put<const LEN: usize>(&mut self, value: &impl FixedEncode<LEN>) -> &mut Self {
        self.bytes(&value.encode())
    }

    /// Write zero bytes up to offset `at`. Write nothing if more than
    /// `at` bytes are written already, or if `at` is past the end.
    ///
    /// # Panics
    /// In debug builds, panics if more than `at` bytes are written
    /// already, or if `at` is past the end.
    pub const fn pad_to(&mut self, at: usize) -> &mut Self {
        debug_assert!(self.pos <= at, "pad_to went back");
        debug_assert!(at <= N, "pad_to went past the end");
        if self.pos < at && at <= N {
            self.pos = at;
        }
        self
    }

    /// Finish and return the completed buffer.
    ///
    /// # Panics
    /// In debug builds, panics if fewer than `N` bytes were written.
    pub const fn finish(&mut self) -> [u8; N] {
        debug_assert!(
            self.pos == N,
            "ArrayWriter finished after writing fewer than N bytes"
        );
        self.buf
    }
}

impl<const N: usize> Default for ArrayWriter<N> {
    fn default() -> Self {
        Self::new()
    }
}
