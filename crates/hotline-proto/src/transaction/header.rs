//! [`TransactionHeader`]: a transaction's raw 20-byte wire prefix,
//! decoded before its fields are readable. See the
//! [module docs](crate::transaction) for why this is a separate type
//! from [`crate::transaction::Transaction`].

use crate::error::Result;
use crate::field::{FieldList, Received};
use crate::opcode::TransactionType;
use crate::text_encoding::Encoding;
use crate::transaction::Transaction;
use crate::wire::ArrayReader;

/// A transaction's raw 20-byte wire prefix, decoded before its fields are
/// readable. See the [module docs](crate::transaction) for why this is a
/// separate type from [`Transaction`].
#[derive(Debug)]
pub struct TransactionHeader {
    pub(super) r#type: TransactionType,
    pub(super) id: u32,
    pub(super) error: u32,
    total_size: u32,
    data_size: u32,
}

impl TransactionHeader {
    /// Wire length in bytes: `type(4) | id(4) | error(4) | total_size(4) |
    /// data_size(4)`.
    pub const LEN: usize = 20;

    /// Decode the fixed-size prefix only (through `data_size`).
    /// [`TransactionHeader::data_size`] says how many more bytes to read,
    /// then [`TransactionHeader::finish_decode`] parses them.
    pub fn decode(buf: &[u8; Self::LEN]) -> Self {
        let mut r = ArrayReader::new(*buf);
        let wire_type = r.u32();
        let id = r.u32();
        let error = r.u32();
        let total_size = r.u32();
        let data_size = r.u32();
        r.finish();
        Self {
            r#type: TransactionType::from_wire(wire_type),
            id,
            error,
            total_size,
            data_size,
        }
    }

    /// Bytes to read after [`TransactionHeader::decode`], before
    /// [`TransactionHeader::finish_decode`] can run: `data_size`, i.e. the
    /// 2-byte field count plus every field's bytes.
    pub const fn data_size(&self) -> u32 {
        self.data_size
    }

    /// `total_size`: this transaction's total size across every part of a split
    /// transaction. Equals [`TransactionHeader::data_size`] unless the
    /// sender split this transaction across multiple parts.
    pub const fn total_size(&self) -> u32 {
        self.total_size
    }

    /// The transaction ID this part belongs to; parts of one split
    /// transaction share both this and
    /// [`TransactionHeader::is_reply`].
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// `true` if this part is a reply.
    pub const fn is_reply(&self) -> bool {
        matches!(self.r#type, TransactionType::Reply)
    }

    /// Finish decoding into a [`Transaction`]: `body` is the field count
    /// followed by the fields, either one part's own bytes or several
    /// parts reassembled.
    /// Text fields keep `encoding`.
    pub fn finish_decode(
        self,
        body: &[u8],
        encoding: &'static Encoding,
    ) -> Result<Transaction<Received>> {
        let fields = FieldList::decode(body, encoding)?;
        Ok(Transaction {
            r#type: self.r#type,
            id: self.id,
            error: self.error,
            fields,
        })
    }
}
