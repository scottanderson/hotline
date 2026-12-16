//! The kinds that a [`Transaction`](super::Transaction) can be known to
//! have.

use std::fmt;
use std::marker::PhantomData;

use crate::field::{Built, Received};
use crate::opcode::Opcode;

/// What a transaction is known to be: its direction and its type.
pub trait Kind: sealed::Sealed {
    /// The state of the fields: [`Built`] to send, or [`Received`] off
    /// the wire.
    type FieldState: Clone + fmt::Debug + Eq;
}

/// A request read off the wire.
#[derive(Clone, PartialEq, Eq)]
pub enum IncomingRequest {}

/// A reply read off the wire.
#[derive(Clone, PartialEq, Eq)]
pub enum IncomingReply {}

/// A request to send, before it has its `id`.
#[derive(Clone, PartialEq, Eq)]
pub struct OutgoingRequest<'a>(PhantomData<Built<'a>>);

/// A request with its `id`, ready to send.
#[derive(Clone, PartialEq, Eq)]
pub struct StampedRequest<'a>(PhantomData<Built<'a>>);

/// A reply to send.
#[derive(Clone, PartialEq, Eq)]
pub enum OutgoingReply {}

impl Kind for IncomingRequest {
    type FieldState = Received;
}

impl sealed::Sealed for IncomingRequest {
    type Type = Opcode;
    type Id = u32;
    type Error = ();
    type Incoming = Self;
}

impl Kind for IncomingReply {
    type FieldState = Received;
}

impl sealed::Sealed for IncomingReply {
    type Type = ();
    type Id = u32;
    type Error = u32;
    type Incoming = Self;
}

impl<'a> Kind for OutgoingRequest<'a> {
    type FieldState = Built<'a>;
}

impl sealed::Sealed for OutgoingRequest<'_> {
    type Type = Opcode;
    type Id = ();
    type Error = ();
    type Incoming = IncomingRequest;
}

impl<'a> Kind for StampedRequest<'a> {
    type FieldState = Built<'a>;
}

impl sealed::Sealed for StampedRequest<'_> {
    type Type = Opcode;
    type Id = u32;
    type Error = ();
    type Incoming = IncomingRequest;
}

impl Kind for OutgoingReply {
    type FieldState = Built<'static>;
}

impl sealed::Sealed for OutgoingReply {
    type Type = ();
    type Id = u32;
    type Error = u32;
    type Incoming = IncomingReply;
}

pub(super) mod sealed {
    use std::fmt;

    use crate::field::Received;
    use crate::opcode::Opcode;

    /// How a stored `type` goes on the wire.
    pub trait WireType: Copy + fmt::Debug + Eq {
        /// `true` for a reply.
        const IS_REPLY: bool;

        /// The wire `type` value.
        fn to_wire(self) -> u16;
    }

    impl WireType for Opcode {
        const IS_REPLY: bool = false;

        fn to_wire(self) -> u16 {
            u16::from(self)
        }
    }

    impl WireType for () {
        const IS_REPLY: bool = true;

        fn to_wire(self) -> u16 {
            0
        }
    }

    /// How a stored `id` or `error` goes on the wire.
    pub trait WireU32: Copy + fmt::Debug + Eq {
        /// The wire value.
        fn to_wire(self) -> u32;
    }

    impl WireU32 for u32 {
        fn to_wire(self) -> u32 {
            self
        }
    }

    impl WireU32 for () {
        fn to_wire(self) -> u32 {
            0
        }
    }

    /// The parts of a [`Kind`](super::Kind) that only this crate uses.
    pub trait Sealed {
        /// What the transaction stores for its wire `type`: an
        /// [`Opcode`] for a request, and nothing for a reply.
        type Type: WireType;

        /// What the transaction stores for its wire `id`: a `u32` once
        /// it has an ID, and nothing before.
        type Id: WireU32;

        /// What the transaction stores for its wire `error`: a `u32` for
        /// a reply, and nothing for a request.
        type Error: WireU32;

        /// The kind of this transaction as a peer reads it.
        type Incoming: super::Kind<FieldState = Received>
            + Sealed<Type = Self::Type, Id = u32, Error = Self::Error>;
    }
}
