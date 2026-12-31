//! [`Outgoing`]: a transaction to send.

#[cfg(any(test, feature = "test-util"))]
use super::Incoming;
use super::{OutgoingReply, OutgoingRequest, Transaction};
use crate::field::{Built, Field, FieldId};
use crate::opcode::Opcode;
#[cfg(any(test, feature = "test-util"))]
use crate::text_encoding::Encoding;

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

    /// `true` for a reply with a nonzero `error`.
    pub const fn is_error(&self) -> bool {
        match self {
            Self::Request(_) => false,
            Self::Reply(reply) => reply.is_error(),
        }
    }

    /// Find the first field with the given ID, if present.
    pub fn field(&self, id: FieldId) -> Option<&Field<Built<'static>>> {
        match self {
            Self::Request(request) => request.field(id),
            Self::Reply(reply) => reply.field(id),
        }
    }

    /// This transaction as a peer reads it after an encode with
    /// `encoding`.
    #[cfg(any(test, feature = "test-util"))]
    pub fn received(&self, encoding: Encoding) -> crate::error::Result<Incoming> {
        match self {
            Self::Request(request) => request.received(encoding).map(Incoming::Request),
            Self::Reply(reply) => reply.received(encoding).map(Incoming::Reply),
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
