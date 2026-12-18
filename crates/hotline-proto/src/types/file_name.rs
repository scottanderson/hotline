//! [`FileNameWithInfo`]: the packed `myField_FileNameWithInfo` (200) record.

use crate::Encode;
use crate::error::Result;
use crate::text_encoding::Encoding;
use crate::wire::{ArrayReader, SliceReader, VecWriter, Writer};

/// The type code of a file whose upload has not finished.
pub const PARTIAL_TYPE: [u8; 4] = *b"HTft";

/// The creator code of a file whose upload has not finished.
pub const PARTIAL_CREATOR: [u8; 4] = *b"HTLC";

/// The packed [`myField_FileNameWithInfo`] (200) record from
/// [`myTran_GetFileNameList`] (200) replies.
///
/// [`myField_FileNameWithInfo`]: crate::FieldId::FileNameWithInfo
/// [`myTran_GetFileNameList`]: crate::Opcode::GetFileNameList
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNameWithInfo {
    /// 4-character Mac type code, or `"fldr"` for a folder.
    pub file_type: [u8; 4],
    /// 4-character Mac creator code.
    pub creator: [u8; 4],
    /// A file's size in bytes, or the number of entries in a folder.
    pub size: u32,
    /// File/folder name.
    pub name: Box<str>,
}

impl FileNameWithInfo {
    /// Byte length of the fixed part, before the variable-length name:
    /// `file_type(4) | creator(4) | size(4) | reserved(4) |
    /// name_script(2) | name_len(2)`.
    const LEN: usize = 20;

    /// The longest name in an entry, in bytes.
    const MAX_NAME_LEN: u16 = 255;

    /// Decode from a field's raw data.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let mut slice = SliceReader::new(buf);
        let mut r = slice.array::<{ Self::LEN }>().map(ArrayReader::new)?;
        let file_type = r.take();
        let creator = r.take();
        let size = r.u32();
        let _reserved = r.u32();
        let _name_script = r.u16();
        let name_len = r.u16();
        r.finish();
        let bytes = slice.bytes(name_len.into())?;
        let name = encoding.decode(bytes);
        Ok(Self {
            file_type,
            creator,
            size,
            name: name.into(),
        })
    }

    /// `true` if the type and creator mark an upload that has not finished.
    pub fn is_partial_upload(&self) -> bool {
        self.file_type == PARTIAL_TYPE && self.creator == PARTIAL_CREATOR
    }

    /// `true` if `file_type == "fldr"`.
    pub fn is_folder(&self) -> bool {
        &self.file_type == b"fldr"
    }
}

impl Encode for FileNameWithInfo {
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.encode(encoding));
    }

    /// Encode to the packed wire representation. Cuts the name at a whole
    /// character to 255 bytes.
    fn encode(&self, encoding: Encoding) -> Vec<u8> {
        VecWriter::with_capacity(self.name.len().saturating_add(Self::LEN))
            .bytes(&self.file_type)
            .bytes(&self.creator)
            .u32(self.size)
            .u32(0) // reserved
            .u16(0) // name script
            .with_encoding(encoding)
            .wstring(&self.name, Self::MAX_NAME_LEN)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;

    #[test]
    fn is_partial_upload_needs_both_codes() {
        let mut file = FileNameWithInfo {
            file_type: PARTIAL_TYPE,
            creator: PARTIAL_CREATOR,
            size: 0,
            name: "a".into(),
        };
        assert!(file.is_partial_upload());
        file.creator = *b"ttxt";
        assert!(!file.is_partial_upload());
    }

    #[test]
    fn file_name_with_info_round_trips() {
        let encoding = text_encoding::DEFAULT;
        let file = FileNameWithInfo {
            file_type: *b"fldr",
            creator: *b"\0\0\0\0",
            size: 0,
            name: "Uploads".into(),
        };
        let bytes = file.encode(encoding);
        let decoded = FileNameWithInfo::decode(&bytes, encoding).unwrap();
        assert_eq!(decoded, file);
        assert!(decoded.is_folder());
    }

    #[test]
    fn file_name_with_info_cuts_a_name_to_255_bytes() {
        let encoding = text_encoding::DEFAULT;
        let file = FileNameWithInfo {
            file_type: *b"TEXT",
            creator: *b"ttxt",
            size: 0,
            name: "x".repeat(256).into(),
        };
        let decoded = FileNameWithInfo::decode(&file.encode(encoding), encoding).unwrap();
        assert_eq!(decoded.name.len(), 255);
    }
}
