//! The transactions that go on the wire as they are.

use super::{OutgoingReply, StampedRequest, Transaction};
use crate::error::Result;
use crate::text_encoding::Encoding;

/// A transaction that goes on the wire as it is: a [`StampedRequest`] or
/// an [`OutgoingReply`].
pub trait Encode {
    /// Append the full transaction to `out`: 20-byte fixed prefix, then
    /// [`Fields::encode`]'s output as the body.
    ///
    /// Fails if `fields.len()` or any field's data exceeds a `u16`
    /// (65535), reachable with attacker-controlled input. On `Err`, `out`
    /// keeps its length from before the call.
    ///
    /// [`Fields::encode`]: crate::field::Fields::encode
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()>;

    /// The bytes that [`Encode::encode_into`] appends, in a new `Vec`.
    fn encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.encode_into(encoding, &mut out)?;
        Ok(out)
    }
}

impl Encode for Transaction<StampedRequest<'_>> {
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()> {
        self.write_frame(encoding, out)
    }
}

impl Encode for Transaction<OutgoingReply> {
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()> {
        self.write_frame(encoding, out)
    }
}
