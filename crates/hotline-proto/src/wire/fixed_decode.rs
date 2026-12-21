//! [`FixedDecode`]: a value with a wire form of a fixed size.

/// A value that decodes from wire bytes of a fixed size, such as an
/// [`HlDate`]. [`ArrayReader::get`] and [`SliceReader::get`] read it.
///
/// [`HlDate`]: crate::types::HlDate
/// [`ArrayReader::get`]: crate::wire::ArrayReader::get
/// [`SliceReader::get`]: crate::wire::SliceReader::get
pub trait FixedDecode {
    /// The wire bytes, `[u8; Self::LEN]`.
    type Bytes;

    /// The value of the wire bytes `bytes`.
    fn from_bytes(bytes: Self::Bytes) -> Self;
}
