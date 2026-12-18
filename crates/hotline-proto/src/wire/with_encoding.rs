//! [`WithEncoding`]: [`crate::wire::SliceReader`]'s post-encoding typestate.

use crate::text_encoding;

/// [`crate::wire::SliceReader`]'s `E` state once
/// [`crate::wire::SliceReader::with_encoding`] has run: unlocks `pstring`.
#[derive(Debug, Clone, Copy)]
pub struct WithEncoding(pub(crate) text_encoding::Encoding);
