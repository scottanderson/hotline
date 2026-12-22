//! [`FlatFileInfo`]: the `INFO` fork of a flattened file object.

use std::borrow::Cow;

use crate::Encode;
use crate::text_encoding::Encoding;
use crate::types::HlDate;
use crate::wire::{ArrayReader, Writer};

/// The `INFO` fork's data: a file's Finder info, dates, name, and comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatFileInfo<'a> {
    /// The sender's operating system, `AMAC` or `MWIN`.
    pub platform: [u8; 4],
    /// The Mac file type.
    pub file_type: [u8; 4],
    /// The Mac creator.
    pub creator: [u8; 4],
    /// The Mac Finder flags (`fdFlags`).
    pub platform_flags: u32,
    /// When the file was made.
    pub created: HlDate,
    /// When the file last changed.
    pub modified: HlDate,
    /// The file's name.
    pub name: Cow<'a, str>,
    /// The file's comment.
    pub comment: Cow<'a, str>,
}

impl Default for FlatFileInfo<'_> {
    fn default() -> Self {
        Self {
            platform: *b"AMAC",
            file_type: [0; 4],
            creator: [0; 4],
            platform_flags: 0,
            created: HlDate::default(),
            modified: HlDate::default(),
            name: Cow::default(),
            comment: Cow::default(),
        }
    }
}

impl FlatFileInfo<'_> {
    /// Byte length of the fields before the name: platform through name size.
    pub(crate) const FIXED_LEN: usize = 72;

    /// The most bytes [`Self::decode`] reads.
    pub const MAX_LEN: usize = Self::FIXED_LEN + 520;

    /// The longest name [`Self::encode`] writes, in bytes.
    pub(crate) const MAX_NAME_LEN: u16 = 63;

    /// The longest comment, in bytes.
    pub const MAX_COMMENT_LEN: u16 = 255;

    /// Decode `INFO` fork data. Reads at most [`Self::MAX_LEN`] bytes, and
    /// a missing byte reads as zero. The comment needs its size field
    /// before the end of `buf`, and stops at the end of `buf`.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Self {
        let buf = buf.get(..Self::MAX_LEN).unwrap_or(buf);
        let len = buf.len();
        // Two more bytes so a comment size at the last byte reads in full.
        let mut data = [0u8; Self::MAX_LEN + 2];
        data.iter_mut().zip(buf).for_each(|(d, &b)| *d = b);

        let fixed = data.first_chunk().copied().unwrap_or([0; Self::FIXED_LEN]);
        let mut r = ArrayReader::new(fixed);
        let platform = r.take();
        let file_type = r.take();
        let creator = r.take();
        let _flags = r.u32();
        let platform_flags = r.u32();
        let _reserved = r.take::<32>();
        let created = HlDate::decode(r.take());
        let modified = HlDate::decode(r.take());
        let _name_script = r.u16();
        let name_size = r.u16() as usize;
        r.finish();

        let name_end = name_size.saturating_add(Self::FIXED_LEN);
        let name = data
            .get(Self::FIXED_LEN..name_end.min(len))
            .unwrap_or_default();
        let comment: &[u8] = if name_end < len {
            let size = data
                .get(name_end..)
                .and_then(<[u8]>::first_chunk)
                .copied()
                .map_or(0, u16::from_be_bytes)
                .min(Self::MAX_COMMENT_LEN);
            let start = name_end.saturating_add(2);
            let end = start.saturating_add(usize::from(size)).min(len);
            data.get(start..end).unwrap_or_default()
        } else {
            &[]
        };
        Self {
            platform,
            file_type,
            creator,
            platform_flags,
            created,
            modified,
            name: Cow::Owned(encoding.decode(name)),
            comment: Cow::Owned(encoding.decode(comment)),
        }
    }
}

