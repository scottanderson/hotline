//! [`TransactionHeader`]: a transaction's raw 20-byte wire prefix,
//! decoded before its fields are readable. See the
//! [module docs](crate::transaction) for why this is a separate type
//! from [`crate::transaction::Transaction`].

use crate::error::Result;
use crate::field::{FieldList, Received};
use crate::opcode::{Opcode, TransactionType};
use crate::text_encoding::Encoding;
use crate::transaction::Transaction;
use crate::wire::ArrayReader;

/// A transaction's raw 20-byte wire prefix, decoded before its fields are
/// readable. See the [module docs](crate::transaction) for why this is a
/// separate type from [`Transaction`].
#[derive(Debug)]
pub struct TransactionHeader {
    pub(super) is_reply: bool,
    pub(super) r#type: u16,
    pub(super) id: u32,
    pub(super) error: u32,
    total_size: u32,
    data_size: u32,
}

impl TransactionHeader {
    /// Wire length in bytes: `flag(1) | is_reply(1) | type(2) | id(4) |
    /// error(4) | total_size(4) | data_size(4)`.
    pub const LEN: usize = 20;

    /// Decode the fixed-size prefix only (through `data_size`).
    /// [`TransactionHeader::data_size`] says how many more bytes to read,
    /// then [`TransactionHeader::finish_decode`] parses them.
    pub const fn decode(buf: &[u8; Self::LEN]) -> Self {
        let mut r = ArrayReader::new(*buf);
        let _flag = r.u8();
        let is_reply = r.u8() != 0;
        let r#type = r.u16();
        let id = r.u32();
        let error = r.u32();
        let total_size = r.u32();
        let data_size = r.u32();
        r.finish();
        Self {
            is_reply,
            r#type,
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
        self.is_reply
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
            r#type: TransactionType::from(&self),
            id: self.id,
            error: self.error,
            fields,
        })
    }
}

impl From<&TransactionHeader> for TransactionType {
    /// A header with `is_reply` set is a reply, whatever its `type`.
    fn from(header: &TransactionHeader) -> Self {
        if header.is_reply {
            return TransactionType::Reply;
        }
        TransactionType::Request(Opcode::from(header.r#type))
    }
}
