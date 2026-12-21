//! [`ArrayReader`]: the reader of an `N`-byte array.

use crate::wire::FixedDecode;

/// A reader over an `N`-byte array, such as bytes read from a socket.
pub struct ArrayReader<const N: usize> {
    buf: [u8; N],
    pos: usize,
}

impl<const N: usize> ArrayReader<N> {
    /// Start reading from the front of `buf`.
    pub const fn new(buf: [u8; N]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Read a big-endian `u8`.
    pub const fn u8(&mut self) -> u8 {
        u8::from_be_bytes(self.take())
    }

    /// Read a big-endian `u16`.
    pub const fn u16(&mut self) -> u16 {
        u16::from_be_bytes(self.take())
    }

    /// Read a big-endian `u32`.
    pub const fn u32(&mut self) -> u32 {
        u32::from_be_bytes(self.take())
    }

    /// Read a big-endian `u64`.
    pub const fn u64(&mut self) -> u64 {
        u64::from_be_bytes(self.take())
    }

    /// Read exactly `L` raw bytes.
    ///
    /// # Panics
    /// Panics if fewer than `L` bytes remain in the buffer.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "a wire struct reads its own fixed size"
    )]
    pub const fn take<const L: usize>(&mut self) -> [u8; L] {
        let mut out = [0u8; L];
        out.copy_from_slice(self.buf.split_at(self.pos).1.split_at(L).0);
        self.pos += L;
        out
    }

    /// Read a [`FixedDecode`] value.
    ///
    /// # Panics
    /// Panics if fewer than `L` bytes remain in the buffer.
    pub fn get<T: FixedDecode<Bytes = [u8; L]>, const L: usize>(&mut self) -> T {
        T::from_bytes(self.take())
    }

    /// Bytes consumed so far.
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Finish reading.
    ///
    /// # Panics
    /// In debug builds, panics if fewer than `N` bytes were read.
    pub const fn finish(self) {
        debug_assert!(
            self.pos == N,
            "ArrayReader finished after reading fewer than N bytes"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::HlDate;
    use crate::wire::{ArrayWriter, VecWriter, Writer};

    #[test]
    fn reads_back_what_was_written() {
        let bytes = ArrayWriter::<8>::new()
            .u16(0x1234)
            .u16(0x5678)
            .u32(0x9abc_def0)
            .finish();

        let mut r = ArrayReader::new(bytes);
        let a = r.u16();
        let b = r.u16();
        let c = r.u32();
        assert_eq!((a, b, c), (0x1234, 0x5678, 0x9abc_def0));
        assert_eq!(r.position(), 8);
        r.finish();
    }

    #[test]
    fn get_reads_a_fixed_value() {
        let date = HlDate {
            year: 2026,
            milliseconds: 5,
            seconds: 60,
        };
        let mut r = ArrayReader::new(ArrayWriter::<10>::new().put(&date).u16(7).finish());
        let got: HlDate = r.get();
        assert_eq!(got, date);
        assert_eq!(r.u16(), 7);
        r.finish();
    }

    #[test]
    #[should_panic]
    fn finishing_early_panics_in_debug_builds_on_read_too() {
        let r = ArrayReader::new([0, 0, 0, 0]);
        r.finish();
    }

    #[test]
    #[should_panic]
    fn reading_past_the_end_panics() {
        let mut r = ArrayReader::new([0, 0]);
        r.u16();
        r.u16(); // nothing left
    }

    #[test]
    fn fixed_and_growable_share_the_same_builder_methods() {
        let fixed = ArrayWriter::<4>::new().u16(1).u16(2).finish().to_vec();
        let grown = VecWriter::new().u16(1).u16(2).finish();
        assert_eq!(fixed, grown);
    }
}
