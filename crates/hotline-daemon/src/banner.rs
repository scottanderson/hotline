//! A local-image-file-backed [`BannerProvider`]. `hls` plugs it in when
//! the configured banner is an image that clients fetch over `HTXF`.

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hotline_server::{BannerKind, BannerProvider, BoxedReader};

/// Serves a single local file as the image a [`myTran_DownloadBanner`] (212)
/// download returns.
///
/// [`myTran_DownloadBanner`]: hotline_proto::Opcode::DownloadBanner
pub(crate) struct FileBannerProvider {
    path: PathBuf,
    format: [u8; 4],
    url: Option<String>,
}

impl FileBannerProvider {
    /// Opens `path`, inferring the wire format tag from its extension
    /// (`.jpg`/`.jpeg` -> `JPEG`, `.gif` -> `GIFf`, `.pct`/`.pict` ->
    /// `PICT`, `.bmp`/`.dib` -> `BMP `). Fails if `path` doesn't exist or
    /// its extension isn't one of those. A click on the image opens `url`.
    pub(crate) async fn open(path: impl Into<PathBuf>, url: Option<String>) -> io::Result<Self> {
        let path = path.into();
        tokio::fs::metadata(&path).await?;
        let format = format_from_extension(&path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: unrecognized banner image extension", path.display()),
            )
        })?;
        Ok(Self { path, format, url })
    }
}

fn format_from_extension(path: &Path) -> Option<[u8; 4]> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "jpg" | "jpeg" => *b"JPEG",
        "gif" => *b"GIFf",
        "pct" | "pict" => *b"PICT",
        "bmp" | "dib" => *b"BMP ",
        _ => return None,
    })
}

#[async_trait]
impl BannerProvider for FileBannerProvider {
    async fn kind(&self) -> Option<BannerKind> {
        Some(BannerKind::Image {
            format: self.format,
            url: self.url.clone(),
        })
    }

    async fn open_read(&self) -> io::Result<BoxedReader> {
        let file = tokio::fs::File::open(&self.path).await?;
        Ok(Box::new(file))
    }

    async fn size(&self) -> io::Result<u64> {
        let metadata = tokio::fs::metadata(&self.path).await?;
        Ok(metadata.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_the_image_format_from_its_extension() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("banner.gif");
        tokio::fs::write(&path, b"GIF89a...").await?;

        let provider = FileBannerProvider::open(&path, None).await?;
        assert_eq!(
            provider.kind().await,
            Some(BannerKind::Image {
                format: *b"GIFf",
                url: None,
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn reports_the_url_that_a_click_opens() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("banner.gif");
        tokio::fs::write(&path, b"GIF89a...").await?;

        let url = Some("http://example.com/".to_string());
        let provider = FileBannerProvider::open(&path, url.clone()).await?;
        assert_eq!(
            provider.kind().await,
            Some(BannerKind::Image {
                format: *b"GIFf",
                url,
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn serves_the_files_bytes_and_size() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("banner.jpg");
        tokio::fs::write(&path, b"hello banner").await?;

        let provider = FileBannerProvider::open(&path, None).await?;
        assert_eq!(provider.size().await?, 12);

        let mut reader = provider.open_read().await?;
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes).await?;
        assert_eq!(bytes, b"hello banner");
        Ok(())
    }

    #[tokio::test]
    async fn open_fails_for_a_missing_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("missing.jpg");

        assert!(FileBannerProvider::open(&path, None).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn open_fails_for_an_unrecognized_extension() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("banner.webp");
        tokio::fs::write(&path, b"...").await?;

        assert!(FileBannerProvider::open(&path, None).await.is_err());
        Ok(())
    }
}
