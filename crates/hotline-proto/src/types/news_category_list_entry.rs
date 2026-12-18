use num_enum::{FromPrimitive, IntoPrimitive};

use crate::Encode;
use crate::error::{ProtoError, Result};
use crate::text_encoding::Encoding;
use crate::wire::{SliceReader, VecWriter, Writer};

/// The item type in a [`myField_NewsCatListData15`] (323) entry.
///
/// [`myField_NewsCatListData15`]: crate::FieldId::NewsCatListData15
#[derive(Clone, Copy, PartialEq, Eq, FromPrimitive, IntoPrimitive)]
#[repr(u16)]
enum NewsItemType {
    Bundle = 2,
    Category = 3,
    #[num_enum(catch_all)]
    Other(u16),
}

/// The item type in a [`myField_NewsCatListData`] (320) entry.
///
/// [`myField_NewsCatListData`]: crate::FieldId::NewsCatListData
#[derive(Clone, Copy, PartialEq, Eq, FromPrimitive, IntoPrimitive)]
#[repr(u8)]
enum OldNewsItemType {
    Bundle = 1,
    Category = 10,
    #[num_enum(catch_all)]
    Other(u8),
}

/// One entry of a [`myField_NewsCatListData15`] (323) news bundle/category
/// listing: a plain folder, or a leaf category holding a thread of
/// articles.
///
/// [`myField_NewsCatListData15`]: crate::FieldId::NewsCatListData15
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewsCategoryListEntry {
    /// A folder containing other bundles/categories.
    Bundle {
        /// Number of items directly inside this bundle.
        count: u16,
        /// Bundle name.
        name: Box<str>,
    },
    /// A leaf category holding a thread of articles.
    Category {
        /// Number of articles currently in this category's thread.
        count: u16,
        /// The category's persistent identifier.
        guid: [u8; 16],
        /// Incremented each time an article is added to this category.
        add_sn: u32,
        /// This category's deletion serial number.
        del_sn: u32,
        /// Category name.
        name: Box<str>,
    },
}

impl NewsCategoryListEntry {
    /// Encode as a [`myField_NewsCatListData`] (320) entry: a type byte,
    /// then the name, cut to 255 bytes.
    ///
    /// [`myField_NewsCatListData`]: crate::FieldId::NewsCatListData
    pub fn encode_old(&self, encoding: Encoding) -> Vec<u8> {
        let (kind, name) = match self {
            Self::Bundle { name, .. } => (OldNewsItemType::Bundle, name),
            Self::Category { name, .. } => (OldNewsItemType::Category, name),
        };
        let mut out = vec![u8::from(kind)];
        encoding.encode_truncated_into(name, 255, &mut out);
        out
    }

    /// Decode from a field's raw data.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let mut r = SliceReader::new(buf);
        let kind = r.u16()?;
        let count = r.u16()?;
        let kind = NewsItemType::from(kind);
        match kind {
            NewsItemType::Bundle => Ok(Self::Bundle {
                count,
                name: r.with_encoding(encoding).pstring()?.into_boxed_str(),
            }),
            NewsItemType::Category => {
                let guid = r.array()?;
                let add_sn = r.u32()?;
                let del_sn = r.u32()?;
                Ok(Self::Category {
                    count,
                    guid,
                    add_sn,
                    del_sn,
                    name: r.with_encoding(encoding).pstring()?.into_boxed_str(),
                })
            }
            NewsItemType::Other(kind) => Err(ProtoError::Malformed(format!(
                "unknown news item type: {kind}"
            ))),
        }
    }

    /// Decode a [`myField_NewsCatListData`] (320) entry: a type byte, then
    /// the name. Its counts are 0. `None` unless the type is a bundle (1)
    /// or a category (10).
    ///
    /// [`myField_NewsCatListData`]: crate::FieldId::NewsCatListData
    pub fn decode_old(buf: &[u8], encoding: Encoding) -> Result<Option<Self>> {
        let (&kind, name) = buf
            .split_first()
            .filter(|(_, name)| !name.is_empty())
            .ok_or(ProtoError::UnexpectedEof {
                needed: 2,
                available: buf.len(),
            })?;
        let name = encoding.decode(name.get(..255).unwrap_or(name)).into();
        Ok(match OldNewsItemType::from(kind) {
            OldNewsItemType::Bundle => Some(Self::Bundle { count: 0, name }),
            OldNewsItemType::Category => Some(Self::Category {
                count: 0,
                guid: [0; 16],
                add_sn: 0,
                del_sn: 0,
                name,
            }),
            OldNewsItemType::Other(_) => None,
        })
    }

    /// The bundle's or category's name.
    pub fn name(&self) -> &str {
        match self {
            Self::Bundle { name, .. } | Self::Category { name, .. } => name,
        }
    }
}

