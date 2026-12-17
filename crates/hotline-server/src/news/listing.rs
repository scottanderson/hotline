use super::NewsCategorySummary;

/// What kind of item [`NewsBundle::list_dir`](super::NewsBundle::list_dir) found, plus the listing
/// fields that differ between the two.
#[derive(Debug, Clone)]
pub enum NewsListKind {
    /// A folder, and how many entries it holds.
    Bundle {
        /// The bundle's own entry count.
        count: u16,
    },
    /// An article thread.
    Category(NewsCategorySummary),
}
