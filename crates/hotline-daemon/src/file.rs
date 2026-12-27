//! A directory-backed [`FileProvider`], the same directory tree for
//! every login.
//!
//! A [`ForkStore`] keeps each item's Finder info, comment, and resource
//! fork. Listings hide the names that it keeps for itself.

use std::collections::HashSet;
use std::fs::{DirEntry, File, Metadata, TryLockError};
use std::io::{self, Seek};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use hotline_proto::types::{FileNameWithInfo, HlPath};
use hotline_server::{
    BoxedReader, BoxedWriter, FileProvider, FileRequester, FinderInfo, FolderItem, ItemDetails,
    ItemTimes, partial_upload_name, type_and_creator_for_name, validate_file_name,
};

use crate::fork_store::{ForkStore, ForkStoreKind};

/// Serves one directory on disk, the same for every login.
#[derive(Clone)]
pub struct DiskFileProvider {
    root: Arc<RwLock<PathBuf>>,
    fork_store: Arc<dyn ForkStore>,
}

impl DiskFileProvider {
    /// Open (creating if missing) `root` to serve.
    pub async fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await?;
        Ok(Self::new(root))
    }

    /// Serve `root`, a folder that exists.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Arc::new(RwLock::new(root.into())),
            fork_store: ForkStoreKind::AppleDouble.store().into(),
        }
    }

    /// Serve `root` from now on, after the folder moved there.
    pub fn move_root(&self, root: PathBuf) {
        *self.root.write().unwrap_or_else(PoisonError::into_inner) = root;
    }

    /// Keep each item's Mac metadata in `fork_store`.
    pub fn with_fork_store(mut self, fork_store: Box<dyn ForkStore>) -> Self {
        self.fork_store = fork_store.into();
        self
    }

    /// Resolve a directory path under `root`. `None` when a component is
    /// not a plain name.
    fn resolve_dir(&self, dir: &HlPath) -> Option<PathBuf> {
        let mut path = self
            .root
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for component in &dir.components {
            if !self.is_plain_name(component) {
                return None;
            }
            path.push(component);
        }
        Some(path)
    }

    /// Resolve the entry `name` in `dir` under `root`, with the checks of
    /// [`Self::resolve_dir`].
    fn resolve_file(&self, dir: &HlPath, name: &str) -> Option<PathBuf> {
        if !self.is_plain_name(name) {
            return None;
        }
        let mut path = self.resolve_dir(dir)?;
        path.push(name);
        Some(path)
    }
    /// Whether `name` is one normal path component that the fork store
    /// does not keep, with no `:` on Windows.
    fn is_plain_name(&self, name: &str) -> bool {
        let mut components = Path::new(name).components();
        !name.contains(['/', '\\'])
            && !self.fork_store.is_reserved(name)
            && !(cfg!(windows) && name.contains(':'))
            && matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none()
    }

    /// The name of `entry` if a listing shows it: UTF-8 and not kept by the
    /// fork store.
    fn listed_name(&self, entry: &DirEntry) -> Option<String> {
        let name = entry.file_name().into_string().ok()?;
        (!self.fork_store.is_reserved(&name)).then_some(name)
    }

    /// How many entries a listing of the folder at `path` shows. 0 when it
    /// cannot be read.
    fn count_entries(&self, path: &Path) -> u32 {
        let Ok(mut read_dir) = std::fs::read_dir(path) else {
            return 0;
        };
        let mut count = 0_u32;
        while let Some(Ok(entry)) = read_dir.next() {
            if self.listed_name(&entry).is_some() {
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// The entries of the folder at `path` that a listing shows, by name.
    fn read_folder(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let mut entries: Vec<_> = std::fs::read_dir(path)?
            .map_while(Result::ok)
            .filter_map(|entry| {
                let name = self.listed_name(&entry)?;
                let path = entry.path();
                let metadata = std::fs::metadata(&path).or_else(|_| entry.metadata());
                Some(Entry {
                    name,
                    path,
                    is_symlink: entry.file_type().is_ok_and(|kind| kind.is_symlink()),
                    metadata: metadata.ok()?,
                })
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// The items of [`FileProvider::walk`] for the folder at `root`.
    fn walk_folder(&self, root: &Path) -> io::Result<Vec<FolderItem>> {
        let root = std::fs::canonicalize(root)?;
        let entries_of = |folder: &Path, parents: &[String]| {
            let entries = self.read_folder(folder).unwrap_or_default();
            let parents = parents.to_vec();
            entries.into_iter().rev().map(move |e| (parents.clone(), e))
        };
        let mut items = Vec::new();
        let mut stack: Vec<_> = entries_of(&root, &[]).collect();
        let mut seen = HashSet::from([root]);
        while let Some((mut names, entry)) = stack.pop() {
            let path = if entry.is_symlink {
                std::fs::canonicalize(&entry.path).unwrap_or(entry.path)
            } else {
                entry.path
            };
            let is_folder = entry.metadata.is_dir();
            let can_open = self.is_plain_name(&entry.name);
            let listed = is_folder || (entry.metadata.is_file() && can_open);
            if !listed || (can_open && !seen.insert(path.clone())) {
                continue;
            }
            names.push(entry.name);
            if is_folder && can_open {
                stack.extend(entries_of(&path, &names));
            }
            items.push(FolderItem {
                path: HlPath::new(names),
                is_folder,
                size: if is_folder { 0 } else { entry.metadata.len() },
            });
        }
        Ok(items)
    }

    /// Run `work` on a thread that can block on the disk.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let provider = self.clone();
        tokio::task::spawn_blocking(move || work(&provider)).await?
    }
}

/// An entry that a listing shows.
struct Entry {
    name: String,
    path: PathBuf,
    is_symlink: bool,
    /// The metadata of the target, or of the link if it has no target.
    metadata: Metadata,
}

/// The type and creator of the file `name`: the stored ones, or those for
/// `name` when the stored type is zero.
fn file_type_and_creator(stored: FinderInfo, name: &str) -> ([u8; 4], [u8; 4]) {
    if stored.file_type == [0; 4] {
        type_and_creator_for_name(name)
    } else {
        (stored.file_type, stored.creator)
    }
}

/// Lock the unfinished upload `file` until it closes. `ResourceBusy` if
/// another upload has it open.
fn lock_upload(file: &File) -> io::Result<()> {
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Err(io::ErrorKind::ResourceBusy)?,
        // A file system can have no locks.
        _ => Ok(()),
    }
}

#[async_trait]
impl FileProvider for DiskFileProvider {
    fn stored_name(&self, name: &str) -> Result<String, &'static str> {
        validate_file_name(name).map(|name| self.fork_store.unreserved_name(name))
    }

    async fn list(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
    ) -> Option<Vec<FileNameWithInfo>> {
        let path = self.resolve_dir(dir)?;
        let listed = self.blocking(move |this| {
            let mut entries = Vec::new();
            for entry in this.read_folder(&path)? {
                let Entry {
                    name,
                    path,
                    metadata,
                    ..
                } = entry;
                entries.push(if metadata.is_dir() {
                    FileNameWithInfo {
                        file_type: *b"fldr",
                        creator: *b"\0\0\0\0",
                        size: this.count_entries(&path),
                        name: name.into(),
                    }
                } else {
                    let sidecar = this.fork_store.read(&path);
                    let stored = sidecar.finder_info();
                    let (file_type, creator) = file_type_and_creator(stored, &name);
                    let resource_size = sidecar.resource_fork_len();
                    FileNameWithInfo {
                        file_type,
                        creator,
                        size: metadata.len().wrapping_add(resource_size) as u32,
                        name: name.into(),
                    }
                });
            }
            Ok(entries)
        });
        listed.await.ok()
    }

    async fn walk(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<Vec<FolderItem>> {
        let path = self.resolve_file(dir, name)?;
        let walked = self.blocking(move |this| {
            if std::fs::metadata(&path)?.is_dir() {
                this.walk_folder(&path)
            } else {
                Ok(Vec::new())
            }
        });
        walked.await.ok()
    }

    async fn size(&self, _requester: FileRequester<'_>, dir: &HlPath, name: &str) -> Option<u64> {
        let path = self.resolve_file(dir, name)?;
        let metadata = tokio::fs::metadata(&path).await.ok()?;
        metadata.is_file().then_some(metadata.len())
    }

    async fn exists(&self, _requester: FileRequester<'_>, dir: &HlPath, name: &str) -> bool {
        let Some(path) = self.resolve_file(dir, name) else {
            return false;
        };
        tokio::fs::symlink_metadata(&path).await.is_ok()
    }

    async fn resolved_path(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<PathBuf> {
        let path = self.resolve_file(dir, name)?;
        tokio::fs::canonicalize(path).await.ok()
    }

    async fn open_read(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        at: u64,
    ) -> io::Result<BoxedReader> {
        let path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let opened = self.blocking(move |_| {
            let mut file = File::open(path)?;
            if at > 0 {
                file.seek(io::SeekFrom::Start(at))?;
            }
            Ok(tokio::fs::File::from_std(file))
        });
        let file = opened.await?;
        Ok(Box::new(file))
    }

    async fn create_write(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> io::Result<BoxedWriter> {
        let path = self
            .resolve_file(dir, &partial_upload_name(name))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let created = self.blocking(move |this| {
            let file = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            lock_upload(&file)?;
            file.set_len(0)?;
            this.fork_store.clear(&path)?;
            Ok(tokio::fs::File::from_std(file))
        });
        let file = created.await?;
        Ok(Box::new(file))
    }

    async fn open_write_resume(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        at: u64,
    ) -> io::Result<BoxedWriter> {
        let path = self
            .resolve_file(dir, &partial_upload_name(name))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let opened = self.blocking(move |_| {
            let mut file = File::options().write(true).open(path)?;
            lock_upload(&file)?;
            let current_len = file.metadata()?.len();
            file.set_len(at)?;
            file.seek(io::SeekFrom::Start(at))?;
            Ok((tokio::fs::File::from_std(file), current_len))
        });
        let (file, current_len) = opened.await?;
        if current_len != at {
            tracing::debug!(
                name,
                current_len,
                at,
                "resuming upload: on-disk length didn't match the negotiated offset"
            );
        }
        Ok(Box::new(file))
    }

    async fn finish_upload(
        &self,
        requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> io::Result<()> {
        self.rename(requester, dir, &partial_upload_name(name), name)
            .await
    }

    async fn resource_fork_size(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> u64 {
        let Some(path) = self.resolve_file(dir, name) else {
            return 0;
        };
        self.blocking(move |this| Ok(this.fork_store.read(&path).resource_fork_len()))
            .await
            .unwrap_or_default()
    }

    async fn open_resource_read(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        at: u64,
    ) -> io::Result<BoxedReader> {
        let path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        self.blocking(move |this| this.fork_store.open_resource_read(&path, at))
            .await
    }

    async fn open_resource_write(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        at: u64,
    ) -> io::Result<BoxedWriter> {
        let path = self
            .resolve_file(dir, &partial_upload_name(name))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        self.blocking(move |this| this.fork_store.open_resource_write(&path, at))
            .await
    }

    async fn info(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<FileNameWithInfo> {
        let path = self.resolve_file(dir, name)?;
        let read = self.blocking(move |this| {
            let metadata =
                std::fs::metadata(&path).or_else(|_| std::fs::symlink_metadata(&path))?;
            let sidecar = (!metadata.is_dir()).then(|| this.fork_store.read(&path));
            Ok((metadata, sidecar.unwrap_or_default()))
        });
        let (metadata, sidecar) = read.await.ok()?;
        if metadata.is_dir() {
            return Some(FileNameWithInfo {
                file_type: *b"fldr",
                creator: *b"\0\0\0\0",
                size: 0,
                name: name.into(),
            });
        }
        let stored = sidecar.finder_info();
        let (file_type, creator) = file_type_and_creator(stored, name);
        let resource_size = sidecar.resource_fork_len();
        Some(FileNameWithInfo {
            file_type,
            creator,
            size: metadata.len().wrapping_add(resource_size) as u32,
            name: name.into(),
        })
    }

    async fn finder_info(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<FinderInfo> {
        let path = self.resolve_file(dir, name)?;
        let read = self.blocking(move |this| {
            let metadata = std::fs::metadata(&path)?;
            Ok((metadata, this.fork_store.read(&path).finder_info()))
        });
        let (metadata, stored) = read.await.ok()?;
        let (file_type, creator) = if metadata.is_dir() {
            (*b"fldr", *b"\0\0\0\0")
        } else {
            file_type_and_creator(stored, name)
        };
        Some(FinderInfo {
            file_type,
            creator,
            flags: stored.flags,
        })
    }

    async fn details(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> ItemDetails {
        let Some(path) = self.resolve_file(dir, name) else {
            return ItemDetails::default();
        };
        let name = name.to_string();
        let read = self.blocking(move |this| {
            let metadata = std::fs::metadata(&path)?;
            let sidecar = this.fork_store.read(&path);
            let stored = sidecar.finder_info();
            let (file_type, creator) = if metadata.is_dir() {
                (*b"fldr", *b"\0\0\0\0")
            } else {
                file_type_and_creator(stored, &name)
            };
            Ok(ItemDetails {
                finder_info: FinderInfo {
                    file_type,
                    creator,
                    flags: stored.flags,
                },
                times: ItemTimes {
                    created: metadata.created().ok(),
                    modified: metadata.modified().ok(),
                },
                resource_fork_size: sidecar.resource_fork_len(),
                comment: sidecar.comment,
            })
        });
        read.await.unwrap_or_default()
    }

    async fn set_finder_info(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        info: FinderInfo,
    ) -> io::Result<()> {
        let path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.blocking(move |this| this.fork_store.set_finder_info(&path, info))
            .await
    }

    #[cfg(unix)]
    async fn free_space(&self, _requester: FileRequester<'_>, dir: &HlPath) -> Option<u64> {
        let path = self.resolve_dir(dir)?;
        let stat = tokio::task::spawn_blocking(move || rustix::fs::statvfs(&path))
            .await
            .ok()?
            .ok()?;
        Some(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    async fn times(&self, _requester: FileRequester<'_>, dir: &HlPath, name: &str) -> ItemTimes {
        let Some(path) = self.resolve_file(dir, name) else {
            return ItemTimes::default();
        };
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => ItemTimes {
                created: metadata.created().ok(),
                modified: metadata.modified().ok(),
            },
            Err(_) => ItemTimes::default(),
        }
    }

    async fn delete(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        is_dir: bool,
    ) -> io::Result<()> {
        let path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.blocking(move |this| this.fork_store.remove(&path, is_dir))
            .await
    }

    async fn mkdir(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> io::Result<()> {
        let path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        tokio::fs::create_dir(&path).await
    }

    async fn rename(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        old_name: &str,
        new_name: &str,
    ) -> io::Result<()> {
        let old_path = self
            .resolve_file(dir, old_name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let new_path = self
            .resolve_file(dir, new_name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.blocking(move |this| {
            if std::fs::symlink_metadata(&new_path).is_ok() {
                Err(io::ErrorKind::AlreadyExists)?;
            }
            this.fork_store.rename(&old_path, &new_path)
        })
        .await
    }

    async fn r#move(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        to_dir: &HlPath,
    ) -> io::Result<()> {
        let old_path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let new_path = self
            .resolve_file(to_dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.blocking(move |this| {
            if std::fs::symlink_metadata(&new_path).is_ok() {
                Err(io::ErrorKind::AlreadyExists)?;
            }
            this.fork_store.rename(&old_path, &new_path)
        })
        .await
    }

    async fn symlink(
        &self,
        _requester: FileRequester<'_>,
        target_dir: &HlPath,
        target_name: &str,
        link_dir: &HlPath,
        link_name: &str,
    ) -> io::Result<()> {
        let target_path = self
            .resolve_file(target_dir, target_name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let link_path = self
            .resolve_file(link_dir, link_name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        #[cfg(unix)]
        {
            let target_path = std::path::absolute(target_path)?;
            tokio::fs::symlink(target_path, link_path).await
        }
        #[cfg(not(unix))]
        {
            let _ = (target_path, link_path);
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    async fn comment(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
    ) -> Option<String> {
        let path = self.resolve_file(dir, name)?;
        self.blocking(move |this| Ok(this.fork_store.read(&path).comment))
            .await
            .ok()?
    }

    async fn set_comment(
        &self,
        _requester: FileRequester<'_>,
        dir: &HlPath,
        name: &str,
        comment: &str,
    ) -> io::Result<()> {
        let path = self
            .resolve_file(dir, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let comment = comment.to_string();
        self.blocking(move |this| this.fork_store.set_comment(&path, &comment))
            .await
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    fn requester() -> FileRequester<'static> {
        FileRequester { login: "alice" }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn free_space_reads_the_disk_and_is_none_for_a_bad_path() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        assert!(
            provider
                .free_space(requester(), &HlPath::default())
                .await
                .is_some()
        );
        assert_eq!(
            provider
                .free_space(requester(), &HlPath::new(["missing"]))
                .await,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn times_reads_the_modify_time() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        let times = provider
            .times(requester(), &HlPath::default(), "a.txt")
            .await;

        let modified = std::fs::metadata(dir.path().join("a.txt"))?.modified()?;
        assert_eq!(times.modified, Some(modified));
        assert_eq!(
            provider
                .times(requester(), &HlPath::default(), "missing")
                .await,
            ItemTimes::default()
        );
        Ok(())
    }

    #[tokio::test]
    async fn lists_files_and_folders_in_the_root() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        tokio::fs::create_dir(dir.path().join("sub")).await?;
        tokio::fs::create_dir(dir.path().join("sub").join("inner")).await?;
        tokio::fs::write(dir.path().join("sub").join("b.txt"), b"").await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let mut entries = provider
            .list(requester(), &HlPath::default())
            .await
            .context("the folder does not exist")?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(entries.len(), 2);
        assert_eq!(&*entries[0].name, "a.txt");
        assert_eq!(entries[0].size, 2);
        assert_eq!(&*entries[1].name, "sub");
        assert_eq!(&entries[1].file_type, b"fldr");
        assert_eq!(entries[1].size, 2);
        Ok(())
    }

    #[tokio::test]
    async fn sidecars_are_hidden_and_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        tokio::fs::write(dir.path().join("._a.txt"), b"sidecar").await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        let entries = provider
            .list(requester(), &root)
            .await
            .context("the folder does not exist")?;
        let names: Vec<_> = entries.iter().map(|e| &*e.name).collect();
        assert_eq!(names, ["a.txt"]);
        assert!(!provider.exists(requester(), &root, "._a.txt").await);
        assert!(
            provider
                .open_read(requester(), &root, "._a.txt", 0)
                .await
                .is_err()
        );
        assert!(
            provider
                .delete(requester(), &root, "._a.txt", false)
                .await
                .is_err()
        );
        assert!(
            provider
                .list(requester(), &HlPath::new(["._a.txt"]))
                .await
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn stored_name_maps_a_sidecar_name() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        assert_eq!(
            provider
                .stored_name("._a.txt")
                .map_err(anyhow::Error::msg)?,
            "-_a.txt"
        );
        assert_eq!(
            provider.stored_name("._").map_err(anyhow::Error::msg)?,
            "-_"
        );
        assert_eq!(
            provider.stored_name("a._b").map_err(anyhow::Error::msg)?,
            "a._b"
        );
        let provider = provider.with_fork_store(ForkStoreKind::NoStore.store());
        let validated = validate_file_name("._a.txt").map_err(anyhow::Error::msg)?;
        assert_eq!(
            provider
                .stored_name("._a.txt")
                .map_err(anyhow::Error::msg)?,
            validated
        );
        Ok(())
    }

    #[tokio::test]
    async fn without_a_fork_store_a_sidecar_name_is_a_file() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("._a.txt"), b"x").await?;
        let provider = DiskFileProvider::open(dir.path())
            .await?
            .with_fork_store(ForkStoreKind::NoStore.store());
        let root = HlPath::default();
        let entries = provider
            .list(requester(), &root)
            .await
            .context("the folder does not exist")?;
        let names: Vec<_> = entries.iter().map(|e| &*e.name).collect();
        assert_eq!(names, ["._a.txt"]);
        assert!(
            provider
                .set_comment(requester(), &root, "._a.txt", "a note")
                .await
                .is_err()
        );

        provider.create_write(requester(), &root, "b.txt").await?;
        let mut writer = provider
            .open_resource_write(requester(), &root, "b.txt", 0)
            .await?;
        writer.write_all(b"rsrc").await?;
        writer.shutdown().await?;
        let partial = partial_upload_name("b.txt");
        let size = provider
            .resource_fork_size(requester(), &root, &partial)
            .await;
        assert_eq!(size, 0);
        Ok(())
    }

    #[tokio::test]
    async fn walk_lists_a_nested_folder_before_its_contents() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path().join("Top");
        tokio::fs::create_dir_all(top.join("A")).await?;
        tokio::fs::write(top.join("A").join("inner.txt"), b"x").await?;
        tokio::fs::write(top.join("b.txt"), b"bb").await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let items = provider
            .walk(requester(), &HlPath::default(), "Top")
            .await
            .context("the folder does not exist")?;
        let summary: Vec<_> = items
            .iter()
            .map(|i| (i.path.components.join("/"), i.is_folder, i.size))
            .collect();
        assert_eq!(
            summary,
            [
                ("A".to_string(), true, 0),
                ("A/inner.txt".to_string(), false, 1),
                ("b.txt".to_string(), false, 2),
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_skips_an_alias_of_an_ancestor() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path().join("Top");
        tokio::fs::create_dir(&top).await?;
        tokio::fs::symlink(&top, top.join("loop")).await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let items = provider
            .walk(requester(), &HlPath::default(), "Top")
            .await
            .context("the folder does not exist")?;
        assert!(items.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_enters_a_symlinked_folder_outside_the_walk() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path().join("Top");
        let other = dir.path().join("Other");
        tokio::fs::create_dir(&top).await?;
        tokio::fs::create_dir(&other).await?;
        tokio::fs::write(other.join("inner.txt"), b"x").await?;
        tokio::fs::symlink(&other, top.join("alias")).await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let items = provider
            .walk(requester(), &HlPath::default(), "Top")
            .await
            .context("the folder does not exist")?;
        let summary: Vec<_> = items
            .iter()
            .map(|i| (i.path.components.join("/"), i.is_folder))
            .collect();
        assert_eq!(
            summary,
            [
                ("alias".to_string(), true),
                ("alias/inner.txt".to_string(), false),
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_skips_an_alias_of_a_file_it_already_has() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path().join("Top");
        tokio::fs::create_dir(&top).await?;
        tokio::fs::write(top.join("a.txt"), b"x").await?;
        tokio::fs::symlink(top.join("a.txt"), top.join("b.txt")).await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let items = provider
            .walk(requester(), &HlPath::default(), "Top")
            .await
            .context("the folder does not exist")?;
        let names: Vec<_> = items.iter().map(|i| i.path.components.join("/")).collect();
        assert_eq!(names, ["a.txt"]);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_counts_only_the_entries_it_would_show_in_a_folder() -> anyhow::Result<()> {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("Top");
        tokio::fs::create_dir(&folder).await?;
        tokio::fs::write(folder.join("a.txt"), b"x").await?;
        let raw = std::ffi::OsStr::from_bytes(b"\xff.txt");
        tokio::fs::write(folder.join(raw), b"x").await?;
        tokio::fs::write(folder.join("._a.txt"), b"x").await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let entries = provider
            .list(requester(), &HlPath::default())
            .await
            .context("the folder does not exist")?;
        let top = entries
            .iter()
            .find(|e| &*e.name == "Top")
            .context("no Top entry")?;
        assert_eq!(top.size, 1);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_shows_a_symlinked_folder_as_a_folder() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::create_dir(dir.path().join("real")).await?;
        tokio::fs::symlink(dir.path().join("real"), dir.path().join("alias")).await?;
        tokio::fs::symlink(dir.path().join("gone"), dir.path().join("broken")).await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let entries = provider
            .list(requester(), &HlPath::default())
            .await
            .context("the folder does not exist")?;
        let kinds: Vec<_> = entries.iter().map(|e| (&*e.name, e.is_folder())).collect();
        assert_eq!(kinds, [("alias", true), ("broken", false), ("real", true)]);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_of_a_symlinked_folder_keeps_its_target() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::create_dir(dir.path().join("real")).await?;
        tokio::fs::write(dir.path().join("real").join("keep.txt"), b"x").await?;
        tokio::fs::symlink(dir.path().join("real"), dir.path().join("alias")).await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        provider
            .delete(requester(), &HlPath::default(), "alias", true)
            .await?;
        assert!(!dir.path().join("alias").exists());
        assert!(dir.path().join("real").join("keep.txt").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn info_finds_an_alias_with_no_target() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::os::unix::fs::symlink("missing", dir.path().join("Alias"))?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        let info = provider.info(requester(), &root, "Alias").await;
        assert!(info.is_some_and(|info| !info.is_folder()));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rename_and_move_keep_an_alias_with_no_target() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let link = dir.path().join("Alias");
        std::os::unix::fs::symlink("missing", &link)?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        tokio::fs::create_dir(dir.path().join("Sub")).await?;
        tokio::fs::write(dir.path().join("Sub/Alias"), b"hi").await?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        let sub = HlPath::new(["Sub"]);
        assert!(provider.exists(requester(), &root, "Alias").await);
        let renamed = provider.rename(requester(), &root, "a.txt", "Alias").await;
        assert!(renamed.is_err());
        let moved = provider.r#move(requester(), &sub, "Alias", &root).await;
        assert!(moved.is_err());
        assert!(link.is_symlink());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_skips_a_file_that_a_path_cannot_name() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path().join("Top");
        std::fs::create_dir_all(top.join(r"b\c"))?;
        std::fs::write(top.join(r"b\c").join("d.txt"), b"")?;
        std::fs::write(top.join(r"a\b.txt"), b"")?;
        let provider = DiskFileProvider::new(dir.path());
        let items = provider
            .walk(requester(), &HlPath::default(), "Top")
            .await
            .context("no items")?;
        let paths: Vec<_> = items.iter().map(|item| &item.path).collect();
        assert_eq!(paths, [&HlPath::new([r"b\c"])]);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_in_a_relative_root_finds_its_target() -> anyhow::Result<()> {
        let dir = tempfile::tempdir_in(".")?;
        let root = dir.path().strip_prefix(std::env::current_dir()?)?;
        tokio::fs::write(root.join("a.txt"), b"hi").await?;
        tokio::fs::create_dir(root.join("sub")).await?;
        let provider = DiskFileProvider::open(root).await?;

        let sub = HlPath::new(["sub"]);
        provider
            .symlink(requester(), &HlPath::default(), "a.txt", &sub, "alias")
            .await?;

        assert_eq!(tokio::fs::read(root.join("sub/alias")).await?, b"hi");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walk_reports_a_symlinked_files_target_size() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path().join("Top");
        tokio::fs::create_dir(&top).await?;
        let target = dir.path().join("a-file-with-a-long-name.txt");
        tokio::fs::write(&target, b"hi").await?;
        tokio::fs::symlink(&target, top.join("link")).await?;

        let provider = DiskFileProvider::open(dir.path()).await?;
        let items = provider
            .walk(requester(), &HlPath::default(), "Top")
            .await
            .context("the folder does not exist")?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].size, 2);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_traversal_out_of_the_root() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        assert!(provider.resolve_file(&HlPath::new([".."]), "etc").is_none());
        assert!(provider.resolve_file(&HlPath::default(), "..").is_none());
        assert!(provider.resolve_file(&HlPath::default(), "a/b").is_none());
        assert!(
            provider
                .resolve_file(&HlPath::default(), "ok.txt")
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn download_and_upload_round_trip() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        let mut writer = provider
            .create_write(requester(), &HlPath::default(), "a.txt")
            .await?;
        writer.write_all(b"hello").await?;
        writer.shutdown().await?;
        provider
            .finish_upload(requester(), &HlPath::default(), "a.txt")
            .await?;

        assert!(
            provider
                .exists(requester(), &HlPath::default(), "a.txt")
                .await
        );
        assert_eq!(
            provider
                .size(requester(), &HlPath::default(), "a.txt")
                .await,
            Some(5)
        );

        let mut reader = provider
            .open_read(requester(), &HlPath::default(), "a.txt", 0)
            .await?;
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await?;
        assert_eq!(buf, b"hello");
        Ok(())
    }

    #[tokio::test]
    async fn an_uploaded_resource_fork_follows_the_file() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        let mut writer = provider.create_write(requester(), &root, "a.txt").await?;
        writer.write_all(b"hello").await?;
        writer.shutdown().await?;
        let mut writer = provider
            .open_resource_write(requester(), &root, "a.txt", 0)
            .await?;
        writer.write_all(b"rsrc").await?;
        writer.shutdown().await?;
        let partial = partial_upload_name("a.txt");
        assert_eq!(
            provider
                .resource_fork_size(requester(), &root, &partial)
                .await,
            4
        );
        provider.finish_upload(requester(), &root, "a.txt").await?;

        assert_eq!(
            provider
                .resource_fork_size(requester(), &root, "a.txt")
                .await,
            4
        );
        let mut reader = provider
            .open_resource_read(requester(), &root, "a.txt", 0)
            .await?;
        let mut fork = Vec::new();
        reader.read_to_end(&mut fork).await?;
        assert_eq!(fork, b"rsrc");
        Ok(())
    }

    #[tokio::test]
    async fn list_and_info_count_the_resource_fork_in_the_size() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("a.txt"), b"hello").await?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        let mut writer = provider
            .fork_store
            .open_resource_write(&dir.path().join("a.txt"), 0)?;
        writer.write_all(b"rsrc").await?;
        writer.shutdown().await?;

        let entries = provider
            .list(requester(), &root)
            .await
            .context("the folder does not exist")?;
        assert_eq!(entries[0].size, 9);
        let info = provider
            .info(requester(), &root, "a.txt")
            .await
            .context("the file does not exist")?;
        assert_eq!(info.size, 9);
        Ok(())
    }

    #[tokio::test]
    async fn a_sidecar_change_waits_for_the_resource_fork_writer() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        provider.create_write(requester(), &root, "a.txt").await?;
        let partial = partial_upload_name("a.txt");
        let mut writer = provider
            .open_resource_write(requester(), &root, "a.txt", 0)
            .await?;
        writer.write_all(b"rsrc").await?;

        let busy = provider
            .set_comment(requester(), &root, &partial, "a note")
            .await
            .err()
            .context("the call succeeded")?;
        assert_eq!(busy.kind(), io::ErrorKind::ResourceBusy);
        let second = provider
            .open_resource_write(requester(), &root, "a.txt", 0)
            .await;
        assert_eq!(
            second.err().context("the call succeeded")?.kind(),
            io::ErrorKind::ResourceBusy
        );

        writer.shutdown().await?;
        drop(writer);
        provider
            .set_comment(requester(), &root, &partial, "a note")
            .await?;
        assert_eq!(
            provider
                .resource_fork_size(requester(), &root, &partial)
                .await,
            4
        );
        Ok(())
    }

    #[tokio::test]
    async fn create_write_drops_a_stale_resource_fork() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        provider.create_write(requester(), &root, "a.txt").await?;
        let mut writer = provider
            .open_resource_write(requester(), &root, "a.txt", 0)
            .await?;
        writer.write_all(b"rsrc").await?;
        writer.shutdown().await?;

        provider.create_write(requester(), &root, "a.txt").await?;
        let partial = partial_upload_name("a.txt");
        assert_eq!(
            provider
                .resource_fork_size(requester(), &root, &partial)
                .await,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn create_write_refuses_an_upload_in_progress() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let root = HlPath::default();
        let mut writer = provider.create_write(requester(), &root, "a.txt").await?;
        writer.write_all(b"hello").await?;
        writer.flush().await?;

        let second = provider.create_write(requester(), &root, "a.txt").await;
        assert!(second.is_err());
        let resumed = provider
            .open_write_resume(requester(), &root, "a.txt", 2)
            .await;
        assert!(resumed.is_err());
        let partial = dir.path().join(partial_upload_name("a.txt"));
        assert_eq!(tokio::fs::read(&partial).await?, b"hello");
        Ok(())
    }

    #[tokio::test]
    async fn authorize_upload_refuses_to_resume_an_upload_in_progress() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let state = hotline_server::SharedState::default();
        let root = HlPath::default();
        let writer = provider.create_write(requester(), &root, "a.txt").await?;
        let access = hotline_proto::consts::Access::all();
        let resume =
            || state.authorize_upload(&provider, requester(), &root, "a.txt", access, true, 0);

        let busy = "Cannot resume upload of the file “a.txt” because it is already in use.";
        assert_eq!(resume().await, Err(busy.to_string()));
        drop(writer);
        assert_eq!(resume().await, Ok(0));
        Ok(())
    }

    #[tokio::test]
    async fn open_read_starts_at_the_offset() -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;

        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("a.txt"), b"hello").await?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        for (at, rest) in [(0, &b"hello"[..]), (3, b"lo"), (5, b""), (9, b"")] {
            let mut reader = provider
                .open_read(requester(), &HlPath::default(), "a.txt", at)
                .await?;
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf).await?;
            assert_eq!(buf, rest);
        }
        Ok(())
    }

    #[tokio::test]
    async fn open_write_resume_appends_to_an_existing_file() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        let mut writer = provider
            .create_write(requester(), &HlPath::default(), "a.txt")
            .await?;
        writer.write_all(b"hello ").await?;
        writer.shutdown().await?;
        drop(writer);

        let mut resumed = provider
            .open_write_resume(requester(), &HlPath::default(), "a.txt", 6)
            .await?;
        resumed.write_all(b"world").await?;
        resumed.shutdown().await?;

        assert_eq!(
            provider
                .partial_upload_size(requester(), &HlPath::default(), "a.txt")
                .await,
            Some(11)
        );
        Ok(())
    }

    #[tokio::test]
    async fn open_write_resume_truncates_bytes_written_past_the_resume_offset() -> anyhow::Result<()>
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        let mut writer = provider
            .create_write(requester(), &HlPath::default(), "a.txt")
            .await?;
        writer.write_all(b"hello world").await?;
        writer.shutdown().await?;
        drop(writer);

        let mut resumed = provider
            .open_write_resume(requester(), &HlPath::default(), "a.txt", 6)
            .await?;
        resumed.write_all(b"there").await?;
        resumed.shutdown().await?;

        assert_eq!(
            provider
                .partial_upload_size(requester(), &HlPath::default(), "a.txt")
                .await,
            Some(11)
        );
        let mut reader = provider
            .open_read(requester(), &HlPath::default(), "a.txt.hpf", 0)
            .await?;
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await?;
        assert_eq!(buf, b"hello there");
        Ok(())
    }

    #[tokio::test]
    async fn open_write_resume_errors_when_the_file_does_not_exist() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        assert!(
            provider
                .open_write_resume(requester(), &HlPath::default(), "missing.txt", 0)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_comment_round_trips_and_survives_reopening() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        {
            let provider = DiskFileProvider::open(dir.path()).await?;
            assert_eq!(
                provider
                    .comment(requester(), &HlPath::default(), "a.txt")
                    .await,
                None
            );
            provider
                .set_comment(requester(), &HlPath::default(), "a.txt", "a note")
                .await?;
            assert_eq!(
                provider
                    .comment(requester(), &HlPath::default(), "a.txt")
                    .await,
                Some("a note".to_string())
            );
        }

        let reopened = DiskFileProvider::open(dir.path()).await?;
        assert_eq!(
            reopened
                .comment(requester(), &HlPath::default(), "a.txt")
                .await,
            Some("a note".to_string())
        );

        reopened
            .set_comment(requester(), &HlPath::default(), "a.txt", "")
            .await?;
        assert_eq!(
            reopened
                .comment(requester(), &HlPath::default(), "a.txt")
                .await,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn renaming_a_file_carries_its_comment_to_the_new_name() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        provider
            .set_comment(requester(), &HlPath::default(), "a.txt", "a note")
            .await?;

        provider
            .rename(requester(), &HlPath::default(), "a.txt", "b.txt")
            .await?;

        assert_eq!(
            provider
                .comment(requester(), &HlPath::default(), "b.txt")
                .await,
            Some("a note".to_string())
        );
        assert_eq!(
            provider
                .comment(requester(), &HlPath::default(), "a.txt")
                .await,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn moving_a_file_carries_its_comment_to_the_new_directory() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::create_dir(dir.path().join("Dest")).await?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        provider
            .set_comment(requester(), &HlPath::default(), "a.txt", "a note")
            .await?;

        provider
            .r#move(
                requester(),
                &HlPath::default(),
                "a.txt",
                &HlPath::new(["Dest"]),
            )
            .await?;

        assert_eq!(
            provider
                .comment(requester(), &HlPath::new(["Dest"]), "a.txt")
                .await,
            Some("a note".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn renaming_a_folder_carries_its_own_and_its_contents_comments() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::create_dir(dir.path().join("Vacation")).await?;
        tokio::fs::write(dir.path().join("Vacation/photo.png"), b"img").await?;
        provider
            .set_comment(requester(), &HlPath::default(), "Vacation", "a folder note")
            .await?;
        provider
            .set_comment(
                requester(),
                &HlPath::new(["Vacation"]),
                "photo.png",
                "a photo note",
            )
            .await?;

        provider
            .rename(requester(), &HlPath::default(), "Vacation", "Trip")
            .await?;

        assert_eq!(
            provider
                .comment(requester(), &HlPath::default(), "Trip")
                .await,
            Some("a folder note".to_string())
        );
        assert_eq!(
            provider
                .comment(requester(), &HlPath::new(["Trip"]), "photo.png")
                .await,
            Some("a photo note".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_folder_drops_its_own_and_its_contents_comments() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::create_dir(dir.path().join("Vacation")).await?;
        tokio::fs::write(dir.path().join("Vacation/photo.png"), b"img").await?;
        provider
            .set_comment(requester(), &HlPath::default(), "Vacation", "a folder note")
            .await?;
        provider
            .set_comment(
                requester(),
                &HlPath::new(["Vacation"]),
                "photo.png",
                "a photo note",
            )
            .await?;

        provider
            .delete(requester(), &HlPath::default(), "Vacation", true)
            .await?;
        provider
            .mkdir(requester(), &HlPath::default(), "Vacation")
            .await?;

        let reopened = DiskFileProvider::open(dir.path()).await?;
        assert_eq!(
            reopened
                .comment(requester(), &HlPath::default(), "Vacation")
                .await,
            None
        );
        assert_eq!(
            reopened
                .comment(requester(), &HlPath::new(["Vacation"]), "photo.png")
                .await,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_delete_keeps_the_comment() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::create_dir(dir.path().join("Vacation")).await?;
        provider
            .set_comment(requester(), &HlPath::default(), "Vacation", "a folder note")
            .await?;

        assert!(
            provider
                .delete(requester(), &HlPath::default(), "Vacation", false)
                .await
                .is_err()
        );

        assert_eq!(
            provider
                .comment(requester(), &HlPath::default(), "Vacation")
                .await,
            Some("a folder note".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_finder_info_sets_the_listed_type() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        let root = HlPath::default();
        let info = FinderInfo {
            file_type: *b"APPL",
            creator: *b"aust",
            flags: 0x0400,
        };
        provider
            .set_finder_info(requester(), &root, "a.txt", info)
            .await?;

        let entries = provider
            .list(requester(), &root)
            .await
            .context("the folder does not exist")?;
        assert_eq!(&entries[0].file_type, b"APPL");
        assert_eq!(&entries[0].creator, b"aust");
        let stored = provider.finder_info(requester(), &root, "a.txt").await;
        assert_eq!(stored, Some(info));

        let zero_type = FinderInfo {
            flags: 0x0400,
            ..FinderInfo::default()
        };
        provider
            .set_finder_info(requester(), &root, "a.txt", zero_type)
            .await?;
        let info = provider
            .info(requester(), &root, "a.txt")
            .await
            .context("the file does not exist")?;
        assert_eq!(&info.file_type, b"TEXT");
        assert_eq!(&info.creator, b"ttxt");
        Ok(())
    }

    #[tokio::test]
    async fn details_match_the_method_for_each_one() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        tokio::fs::write(dir.path().join("plain.gif"), b"hi").await?;
        tokio::fs::create_dir(dir.path().join("Folder")).await?;
        let root = HlPath::default();
        let info = FinderInfo {
            file_type: *b"TEXT",
            creator: *b"R*ch",
            flags: 0x4000,
        };
        provider
            .set_finder_info(requester(), &root, "a.txt", info)
            .await?;
        provider
            .set_comment(requester(), &root, "a.txt", "a note")
            .await?;
        for name in ["a.txt", "plain.gif", "Folder", "missing", "../a.txt"] {
            let finder_info = provider.finder_info(requester(), &root, name).await;
            let expected = ItemDetails {
                finder_info: finder_info.unwrap_or_default(),
                times: provider.times(requester(), &root, name).await,
                comment: provider.comment(requester(), &root, name).await,
                resource_fork_size: provider.resource_fork_size(requester(), &root, name).await,
            };
            let details = provider.details(requester(), &root, name).await;
            assert_eq!(details, expected, "{name}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn clearing_the_only_comment_removes_the_sidecar() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        let root = HlPath::default();
        provider
            .set_comment(requester(), &root, "a.txt", "a note")
            .await?;
        assert!(dir.path().join("._a.txt").is_file());

        provider
            .set_comment(requester(), &root, "a.txt", "")
            .await?;
        assert!(!dir.path().join("._a.txt").exists());
        Ok(())
    }

    #[tokio::test]
    async fn set_comment_on_a_missing_item_is_not_found() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        let result = provider
            .set_comment(requester(), &HlPath::default(), "a.txt", "a note")
            .await;
        assert_eq!(
            result.err().context("the call succeeded")?.kind(),
            io::ErrorKind::NotFound
        );
        assert!(!dir.path().join("._a.txt").exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_comment_sidecar_never_appears_in_a_directory_listing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let provider = DiskFileProvider::open(dir.path()).await?;
        tokio::fs::write(dir.path().join("a.txt"), b"hi").await?;
        provider
            .set_comment(requester(), &HlPath::default(), "a.txt", "a note")
            .await?;

        let entries = provider
            .list(requester(), &HlPath::default())
            .await
            .context("the folder does not exist")?;
        assert_eq!(entries.len(), 1);
        assert_eq!(&*entries[0].name, "a.txt");
        Ok(())
    }

    #[tokio::test]
    async fn a_dot_name_resolves_to_nothing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::write(dir.path().join("keep.txt"), b"hi").await?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        let result = provider
            .delete(requester(), &HlPath::default(), ".", true)
            .await;
        assert_eq!(
            result.err().context("the call succeeded")?.kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(dir.path().join("keep.txt").is_file());
        assert!(
            provider
                .list(requester(), &HlPath::new(["."]))
                .await
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn delete_trusts_the_passed_is_dir_instead_of_restatting() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        tokio::fs::create_dir(dir.path().join("actually_a_folder")).await?;
        let provider = DiskFileProvider::open(dir.path()).await?;

        // Authorized as a file (is_dir = false); must not fall back to
        // deleting the real directory on disk.
        let result = provider
            .delete(requester(), &HlPath::default(), "actually_a_folder", false)
            .await;
        assert!(result.is_err());
        assert!(dir.path().join("actually_a_folder").is_dir());
        Ok(())
    }
}
