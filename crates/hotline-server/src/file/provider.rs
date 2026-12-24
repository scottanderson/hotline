use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use async_trait::async_trait;
use hotline_proto::types::{FileNameWithInfo, HlPath};

use super::{
    BoxedReader, BoxedWriter, FileRequester, FinderInfo, FolderItem, ItemDetails, ItemTimes,
    partial_upload_name, validate_file_name,
};

/// Storage backing [`myTran_GetFileNameList`] (200),
/// [`myTran_DownloadFile`] (202), and [`myTran_UploadFile`] (203).
/// `hotline-server` doesn't own file storage any more than it owns account
/// storage (see [`crate::AccountProvider`]'s module docs); the embedding
/// application supplies the concrete backend to [`crate::Server::new`].
///
/// [`myTran_GetFileNameList`]: hotline_proto::Opcode::GetFileNameList
/// [`myTran_DownloadFile`]: hotline_proto::Opcode::DownloadFile
/// [`myTran_UploadFile`]: hotline_proto::Opcode::UploadFile
#[async_trait]
pub trait FileProvider: Send + Sync {
    /// `name` as a new file or folder stores it. `Err` for a name that
    /// cannot be stored.
    fn stored_name(&self, name: &str) -> Result<String, &'static str> {
        validate_file_name(name)
    }

    /// List a directory as seen by `requester`. `None` if it doesn't
    /// exist (or isn't visible to `requester`). A file's size is the
    /// length of its data fork plus its resource fork.
    async fn list(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
    ) -> Option<Vec<FileNameWithInfo>>;

    /// A file's size in bytes, or `None` if it doesn't exist, is a
    /// folder, or isn't visible to `requester`.
    async fn size(&self, requester: FileRequester<'_>, dir: &HlPath, name: &str) -> Option<u64>;

    /// Every file and folder under `dir`/`name`, in pre-order, each folder
    /// just before its contents. Each file's size comes from
    /// [`Self::size`], skipping any entry it rejects. An entry whose
    /// [`Self::resolved_path`] the walk already has, such as an alias of an
    /// ancestor, is skipped. Empty if `name` is a file; `None` if it doesn't
    /// exist.
    async fn walk(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<Vec<FolderItem>> {
        let info = self.info(requester, dir, name).await?;
        let mut items = Vec::new();
        if !info.is_folder() {
            return Some(items);
        }
        let mut seen = HashSet::new();
        seen.extend(self.resolved_path(requester, dir, name).await);
        let mut root = dir.components.clone();
        root.push(name.to_string());
        let mut stack: Vec<(Vec<String>, FileNameWithInfo)> = Vec::new();
        let mut next_dir = Some(Vec::new());
        loop {
            if let Some(parent) = next_dir.take() {
                let full = HlPath::new(root.iter().chain(&parent));
                let entries = self.list(requester, &full).await.unwrap_or_default();
                stack.extend(entries.into_iter().rev().map(|e| (parent.clone(), e)));
            }
            let Some((mut path, entry)) = stack.pop() else {
                break;
            };
            let dir = HlPath::new(root.iter().chain(&path));
            if let Some(resolved) = self.resolved_path(requester, &dir, &entry.name).await
                && !seen.insert(resolved)
            {
                continue;
            }
            let is_folder = entry.is_folder();
            let size = if is_folder {
                0
            } else {
                match self.size(requester, &dir, &entry.name).await {
                    Some(size) => size,
                    None => continue,
                }
            };
            path.push(entry.name.into());
            if is_folder {
                next_dir = Some(path.clone());
            }
            items.push(FolderItem {
                path: HlPath::new(path),
                is_folder,
                size,
            });
        }
        Some(items)
    }

    /// Whether a file or folder already exists at this path.
    async fn exists(&self, requester: FileRequester<'_>, dir: &HlPath, name: &str) -> bool;

    /// Where `dir`/`name` leads after its aliases resolve, the same for an
    /// alias and its target. `None` if the storage has no aliases.
    async fn resolved_path(
        &self,
        _requester: FileRequester<'_>,
        _dir: &HlPath,
        _name: &str,
    ) -> Option<PathBuf> {
        None
    }

    /// Open a file for reading from the byte offset `at`, for a
    /// [`myTran_DownloadFile`] (202) download. An offset past the end reads
    /// nothing.
    ///
    /// [`myTran_DownloadFile`]: hotline_proto::Opcode::DownloadFile
    async fn open_read(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        at: u64,
    ) -> io::Result<BoxedReader>;

    /// Create a file for writing, for a [`myTran_UploadFile`] (203) upload.
    /// Writes to [`partial_upload_name`] until [`Self::finish_upload`] renames
    /// it to `name`.
    ///
    /// [`myTran_UploadFile`]: hotline_proto::Opcode::UploadFile
    async fn create_write(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> io::Result<BoxedWriter>;

    /// Open an in-progress upload for writing from `at` onward, resuming an
    /// interrupted [`myTran_UploadFile`] (203). Seeks to `at`, truncating
    /// anything past it. `Err` if there isn't an in-progress upload to resume.
    ///
    /// [`myTran_UploadFile`]: hotline_proto::Opcode::UploadFile
    async fn open_write_resume(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        at: u64,
    ) -> io::Result<BoxedWriter>;

    /// Bytes already written to `name`'s in-progress upload, or `None` if
    /// there isn't one (nothing there, or a completed file).
    async fn partial_upload_size(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<u64> {
        self.size(requester, dir, &partial_upload_name(name)).await
    }

    /// Finish `name`'s upload, once every byte has arrived: rename it
    /// from [`partial_upload_name`] to its real name.
    async fn finish_upload(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> io::Result<()> {
        self.rename(requester, dir, &partial_upload_name(name), name)
            .await
    }

    /// One file or folder's listing metadata, or `None` if it doesn't
    /// exist (or isn't visible to `requester`). Whether it's a folder is
    /// `entry.is_folder()`, matching [`Self::list`]'s entries.
    async fn info(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<FileNameWithInfo>;

    /// The Finder info of `dir`/`name`, with the type and creator of
    /// [`Self::info`]. `None` if it doesn't exist.
    async fn finder_info(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<FinderInfo> {
        let info = self.info(requester, dir, name).await?;
        Some(FinderInfo {
            file_type: info.file_type,
            creator: info.creator,
            flags: 0,
        })
    }

    /// The details of `dir`/`name`, from the methods for each one by
    /// default.
    async fn details(&self, requester: FileRequester<'_>, dir: &HlPath, name: &str) -> ItemDetails {
        ItemDetails {
            finder_info: self
                .finder_info(requester, dir, name)
                .await
                .unwrap_or_default(),
            times: self.times(requester, dir, name).await,
            comment: self.comment(requester, dir, name).await,
            resource_fork_size: self.resource_fork_size(requester, dir, name).await,
        }
    }

    /// Store the Finder info of `dir`/`name`. A stored zero type reads back
    /// as the type and creator for the name. Does nothing by default.
    async fn set_finder_info(
        &self,
        _requester: FileRequester<'_>,
        _dir: &HlPath,
        _name: &str,
        _info: FinderInfo,
    ) -> io::Result<()> {
        Ok(())
    }

    /// The byte length of the resource fork of `dir`/`name`. Keeps no
    /// resource forks by default.
    async fn resource_fork_size(
        &self,
        _requester: FileRequester<'_>,
        _dir: &HlPath,
        _name: &str,
    ) -> u64 {
        0
    }

    /// Open the resource fork of `dir`/`name` for reading from `at` onward.
    async fn open_resource_read(
        &self,
        _requester: FileRequester<'_>,
        _dir: &HlPath,
        _name: &str,
        _at: u64,
    ) -> io::Result<BoxedReader> {
        Ok(Box::new(tokio::io::empty()))
    }

    /// Open the resource fork of `name`'s in-progress upload for writing
    /// from `at` onward. Truncates anything past `at`.
    async fn open_resource_write(
        &self,
        _requester: FileRequester<'_>,
        _dir: &HlPath,
        _name: &str,
        _at: u64,
    ) -> io::Result<BoxedWriter> {
        Ok(Box::new(tokio::io::sink()))
    }

    /// The bytes free on the disk that holds `dir`. `None` when unknown.
    async fn free_space(&self, _requester: FileRequester<'_>, _dir: &HlPath) -> Option<u64> {
        None
    }

    /// When `dir`/`name` was made and last changed.
    async fn times(&self, _requester: FileRequester<'_>, _dir: &HlPath, _name: &str) -> ItemTimes {
        ItemTimes::default()
    }

    /// Delete a file, or a folder and everything under it, as `is_dir`
    /// says.
    async fn delete(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        is_dir: bool,
    ) -> io::Result<()>;

    /// Create a folder.
    async fn mkdir(&self, requester: FileRequester<'_>, dir: &HlPath, name: &str)
    -> io::Result<()>;

    /// Rename a file or folder in place.
    async fn rename(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        old_name: &str,
        new_name: &str,
    ) -> io::Result<()>;

    /// Move a file or folder into another directory, keeping its name.
    async fn r#move(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        to_dir: &HlPath,
    ) -> io::Result<()>;

    /// Create an alias at `link_dir`/`link_name` pointing at
    /// `target_dir`/`target_name`.
    async fn symlink(
        &self,
        requester: FileRequester<'_>,
        target_dir: &HlPath,
        target_name: &str,
        link_dir: &HlPath,
        link_name: &str,
    ) -> io::Result<()>;

    /// A file or folder's stored comment, or `None` if it's never had
    /// one set.
    async fn comment(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<String>;

    /// Set a file or folder's comment, replacing any prior one. An
    /// empty string clears it.
    async fn set_comment(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        comment: &str,
    ) -> io::Result<()>;
}
