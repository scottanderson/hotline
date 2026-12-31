//! A JSON-file-backed [`BanProvider`]. It keeps every ban in a single
//! sidecar file, so the bans survive a restart.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;

use async_trait::async_trait;
use hotline_server::{BanProvider, BanRecord};
use tokio::sync::RwLock;

/// Persists every ban as one entry in a single `<path>` JSON file, with
/// an in-memory cache so `is_banned` never touches disk.
pub(crate) struct FileBanProvider {
    path: PathBuf,
    cache: RwLock<HashMap<IpAddr, BanRecord>>,
}

impl FileBanProvider {
    /// Loads bans from `path`, or starts empty if it doesn't exist yet.
    pub(crate) async fn open(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        let cache = match tokio::fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            cache: RwLock::new(cache),
        })
    }

    async fn write_cache(&self, cache: &HashMap<IpAddr, BanRecord>) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(cache)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        tokio::fs::write(&self.path, bytes).await
    }
}

#[async_trait]
impl BanProvider for FileBanProvider {
    async fn is_banned(&self, ip: IpAddr) -> Option<BanRecord> {
        let record = self.cache.read().await.get(&ip).cloned()?;
        record.is_active().then_some(record)
    }

    async fn ban(&self, record: BanRecord) -> Result<(), Cow<'static, str>> {
        let mut cache = self.cache.write().await;
        let mut updated = cache.clone();
        updated.insert(record.ip, record);
        self.write_cache(&updated)
            .await
            .map_err(|e| e.to_string())?;
        *cache = updated;
        Ok(())
    }

    async fn unban(&self, ip: IpAddr) -> Result<Option<BanRecord>, Cow<'static, str>> {
        let mut cache = self.cache.write().await;
        let mut updated = cache.clone();
        let Some(record) = updated.remove(&ip) else {
            return Ok(None);
        };
        self.write_cache(&updated)
            .await
            .map_err(|e| e.to_string())?;
        *cache = updated;
        Ok(record.is_active().then_some(record))
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    fn addr() -> IpAddr {
        IpAddr::from([192, 0, 2, 1])
    }

    #[tokio::test]
    async fn ban_round_trips_and_survives_reopening() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bans.json");
        {
            let provider = FileBanProvider::open(&path).await?;
            assert_eq!(provider.is_banned(addr()).await, None);
            provider
                .ban(BanRecord::new(addr(), None))
                .await
                .map_err(anyhow::Error::msg)?;
            assert!(provider.is_banned(addr()).await.is_some());
        }

        let reopened = FileBanProvider::open(&path).await?;
        assert!(reopened.is_banned(addr()).await.is_some());

        assert!(
            reopened
                .unban(addr())
                .await
                .map_err(anyhow::Error::msg)?
                .is_some()
        );
        assert_eq!(reopened.is_banned(addr()).await, None);
        assert_eq!(
            reopened.unban(addr()).await.map_err(anyhow::Error::msg)?,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_malformed_file_reports_its_path_in_the_error() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bans.json");
        tokio::fs::write(&path, b"not json").await?;

        let error = FileBanProvider::open(&path)
            .await
            .err()
            .context("the call succeeded")?;
        assert!(error.to_string().contains(&path.display().to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_write_leaves_the_cache_unchanged() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bans.json");
        let provider = FileBanProvider::open(&path).await?;

        // Put a directory where the ban file should be, so every write fails.
        tokio::fs::create_dir(&path).await?;

        assert!(provider.ban(BanRecord::new(addr(), None)).await.is_err());
        assert_eq!(provider.is_banned(addr()).await, None);
        Ok(())
    }
}
