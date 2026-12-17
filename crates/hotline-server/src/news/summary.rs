/// A category's listing fields: everything [`crate::news::NewsBundle::list_dir`] needs
/// besides the item's name.
#[derive(Debug, Clone)]
pub struct NewsCategorySummary {
    /// The number of articles.
    pub count: u16,
    /// The category's unique ID.
    pub guid: [u8; 16],
    /// The add serial number.
    pub add_sn: u32,
    /// The delete serial number.
    pub del_sn: u32,
}
