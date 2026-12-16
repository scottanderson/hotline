//! [`ClientEvent`]: an event on the stream that
//! [`HotlineClient::connect`](crate::HotlineClient::connect) returns.

use hotline_proto::{IncomingRequest, Transaction};

/// An event from the server that no caller waits for.
#[derive(Debug)]
pub enum ClientEvent {
    /// A request from the server, such as [`myTran_ServerMsg`] (104).
    ///
    /// [`myTran_ServerMsg`]: hotline_proto::Opcode::ServerMsg
    Request(Transaction<IncomingRequest>),
    /// The [`myField_ErrorText`] (100) of a reply with error code 0. A
    /// reply with a nonzero error code gives its text in
    /// [`ClientError::Server`](crate::ClientError::Server).
    ///
    /// [`myField_ErrorText`]: hotline_proto::FieldId::ErrorText
    ErrorText(String),
}
