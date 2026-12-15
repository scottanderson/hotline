//! The [`TryEncode`] impls of the transactions that go on the wire as they
//! are.

use super::{OutgoingReply, StampedRequest, Transaction};
use crate::TryEncode;
use crate::error::Result;
use crate::text_encoding::Encoding;

impl TryEncode for Transaction<StampedRequest<'_>> {
    /// Append the 20-byte fixed prefix, then the [`Fields`] as the body.
    ///
    /// [`Fields`]: crate::Fields
    fn try_encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()> {
        self.write_frame(encoding, out)
    }
}

impl TryEncode for Transaction<OutgoingReply> {
    /// Append the 20-byte fixed prefix, then the [`Fields`] as the body.
    ///
    /// [`Fields`]: crate::Fields
    fn try_encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()> {
        self.write_frame(encoding, out)
    }
}
