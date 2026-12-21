//! [`TransactionHeader`]: a transaction's raw 20-byte wire prefix,
//! decoded before its fields are readable. See the
//! [module docs](crate::transaction) for why this is a separate type
//! from [`crate::transaction::Transaction`].

use crate::error::Result;
use crate::field::Fields;
use crate::opcode::Opcode;
use crate::text_encoding::Encoding;
use crate::transaction::{Incoming, Transaction};
use crate::wire::{ArrayReader, ArrayWriter, FixedEncode};

/// A transaction's raw 20-byte wire prefix, decoded before its fields are
/// readable.
#[derive(Debug)]
pub struct TransactionHeader {
    /// `true` if this part is a reply.
    pub is_reply: bool,
    /// The opcode of a request. A reply sends 0, and its reader ignores it.
    pub r#type: u16,
    /// The transaction ID. Parts of one split transaction share it and
    /// `is_reply`.
    pub id: u32,
    /// Nonzero on an error reply.
    pub error: u32,
    /// The size of the whole body: the 2-byte field count plus the field
    /// bytes. Equals `data_size` unless the sender split the transaction.
    pub total_size: u32,
    /// The size of the body bytes in this part.
    pub data_size: u32,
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

    /// The 20 bytes of this header on the wire, with the flag byte 0.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let flag = 0;
        ArrayWriter::new()
            .u8(flag)
            .u8(self.is_reply.into())
            .u16(self.r#type)
            .u32(self.id)
            .u32(self.error)
            .u32(self.total_size)
            .u32(self.data_size)
            .finish()
    }

    /// Finish decoding into an [`Incoming`]: `body` is the field count
    /// followed by the fields, either one part's own bytes or several
    /// parts reassembled.
    /// Text fields keep `encoding`. A header with `is_reply` set gives a
    /// reply, whatever its `type`.
    pub fn finish_decode(self, body: &[u8], encoding: Encoding) -> Result<Incoming> {
        let fields = Fields::decode(body, encoding)?;
        Ok(if self.is_reply {
            Incoming::Reply(Transaction {
                r#type: (),
                id: self.id,
                error: self.error,
                fields,
            })
        } else {
            Incoming::Request(Transaction {
                r#type: Opcode::from(self.r#type),
                id: self.id,
                error: (),
                fields,
            })
        })
    }
}

impl FixedEncode<{ TransactionHeader::LEN }> for TransactionHeader {
    fn encode(&self) -> [u8; Self::LEN] {
        Self::encode(self)
    }
}
