//! The [`TryEncode`] impls of the transactions that go on the wire as they
//! are.

use super::{OutgoingReply, StampedRequest, Transaction};
use crate::TryEncode;
use crate::error::Result;
use crate::wire::TextWriter;

impl TryEncode for Transaction<StampedRequest<'_>> {
    /// Append the 20-byte fixed prefix, then the [`Fields`] as the body.
    ///
    /// [`Fields`]: crate::Fields
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        self.write_frame(w)
    }
}

impl TryEncode for Transaction<OutgoingReply> {
    /// Append the 20-byte fixed prefix, then the [`Fields`] as the body.
    ///
    /// [`Fields`]: crate::Fields
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        self.write_frame(w)
    }
}
