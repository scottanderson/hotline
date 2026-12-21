//! [`NewsArticleListData`]: the whole `myField_NewsArtListData` (321) field.

use crate::TryEncode;
use crate::error::{ProtoError, Result};
use crate::text_encoding::Encoding;
use crate::types::NewsArticleSummary;
use crate::wire::{SliceReader, TextWriter, Writer};

/// The whole [`myField_NewsArtListData`] (321) field: one category's thread,
/// flattened into listing order.
///
/// [`myField_NewsArtListData`]: crate::FieldId::NewsArtListData
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewsArticleListData {
    /// Every article in the category, in listing order.
    pub articles: Vec<NewsArticleSummary>,
}

impl NewsArticleListData {
    /// Decode from a field's raw data.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let mut r = SliceReader::new(buf).with_encoding(encoding);
        let _category_id = r.u32()?;
        let count = r.u32()?;
        let _name = r.pstring()?;
        let _description = r.pstring()?;
        let articles = (0..count)
            .map(|_| r.get::<NewsArticleSummary>())
            .collect::<Result<_>>()?;
        Ok(Self { articles })
    }
}

impl TryEncode for NewsArticleListData {
    /// Append the packed wire representation.
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        let article_count = u32::try_from(self.articles.len())
            .map_err(|_| ProtoError::Malformed("too many articles".to_string()))?;
        // The client does not use the ID, name and description.
        let category_id = 0;
        let name = "";
        let description = "";
        w.u32(category_id)
            .u32(article_count)
            .pstring(name)
            .pstring(description)
            .try_put(&self.articles)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;
    use crate::types::{HlDate, NewsFlavor};

    #[test]
    fn a_listing_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let article = |id, parent_id| NewsArticleSummary {
            id,
            date: HlDate {
                year: 2024,
                milliseconds: 0,
                seconds: 60,
            },
            parent_id,
            flags: 0,
            title: format!("Article {id}").into(),
            poster: "alice".into(),
            flavors: vec![NewsFlavor {
                mime_type: "text/plain".into(),
                size: 4,
            }],
        };
        let listing = NewsArticleListData {
            articles: vec![article(1, 0), article(2, 1)],
        };
        let buf = listing.try_encode(encoding)?;
        assert_eq!(NewsArticleListData::decode(&buf, encoding)?, listing);
        Ok(())
    }

    #[test]
    fn a_count_past_the_data_is_an_error() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut buf = NewsArticleListData::default().try_encode(encoding)?;
        buf[7] = 1;
        assert!(NewsArticleListData::decode(&buf, encoding).is_err());
        Ok(())
    }
}