impl Encode for NewsCategoryListEntry {
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.encode(encoding));
    }

    /// Encode to the packed wire representation.
    fn encode(&self, encoding: Encoding) -> Vec<u8> {
        match self {
            Self::Bundle { count, name } => VecWriter::new()
                .u16(NewsItemType::Bundle.into())
                .u16(*count)
                .with_encoding(encoding)
                .pstring(name)
                .finish(),
            Self::Category {
                count,
                guid,
                add_sn,
                del_sn,
                name,
            } => VecWriter::new()
                .u16(NewsItemType::Category.into())
                .u16(*count)
                .bytes(guid)
                .u32(*add_sn)
                .u32(*del_sn)
                .with_encoding(encoding)
                .pstring(name)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;

    #[test]
    fn encode_old_round_trips_with_decode_old() {
        let encoding = text_encoding::DEFAULT;
        let bundle = NewsCategoryListEntry::Bundle {
            count: 3,
            name: "Caf\u{e9}".into(),
        };
        let bytes = bundle.encode_old(encoding);
        assert_eq!(bytes, b"\x01Caf\x8e");
        assert_eq!(
            NewsCategoryListEntry::decode_old(&bytes, encoding).unwrap(),
            Some(NewsCategoryListEntry::Bundle {
                count: 0,
                name: "Caf\u{e9}".into(),
            })
        );
    }

    #[test]
    fn a_bundle_and_a_category_round_trip() {
        let encoding = text_encoding::DEFAULT;
        let entries = [
            NewsCategoryListEntry::Bundle {
                count: 2,
                name: "Folder".into(),
            },
            NewsCategoryListEntry::Category {
                count: 5,
                guid: [7; 16],
                add_sn: 9,
                del_sn: 1,
                name: "General".into(),
            },
        ];
        for entry in entries {
            let buf = entry.encode(encoding);
            assert_eq!(
                NewsCategoryListEntry::decode(&buf, encoding).unwrap(),
                entry
            );
        }
    }

    #[test]
    fn decode_old_reads_a_bundle_and_a_category() {
        let encoding = text_encoding::DEFAULT;
        assert_eq!(
            NewsCategoryListEntry::decode_old(b"\x01Folder", encoding).unwrap(),
            Some(NewsCategoryListEntry::Bundle {
                count: 0,
                name: "Folder".into(),
            })
        );
        assert_eq!(
            NewsCategoryListEntry::decode_old(b"\x0aGeneral", encoding).unwrap(),
            Some(NewsCategoryListEntry::Category {
                count: 0,
                guid: [0; 16],
                add_sn: 0,
                del_sn: 0,
                name: "General".into(),
            })
        );
    }

    #[test]
    fn decode_old_skips_another_type() {
        let encoding = text_encoding::DEFAULT;
        assert_eq!(
            NewsCategoryListEntry::decode_old(b"\xffReadMe", encoding).unwrap(),
            None
        );
    }

    #[test]
    fn decode_old_rejects_an_entry_without_a_name() {
        let encoding = text_encoding::DEFAULT;
        assert!(NewsCategoryListEntry::decode_old(b"\x01", encoding).is_err());
        assert!(NewsCategoryListEntry::decode_old(b"", encoding).is_err());
    }

    #[test]
    fn decode_old_keeps_255_bytes_of_the_name() {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new().u8(1).bytes(&[b'a'; 300]).finish();
        let entry = NewsCategoryListEntry::decode_old(&buf, encoding)
            .unwrap()
            .unwrap();
        assert_eq!(entry.name().len(), 255);
    }
}
