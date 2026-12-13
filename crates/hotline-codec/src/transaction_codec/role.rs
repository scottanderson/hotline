//! The end of the connection that a [`TransactionCodec`](super::TransactionCodec) serves.

/// The end of the connection that a codec serves. A [`Client`] encodes
/// requests. A [`Server`] encodes replies and requests.
pub trait Role: sealed::Sealed {}

/// The client's end of a connection.
#[derive(Debug)]
pub enum Client {}

/// The server's end of a connection.
#[derive(Debug)]
pub enum Server {}

impl Role for Client {}

impl Role for Server {}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Client {}
    impl Sealed for super::Server {}
}
