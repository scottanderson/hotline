/// A configured banner's shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BannerKind {
    /// Show a URL to the client directly; nothing to fetch over `HTXF`.
    Url(String),
    /// A fetchable image; `format` is the 4-byte type tag sent as
    /// [`myField_ServerBannerType`] (152), e.g. `*b"JPEG"`, `*b"GIFf"`,
    /// `*b"PICT"`, or `*b"BMP "`.
    ///
    /// [`myField_ServerBannerType`]: hotline_proto::FieldId::ServerBannerType
    Image {
        /// The 4-byte type tag, e.g. `*b"JPEG"`.
        format: [u8; 4],
        /// The page that a click on the image opens.
        url: Option<String>,
    },
}

impl BannerKind {
    /// The 4-byte tag sent as [`myField_ServerBannerType`] (152).
    ///
    /// [`myField_ServerBannerType`]: hotline_proto::FieldId::ServerBannerType
    pub const fn type_tag(&self) -> [u8; 4] {
        match self {
            Self::Url(_) => *b"URL ",
            Self::Image { format, .. } => *format,
        }
    }

    /// The URL sent as [`myField_ServerBannerUrl`] (153).
    ///
    /// [`myField_ServerBannerUrl`]: hotline_proto::FieldId::ServerBannerUrl
    pub(crate) fn into_url(self) -> Option<String> {
        match self {
            Self::Url(url) => Some(url),
            Self::Image { url, .. } => url,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_banner_type_tag_is_its_format() {
        let kind = BannerKind::Image {
            format: *b"JPEG",
            url: None,
        };
        assert_eq!(&kind.type_tag(), b"JPEG");
    }

    #[test]
    fn image_banner_url_is_the_page_that_a_click_opens() {
        let kind = BannerKind::Image {
            format: *b"JPEG",
            url: Some("http://example.com/".to_string()),
        };
        assert_eq!(kind.into_url().as_deref(), Some("http://example.com/"));
    }
}
