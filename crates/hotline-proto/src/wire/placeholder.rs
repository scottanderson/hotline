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
    ///
    /// # Panics
    ///
    /// In a debug build, if `out` is shorter than the end of the prefix.
    pub(crate) fn fill(self, out: &mut [u8], bytes: [u8; N]) {
        let slot = out.get_mut(self.at..).and_then(<[u8]>::first_chunk_mut);
        debug_assert!(
            slot.is_some(),
            "the prefix at {} is past the end of the buffer",
            self.at
        );
        if let Some(slot) = slot {
            *slot = bytes;
        }
    }

    /// The length of the bytes in `out` after the prefix, or 0 if `out` is
    /// shorter than the prefix.
    ///
    /// # Panics
    ///
    /// In a debug build, if `out` is shorter than the end of the prefix.
    pub(crate) fn body_len(&self, out: &[u8]) -> usize {
        let body = out.get(self.at..).and_then(<[u8]>::split_first_chunk::<N>);
        debug_assert!(
            body.is_some(),
            "the prefix at {} is past the end of the buffer",
            self.at
        );
        body.map_or(0, |(_, body)| body.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "the prefix at 1 is past the end of the buffer")]
    fn fill_panics_in_debug_builds_when_the_buffer_ends_before_the_prefix() {
        let mut out = vec![9];
        let prefix = Placeholder::<2>::new(&mut out);
        out.truncate(2);
        prefix.fill(&mut out, [0, 3]);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "the prefix at 1 is past the end of the buffer")]
    fn body_len_panics_in_debug_builds_when_the_buffer_ends_before_the_prefix() {
        let mut out = vec![9];
        let prefix = Placeholder::<2>::new(&mut out);
        out.truncate(2);
        prefix.body_len(&out);
    }
}
