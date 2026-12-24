//! [`ItemTimes`]: when a file or folder was made and changed.

use std::time::SystemTime;

use super::FinderInfo;

/// What a [`crate::FileProvider`] keeps beside the data of an item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemDetails {
    /// The Finder info, as from [`crate::FileProvider::finder_info`].
    pub finder_info: FinderInfo,
    /// When the item was made and last changed.
    pub times: ItemTimes,
    /// The comment.
    pub comment: Option<String>,
    /// The byte length of the resource fork.
    pub resource_fork_size: u64,
}

/// When a file or folder was made and last changed. `None` for a time
/// that a [`crate::FileProvider`] does not keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ItemTimes {
    /// When the item was made.
    pub created: Option<SystemTime>,
    /// When the item last changed.
    pub modified: Option<SystemTime>,
}
