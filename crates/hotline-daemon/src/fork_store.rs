//! Where a [`DiskFileProvider`](crate::file::DiskFileProvider) keeps each
//! item's Finder info, comment, and resource fork.

use std::io;
use std::path::Path;
use std::sync::Arc;

use clap::ValueEnum;
use hotline_server::{BoxedReader, BoxedWriter, FinderInfo};

use crate::apple_double::{self, Sidecar, Sidecars};

/// Stores the Mac metadata of the items on disk. Each `item` is the path
/// of a file or folder. A store that cannot keep the Finder info or the
/// comment returns `Unsupported` when it is set. A call blocks on the
/// disk.
pub trait ForkStore: Send + Sync {
    /// Whether the store keeps `name` for itself. A listing hides it, and
    /// a path cannot name it.
    fn is_reserved(&self, _name: &str) -> bool {
        false
    }

    /// `name`, changed so that the store does not keep it for itself.
    fn unreserved_name(&self, name: String) -> String {
        name
    }

    /// The stored data of `item`, empty when there is none.
    fn read(&self, item: &Path) -> Sidecar;

    /// Store the Finder info of `item`, which exists.
    fn set_finder_info(&self, item: &Path, info: FinderInfo) -> io::Result<()>;

    /// Store the comment of `item`, which exists.
    fn set_comment(&self, item: &Path, comment: &str) -> io::Result<()>;

    /// Read the resource fork from `at` onward.
    fn open_resource_read(&self, item: &Path, at: u64) -> io::Result<BoxedReader>;

    /// Write the resource fork from `at` onward, and cut it to `at`.
    fn open_resource_write(&self, item: &Path, at: u64) -> io::Result<BoxedWriter>;

    /// Drop the stored data of `item`, for a new file there.
    fn clear(&self, item: &Path) -> io::Result<()>;

    /// Delete `item` and its stored data.
    fn remove(&self, item: &Path, is_dir: bool) -> io::Result<()> {
        remove_item(item, is_dir)
    }

    /// Move `from` and its stored data to `to`, which does not exist.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        rename_item(from, to)
    }
}

/// The [`ForkStore`] that `--fork-store` selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ForkStoreKind {
    /// An AppleDouble file, `._name`, beside each item.
    AppleDouble,
    /// No storage. Each item has no Finder info, comment, or resource fork.
    #[value(name = "none")]
    NoStore,
}

impl ForkStoreKind {
    /// A new store of this kind.
    pub fn store(self) -> Box<dyn ForkStore> {
        match self {
            Self::AppleDouble => Box::new(AppleDoubleStore::default()),
            Self::NoStore => Box::new(NoForkStore),
        }
    }
}

/// Move the file or folder `from` to `to`. `AlreadyExists` if `to` exists,
/// where the system and the file system can check this in the move.
fn rename_item(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;

        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
            result => return Ok(result?),
        }
    }
    std::fs::rename(from, to)
}

/// Delete the file or folder at `item`.
fn remove_item(item: &Path, is_dir: bool) -> io::Result<()> {
    if is_dir {
        std::fs::remove_dir_all(item)
    } else {
        std::fs::remove_file(item)
    }
}

/// Keeps each item's data in its AppleDouble sidecar (see [`apple_double`]).
#[derive(Default)]
pub struct AppleDoubleStore {
    sidecars: Arc<Sidecars>,
}

impl AppleDoubleStore {
    /// Hold the lock, and run `change` on the sidecar of `item`. `NotFound`
    /// if the item does not exist, and `ResourceBusy` while an upload
    /// writes its resource fork.
    fn update(&self, item: &Path, change: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        std::fs::symlink_metadata(item)?;
        let _sidecars = self.sidecars.lock();
        if self.sidecars.contains(&apple_double::path_of(item)) {
            Err(io::ErrorKind::ResourceBusy)?;
        }
        change()
    }
}

impl ForkStore for AppleDoubleStore {
    fn is_reserved(&self, name: &str) -> bool {
        name.starts_with(apple_double::PREFIX)
    }

    fn unreserved_name(&self, mut name: String) -> String {
        if self.is_reserved(&name) {
            name.replace_range(..1, "-");
        }
        name
    }

    fn read(&self, item: &Path) -> Sidecar {
        apple_double::read(item).unwrap_or_default()
    }

    fn set_finder_info(&self, item: &Path, info: FinderInfo) -> io::Result<()> {
        self.update(item, || apple_double::set_finder_info(item, info))
    }

    fn set_comment(&self, item: &Path, comment: &str) -> io::Result<()> {
        self.update(item, || apple_double::set_comment(item, comment))
    }

    fn open_resource_read(&self, item: &Path, at: u64) -> io::Result<BoxedReader> {
        apple_double::open_resource_read(item, at)
    }

    fn open_resource_write(&self, item: &Path, at: u64) -> io::Result<BoxedWriter> {
        std::fs::symlink_metadata(item)?;
        let _sidecars = self.sidecars.lock();
        let path = apple_double::path_of(item);
        let claim = self
            .sidecars
            .claim(&path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::ResourceBusy))?;
        let writer = apple_double::open_resource_write(item, at, claim)?;
        Ok(Box::new(writer))
    }

    fn clear(&self, item: &Path) -> io::Result<()> {
        let _sidecars = self.sidecars.lock();
        apple_double::remove(&apple_double::path_of(item))
    }

    fn remove(&self, item: &Path, is_dir: bool) -> io::Result<()> {
        let _sidecars = self.sidecars.lock();
        remove_item(item, is_dir)?;
        if let Err(error) = apple_double::remove(&apple_double::path_of(item)) {
            tracing::debug!(%error, ?item, "could not remove the sidecar of a deleted entry");
        }
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let _sidecars = self.sidecars.lock();
        rename_item(from, to)?;
        apple_double::rename(&apple_double::path_of(from), &apple_double::path_of(to))
    }
}

/// Keeps nothing. A change to Finder info or a comment is `Unsupported`,
/// and a written resource fork is discarded.
pub struct NoForkStore;

impl ForkStore for NoForkStore {
    fn read(&self, _item: &Path) -> Sidecar {
        Sidecar::default()
    }

    fn set_finder_info(&self, _item: &Path, _info: FinderInfo) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn set_comment(&self, _item: &Path, _comment: &str) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn open_resource_read(&self, _item: &Path, _at: u64) -> io::Result<BoxedReader> {
        Ok(Box::new(tokio::io::empty()))
    }

    fn open_resource_write(&self, _item: &Path, _at: u64) -> io::Result<BoxedWriter> {
        Ok(Box::new(tokio::io::sink()))
    }

    fn clear(&self, _item: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod tests {
    use super::*;

    #[test]
    fn rename_keeps_an_item_that_has_the_new_name() -> io::Result<()> {
        for kind in [ForkStoreKind::AppleDouble, ForkStoreKind::NoStore] {
            let dir = tempfile::tempdir()?;
            let (from, to) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
            std::fs::write(&from, b"a")?;
            std::fs::write(&to, b"b")?;

            let renamed = kind.store().rename(&from, &to);

            let error = renamed.map_err(|e| e.kind());
            assert_eq!(error, Err(io::ErrorKind::AlreadyExists));
            assert_eq!(std::fs::read(&from)?, b"a");
            assert_eq!(std::fs::read(&to)?, b"b");
        }
        Ok(())
    }
}
