//! The [`Decode`] trait.

use crate::error::Result;
use crate::wire::{FixedDecode, SliceReader};

/// A value that a [`SliceReader`] in the state `E` reads, such as a
/// [`NewsArticleSummary`] after [`SliceReader::with_encoding`]. Each
/// [`FixedDecode`] value is a `Decode` value in each state.
///
/// [`NewsArticleSummary`]: crate::types::NewsArticleSummary
#[diagnostic::on_unimplemented(
    message = "a reader in the state `{E}` cannot read `{Self}`",
    note = "a value with text needs `with_encoding` first"
)]
pub trait Decode<E>: Sized {
    /// Read the value from `r`.
    ///
    /// # Errors
    ///
    /// The error of a read that fails.
    fn decode_from(r: &mut SliceReader<'_, E>) -> Result<Self>;
}

impl<T: FixedDecode<Bytes = [u8; L]>, const L: usize, E> Decode<E> for T {
    fn decode_from(r: &mut SliceReader<'_, E>) -> Result<Self> {
        r.array().map(T::from_bytes)
    }
}
