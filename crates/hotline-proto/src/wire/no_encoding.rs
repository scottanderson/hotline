//! [`NoEncoding`]: [`crate::wire::SliceReader`]'s pre-encoding typestate.

/// [`crate::wire::SliceReader`]'s `E` state before
/// [`crate::wire::SliceReader::with_encoding`] has run: `pstring` isn't
/// available yet.
#[derive(Debug, Default)]
pub struct NoEncoding;
