use crate::news::NewsArticle;

/// One article's data plus its resolved sibling links, for a
/// [`myTran_GetNewsArtData`] (400) reply.
///
/// [`myTran_GetNewsArtData`]: hotline_proto::Opcode::GetNewsArtData
pub struct NewsArticleView<'a> {
    /// The article.
    pub article: &'a NewsArticle,
    /// The ID of the previous sibling, or `0` for none.
    pub prev_id: u32,
    /// The ID of the next sibling, or `0` for none.
    pub next_id: u32,
}
