//! The kinds that a [`Transaction`](super::Transaction) can be known to
//! have.

use crate::opcode::{Opcode, TransactionType};

/// What a transaction is known to be: [`AnyKind`], [`Request`],
/// [`Stamped`] or [`Reply`].
pub trait Kind: sealed::Sealed {
    /// What the transaction stores for its wire `type`.
    type Type: Copy + Eq;

    /// The wire `type` that `stored` stands for.
    fn transaction_type(stored: Self::Type) -> TransactionType;
}

/// A transaction that can be a request or a reply.
#[derive(Clone, PartialEq, Eq)]
pub enum AnyKind {}

/// A request, with its opcode.
#[derive(Clone, PartialEq, Eq)]
pub enum Request {}

/// A request with its `id`, ready to send.
#[derive(Clone, PartialEq, Eq)]
pub enum Stamped {}

/// A reply to a request.
#[derive(Clone, PartialEq, Eq)]
pub enum Reply {}

impl Kind for AnyKind {
    type Type = TransactionType;

    fn transaction_type(stored: Self::Type) -> TransactionType {
        stored
    }
}

impl Kind for Request {
    type Type = Opcode;

    fn transaction_type(stored: Self::Type) -> TransactionType {
        TransactionType::Request(stored)
    }
}

impl Kind for Stamped {
    type Type = Opcode;

    fn transaction_type(stored: Self::Type) -> TransactionType {
        TransactionType::Request(stored)
    }
}

impl Kind for Reply {
    type Type = ();

    fn transaction_type((): Self::Type) -> TransactionType {
        TransactionType::Reply
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::AnyKind {}
    impl Sealed for super::Request {}
    impl Sealed for super::Stamped {}
    impl Sealed for super::Reply {}
}
