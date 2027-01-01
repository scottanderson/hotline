//! Wire-level implementation of the Hotline (`TRTP`) protocol.
//!
//! This crate is intentionally I/O-free: it only encodes/decodes byte
//! buffers into protocol structures (handshake, transaction header,
//! fields, and the composite types the field table refers to). The async
//! socket handling lives in `hotline-client` / `hotline-server`.

#![cfg_attr(test, allow(clippy::arithmetic_side_effects))]

pub mod consts;
mod decode;
mod encode;
mod error;
mod field;
mod fields;
mod handshake;
#[cfg(test)]
mod hl_protocol_md;
pub mod htxf;
pub(crate) mod numbers;
mod opcode;
pub mod text_encoding;
mod transaction;
pub mod types;
pub mod wire;

pub use decode::Decode;
pub use encode::{Encode, TryEncode};
pub use error::{ProtoError, Result};
pub use field::{Built, Field, FieldId, FieldValue, Fields, Received};
pub use handshake::{ClientHandshake, SUB_PROTOCOL_HOTLINE, ServerHandshake};
pub use opcode::Opcode;
pub use transaction::{
    Incoming, IncomingReply, IncomingRequest, Kind, Outgoing, OutgoingReply, OutgoingRequest,
    StampedRequest, TransCounter, Transaction, TransactionHeader,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