impl Encode for FlatFileInfo<'_> {
    /// Append as `INFO` fork data.
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) {
        out.reserve(
            self.name
                .len()
                .min(Self::MAX_NAME_LEN.into())
                .saturating_add(self.comment.len().min(Self::MAX_COMMENT_LEN.into()))
                .saturating_add(Self::FIXED_LEN + 2),
        );
        let flags = 0;
        let reserved = [0; 32];
        let name_script = 0;
        out.bytes(&self.platform)
            .bytes(&self.file_type)
            .bytes(&self.creator)
            .u32(flags)
            .u32(self.platform_flags)
            .bytes(&reserved)
            .bytes(&self.created.encode())
            .bytes(&self.modified.encode())
            .u16(name_script)
            .with_encoding(encoding)
            .wstring(&self.name, Self::MAX_NAME_LEN)
            .wstring(&self.comment, Self::MAX_COMMENT_LEN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::htxf::empty_info;
    use crate::text_encoding::DEFAULT;
    use crate::wire::VecWriter;

    fn sample() -> FlatFileInfo<'static> {
        FlatFileInfo {
            platform: *b"AMAC",
            file_type: *b"TEXT",
            creator: *b"ttxt",
            platform_flags: 0x0100,
            created: HlDate {
                year: 1998,
                milliseconds: 0,
                seconds: 42,
            },
            modified: HlDate {
                year: 1999,
                milliseconds: 5,
                seconds: 7,
            },
            name: "read me".into(),
            comment: "a note".into(),
        }
    }

    #[test]
    fn encode_and_decode_round_trip() {
        let info = sample();
        let encoded = info.encode(DEFAULT);
        assert_eq!(encoded.len(), FlatFileInfo::FIXED_LEN + 7 + 2 + 6);
        assert_eq!(FlatFileInfo::decode(&encoded, DEFAULT), info);
    }

    #[test]
    fn encode_of_the_default_is_the_empty_info() {
        assert_eq!(FlatFileInfo::default().encode(DEFAULT), empty_info());
    }

    #[test]
    fn encode_cuts_the_name_and_the_comment() {
        let info = FlatFileInfo {
            name: Cow::Owned("n".repeat(100)),
            comment: Cow::Owned("c".repeat(300)),
            ..FlatFileInfo::default()
        };
        let decoded = FlatFileInfo::decode(&info.encode(DEFAULT), DEFAULT);
        assert_eq!(decoded.name.len(), usize::from(FlatFileInfo::MAX_NAME_LEN));
        assert_eq!(
            decoded.comment.len(),
            usize::from(FlatFileInfo::MAX_COMMENT_LEN)
        );
    }

    #[test]
    fn decode_of_a_short_buffer_reads_zeros() {
        let decoded = FlatFileInfo::decode(b"AMACTEXT", DEFAULT);
        assert_eq!(&decoded.file_type, b"TEXT");
        assert_eq!(decoded.creator, [0; 4]);
        assert_eq!(decoded.comment, "");
    }

    #[test]
    fn decode_stops_the_comment_at_the_end_of_the_buffer() {
        let mut encoded = sample().encode(DEFAULT);
        encoded.truncate(encoded.len() - 2);
        assert_eq!(FlatFileInfo::decode(&encoded, DEFAULT).comment, "a no");
    }

    #[test]
    fn decode_needs_the_comment_size_before_the_end() {
        let mut encoded = sample().encode(DEFAULT);
        encoded.truncate(FlatFileInfo::FIXED_LEN + 7);
        assert_eq!(FlatFileInfo::decode(&encoded, DEFAULT).comment, "");
    }

    #[test]
    fn decode_reads_at_most_max_len_bytes() {
        let name_len = FlatFileInfo::MAX_LEN - FlatFileInfo::FIXED_LEN;
        let mut fixed = sample().encode(DEFAULT);
        fixed.truncate(FlatFileInfo::FIXED_LEN - 2);
        let buf = VecWriter::new()
            .bytes(&fixed)
            .u16(name_len as u16)
            .bytes(&b"n".repeat(name_len))
            .bytes(b"\0\x05hello")
            .finish();
        let decoded = FlatFileInfo::decode(&buf, DEFAULT);
        assert_eq!(decoded.name.len(), name_len);
        assert_eq!(decoded.comment, "");
    }
}
