//! [`Placeholder`]: a prefix written after the data that it describes.

/// The place of an `N`-byte prefix in a buffer, before its value is known.
#[must_use = "fill the placeholder after the data"]
pub(crate) struct Placeholder<const N: usize> {
    /// The offset of the prefix in the buffer.
    at: usize,
}

impl<const N: usize> Placeholder<N> {
    /// Append `N` zero bytes to `out` for the prefix.
    pub(crate) fn new(out: &mut Vec<u8>) -> Self {
        let at = out.len();
        out.extend_from_slice(&[0; N]);
        Self { at }
    }

    /// Write `bytes` over the zero bytes. Does nothing if `out` is shorter
    /// than the end of the prefix.
    pub(crate) fn fill(self, out: &mut [u8], bytes: [u8; N]) {
        if let Some(slot) = out.get_mut(self.at..).and_then(<[u8]>::first_chunk_mut) {
            *slot = bytes;
        }
    }
}
