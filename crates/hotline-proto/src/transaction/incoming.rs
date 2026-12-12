//! [`Incoming`]: a transaction read off the wire.

use crate::error::{ProtoError, Result};
use crate::field::{Field, FieldId, Fields, Received};
use crate::opcode::Opcode;
use crate::text_encoding::Encoding;

use super::{IncomingReply, IncomingRequest, Transaction, TransactionHeader};

/// A transaction read off the wire: a request or a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Incoming {
    /// A request, from a client or from the server.
    Request(Transaction<IncomingRequest>),
    /// A reply to a request that this end sent.
    Reply(Transaction<IncomingReply>),
}

impl Incoming {
    /// Decode a complete, single-part transaction (prefix + body) from
    /// one contiguous buffer.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let prefix: &[u8; TransactionHeader::LEN] = buf
            .get(..TransactionHeader::LEN)
            .map(TryInto::try_into)
            .and_then(std::result::Result::ok)
            .ok_or(ProtoError::UnexpectedEof {
                needed: TransactionHeader::LEN,
                available: buf.len(),
            })?;
        let header = TransactionHeader::decode(prefix);
        let body_end = (header.data_size() as usize).saturating_add(TransactionHeader::LEN);
        let body = buf
            .get(TransactionHeader::LEN..body_end)
            .ok_or(ProtoError::UnexpectedEof {
                needed: body_end,
                available: buf.len(),
            })?;
        header.finish_decode(body, encoding)
    }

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
    pub fn field(&self, id: FieldId) -> Option<&Field<Received>> {
        match self {
            Self::Request(request) => request.field(id),
            Self::Reply(reply) => reply.field(id),
        }
    }

    /// Find all fields with the given ID.
    pub fn fields(&self, id: FieldId) -> impl Iterator<Item = &Field<Received>> {
        let fields = match self {
            Self::Request(request) => &request.fields,
            Self::Reply(reply) => &reply.fields,
        };
        Fields(fields).fields(id)
    }

    /// `id`'s field as text, if present.
    pub fn string(&self, id: FieldId) -> Option<String> {
        match self {
            Self::Request(request) => request.string(id),
            Self::Reply(reply) => reply.string(id),
        }
    }

    /// The request, if this is one.
    pub fn into_request(self) -> Option<Transaction<IncomingRequest>> {
        match self {
            Self::Request(request) => Some(request),
            Self::Reply(_) => None,
        }
    }

    /// The reply, if this is one.
    pub fn into_reply(self) -> Option<Transaction<IncomingReply>> {
        match self {
            Self::Request(_) => None,
            Self::Reply(reply) => Some(reply),
        }
    }
}
