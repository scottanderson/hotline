//! [`NewsArticleSummary`]: one entry inside a `myField_NewsArtListData` (321) field.

use crate::error::{ProtoError, Result};
use crate::types::HlDate;
use crate::wire::{SliceReader, TextWriter, WithEncoding, Writer};
use crate::{Decode, Encode, TryEncode};

/// One article summary inside a [`myField_NewsArtListData`] (321) field.
///
/// [`myField_NewsArtListData`]: crate::FieldId::NewsArtListData
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsArticleSummary {
    /// Article ID.
    pub id: u32,
    /// Post date.
    pub date: HlDate,
    /// Parent article ID in the thread, `0` for a top-level article.
    pub parent_id: u32,
    /// Article flags, as set on post.
    pub flags: u32,
    /// Article title.
    pub title: Box<str>,
    /// Article poster name.
    pub poster: Box<str>,
    /// Every stored flavor of the article.
    pub flavors: Vec<NewsFlavor>,
}

/// One stored flavor of an article in a [`NewsArticleSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsFlavor {
    /// The MIME type, such as `"text/plain"`.
    pub mime_type: Box<str>,
    /// The data size in bytes.
    pub size: u16,
}

impl TryEncode for NewsArticleSummary {
    /// Append the packed wire representation.
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        let flavor_count = u16::try_from(self.flavors.len())
            .map_err(|_| ProtoError::Malformed("too many flavors".to_string()))?;
        w.u32(self.id)
            .put(&self.date)
            .u32(self.parent_id)
            .u32(self.flags)
            .u16(flavor_count)
            .pstring(&self.title)
            .pstring(&self.poster)
            .try_put(&self.flavors)?;
        Ok(())
    }
}

impl Encode for NewsFlavor {
    /// Append the packed wire representation.
    fn encode_into(&self, w: &mut TextWriter<'_>) {
        w.pstring(&self.mime_type).u16(self.size);
    }
}

impl Decode<WithEncoding> for NewsArticleSummary {
    /// Read one summary from `r`.
    fn decode_from(r: &mut SliceReader<'_, WithEncoding>) -> Result<Self> {
        let id = r.u32()?;
        let date = r.get()?;
        let parent_id = r.u32()?;
        let flags = r.u32()?;
        let flavor_count = r.u16()?;
        let title = r.pstring()?.into_boxed_str();
        let poster = r.pstring()?.into_boxed_str();
        let flavors = (0..flavor_count).map(|_| r.get()).collect::<Result<_>>()?;
        Ok(Self {
            id,
            date,
            parent_id,
            flags,
            title,
            poster,
            flavors,
        })
    }
}

impl Decode<WithEncoding> for NewsFlavor {
    /// Read one flavor from `r`.
    fn decode_from(r: &mut SliceReader<'_, WithEncoding>) -> Result<Self> {
        Ok(Self {
            mime_type: r.pstring()?.into_boxed_str(),
            size: r.u16()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;

    #[test]
    fn write_puts_every_flavor() -> anyhow::Result<()> {
        let summary = NewsArticleSummary {
            id: 7,
            date: HlDate {
                year: 2024,
                milliseconds: 0,
                seconds: 0,
            },
            parent_id: 0,
            flags: 0,
            title: "Hi".into(),
            poster: "al".into(),
            flavors: vec![
                NewsFlavor {
                    mime_type: "text/plain".into(),
                    size: 5,
                },
                NewsFlavor {
                    mime_type: "image/gif".into(),
                    size: 300,
                },
            ],
        };
        let mut buf = Vec::new();
        let mut w = buf.with_encoding(text_encoding::DEFAULT);
        w.try_put(&summary)?;
        // id(4) | date(8) | parent(4) | flags(4) | flavor count(2)
        assert_eq!(&buf[20..22], &[0, 2]);
        let tail: &[u8] = b"\x02Hi\x02al\x0atext/plain\x00\x05\x09image/gif\x01\x2c";
        assert_eq!(&buf[22..], tail);

        let mut r = SliceReader::new(&buf).with_encoding(text_encoding::DEFAULT);
        assert_eq!(r.get::<NewsArticleSummary>()?, summary);
        Ok(())
    }
}
