//! [`Outgoing`]: a transaction to send.

use crate::error::Result;
use crate::field::{Built, Field, FieldId};
use crate::opcode::Opcode;
use crate::text_encoding::Encoding;

#[cfg(any(test, feature = "test-util"))]
use super::Incoming;
use super::{OutgoingReply, OutgoingRequest, Transaction};

/// A transaction to send: a request or a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outgoing {
    /// A request, before it has its `id`.
    Request(Transaction<OutgoingRequest<'static>>),
    /// A reply to a request from the peer.
    Reply(Transaction<OutgoingReply>),
}

impl Outgoing {
    /// The opcode of a request, or `None` for a reply.
    pub const fn opcode(&self) -> Option<Opcode> {
        match self {
            Self::Request(request) => Some(request.opcode()),
            Self::Reply(_) => None,
        }
    }

    /// `true` if bit 0 of `error` is set.
    pub const fn is_error(&self) -> bool {
        match self {
            Self::Request(request) => request.is_error(),
            Self::Reply(reply) => reply.is_error(),
        }
    }

    /// The transaction ID.
    pub const fn id(&self) -> u32 {
        match self {
            Self::Request(request) => request.id(),
            Self::Reply(reply) => reply.id(),
        }
    }

    /// Find the first field with the given ID, if present.
    pub fn field(&self, id: FieldId) -> Option<&Field<Built<'static>>> {
        match self {
            Self::Request(request) => request.field(id),
            Self::Reply(reply) => reply.field(id),
        }
    }

    /// The bytes of [`Transaction::encode`].
    pub fn encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        match self {
            Self::Request(request) => request.encode(encoding),
            Self::Reply(reply) => reply.encode(encoding),
        }
    }

    /// This transaction as a peer reads it after [`Outgoing::encode`] with
    /// `encoding`.
    #[cfg(any(test, feature = "test-util"))]
    pub fn received(&self, encoding: Encoding) -> Incoming {
        match self {
            Self::Request(request) => Incoming::Request(request.received(encoding)),
            Self::Reply(reply) => Incoming::Reply(reply.received(encoding)),
        }
    }

    /// The reply, if this is one.
    pub fn into_reply(self) -> Option<Transaction<OutgoingReply>> {
        match self {
            Self::Request(_) => None,
            Self::Reply(reply) => Some(reply),
        }
    }
}

impl From<Transaction<OutgoingRequest<'static>>> for Outgoing {
    fn from(request: Transaction<OutgoingRequest<'static>>) -> Self {
        Self::Request(request)
    }
}

impl From<Transaction<OutgoingReply>> for Outgoing {
    fn from(reply: Transaction<OutgoingReply>) -> Self {
        Self::Reply(reply)
    }
}
