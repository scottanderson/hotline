//! [`myTran_DownloadFldr`] (210)/[`myTran_UploadFldr`] (213) item stepping: the
//! per-item header sent before each file/folder, and the action a
//! receiver replies with to control what happens next.
//!
//! [`myTran_DownloadFldr`]: crate::Opcode::DownloadFldr
//! [`myTran_UploadFldr`]: crate::Opcode::UploadFldr

use num_enum::{FromPrimitive, IntoPrimitive};

use crate::TryEncode;
use crate::error::Result;
use crate::text_encoding::Encoding;
use crate::types::{HlPath, ResumeData};
use crate::wire::{ArrayReader, ArrayWriter, SliceReader, TextWriter, Writer};

/// Action a folder transfer's receiver sends to control what the sender
/// does with the item it was just told about.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromPrimitive, IntoPrimitive)]
#[repr(u16)]
pub enum FolderAction {
    /// Start sending/receiving this item's data (1).
    /// Original: `dlFldrAction_SendFile`.
    SendFile = 1,
    /// Resume this item's data from `File resume data` (2).
    /// Original: `dlFldrAction_ResumeFile`.
    ResumeFile = 2,
    /// Skip this item; advance to the next one (3).
    /// Original: `dlFldrAction_NextFile`.
    NextFile = 3,
    /// Not recognized by this build.
    #[num_enum(catch_all)]
    Unknown(u16),
}

impl FolderAction {
    /// Encode a [`Self::ResumeFile`] action and the data that follows it:
    /// `action(2) | size(2) | resume_data`.
    #[must_use]
    pub fn encode_resume_data(resume_data: ResumeData) -> [u8; 4 + ResumeData::LEN] {
        let size = const {
            assert!(ResumeData::LEN <= u16::MAX as usize);
            ResumeData::LEN as u16
        };
        ArrayWriter::new()
            .u16(Self::ResumeFile.into())
            .u16(size)
            .bytes(&resume_data.encode())
            .finish()
    }
}

/// One item's header on a folder transfer connection: a folder flag and
/// the item's path from the root folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderItemHeader {
    /// Whether this item is a folder (no data follows) or a file. Any
    /// odd flag value decodes as a folder.
    pub is_folder: bool,
    /// Path from the transfer's root to this item, root not included.
    pub path: HlPath,
}

impl FolderItemHeader {
    /// `is_folder(2)`, the fixed prefix of the body before `path`.
    const LEN: usize = 2;

    /// Decode `is_folder(2) | path` from `body`, the bytes already read
    /// past the wire form's own leading `size` field.
    pub fn decode_body(body: &[u8], encoding: Encoding) -> Result<Self> {
        let mut slice = SliceReader::new(body);
        let mut r = slice.array::<{ Self::LEN }>().map(ArrayReader::new)?;
        let is_folder = r.u16() & 1 != 0;
        r.finish();
        let path = HlPath::decode(slice.rest(), encoding)?;
        Ok(Self { is_folder, path })
    }
}

impl TryEncode for FolderItemHeader {
    /// Append the full wire form: `size(2) | is_folder(2) | path`,
    /// `size` covering everything after itself. Fails if the path does
    /// not encode, or if `size` is over 65535.
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        w.len_prefixed_block("folder item", |w| {
            w.u16(self.is_folder.into()).path(&self.path)
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProtoError;
    use crate::text_encoding;
    use crate::wire::VecWriter;

    #[test]
    fn folder_item_header_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let header = FolderItemHeader {
            is_folder: true,
            path: HlPath::new(["Sub", "Deeper"]),
        };
        let bytes = header.try_encode(encoding)?;
        // `size` covers everything after itself.
        let size = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
        assert_eq!(bytes.len(), 2 + size);
        let decoded = FolderItemHeader::decode_body(&bytes[2..], encoding)?;
        assert_eq!(decoded, header);
        Ok(())
    }

    #[test]
    fn folder_item_header_round_trips_a_file() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let header = FolderItemHeader {
            is_folder: false,
            path: HlPath::new(["a.txt"]),
        };
        let bytes = header.try_encode(encoding)?;
        let decoded = FolderItemHeader::decode_body(&bytes[2..], encoding)?;
        assert_eq!(decoded, header);
        Ok(())
    }

    #[test]
    fn folder_item_header_treats_an_even_flag_as_a_file() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let body = VecWriter::new()
            .u16(2)
            .bytes(&HlPath::new(["a.txt"]).try_encode(encoding)?)
            .finish();
        let decoded = FolderItemHeader::decode_body(&body, encoding)?;
        assert!(!decoded.is_folder);
        Ok(())
    }

    #[test]
    fn folder_item_header_refuses_a_size_over_65535() {
        let header = FolderItemHeader {
            is_folder: false,
            path: HlPath::new(vec!["x".repeat(255); 254]),
        };
        assert!(matches!(
            header.try_encode(text_encoding::DEFAULT),
            Err(ProtoError::TooLong {
                what: "folder item",
                len: 65536
            })
        ));
    }

    #[test]
    fn folder_action_round_trips_known_values() {
        assert_eq!(FolderAction::from(1u16), FolderAction::SendFile);
        assert_eq!(FolderAction::from(2u16), FolderAction::ResumeFile);
        assert_eq!(FolderAction::from(3u16), FolderAction::NextFile);
        assert_eq!(FolderAction::from(99u16), FolderAction::Unknown(99));
    }
}
