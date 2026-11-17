//! [`HtxfMiss`]: why an `HTXF` header gets no transfer.

use std::net::IpAddr;

/// Why [`SharedState::take_htxf_transfer`] keeps a transfer.
///
/// [`SharedState::take_htxf_transfer`]: super::SharedState::take_htxf_transfer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HtxfMiss {
    /// No transfer of the header's type has the reference.
    NotFound,
    /// The transfer belongs to a session at `expected`.
    WrongAddress { expected: IpAddr },
}
