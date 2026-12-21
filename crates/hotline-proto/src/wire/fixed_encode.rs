//! [`FixedEncode`]: a value with a wire form of a fixed size.

/// A value whose wire bytes have a fixed size, such as a
/// [`TransactionHeader`]. [`Writer::put`] and [`ArrayWriter::put`]
/// write it.
///
/// [`TransactionHeader`]: crate::TransactionHeader
/// [`Writer::put`]: crate::wire::Writer::put
/// [`ArrayWriter::put`]: crate::wire::ArrayWriter::put
pub trait FixedEncode<const LEN: usize> {
    /// The wire bytes of this value.
    fn encode(&self) -> [u8; LEN];
}
