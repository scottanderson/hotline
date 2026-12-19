//! [`ArrayWriter`]: the writer of an `N`-byte array.

/// A sequential, consuming-builder-style writer of a stack-allocated
/// `[u8; N]`: `ArrayWriter::new().u32(x).u16(y).finish()`.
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
    pub fn u8(self, value: u8) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u16`.
    pub fn u16(self, value: u16) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u32`.
    pub fn u32(self, value: u32) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write a big-endian `u64`.
    pub fn u64(self, value: u64) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    /// Write raw bytes, such as a magic number, or another type's own
    /// fixed-size `encode()` output.
    ///
    /// # Panics
    /// Panics if fewer than `bytes.len()` bytes remain in the buffer.
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        let end = self.pos.saturating_add(bytes.len());
        self.buf[self.pos..end].copy_from_slice(bytes);
        self.pos = end;
        self
    }

    /// Write zero bytes up to offset `at`.
    ///
    /// # Panics
    /// If more than `at` bytes are written already, or if `at` is past
    /// the end.
    pub fn pad_to(mut self, at: usize) -> Self {
        assert!(self.pos <= at, "pad_to went back");
        assert!(at <= N, "pad_to went past the end");
        self.pos = at;
        self
    }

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

impl<const N: usize> Default for ArrayWriter<N> {
    fn default() -> Self {
        Self::new()
    }
}
