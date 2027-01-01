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
    },
}

impl BannerKind {
    /// The 4-byte tag sent as [`myField_ServerBannerType`] (152).
    ///
    /// [`myField_ServerBannerType`]: hotline_proto::FieldId::ServerBannerType
    pub const fn type_tag(&self) -> [u8; 4] {
        match self {
            Self::Url(_) => *b"URL ",
            Self::Image { format } => *format,
        }
    }

    /// The URL of a [`BannerKind::Url`] banner.
    pub(crate) fn into_url(self) -> Option<String> {
        match self {
            Self::Url(url) => Some(url),
            Self::Image { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_banner_type_tag_is_its_format() {
        let kind = BannerKind::Image { format: *b"JPEG" };
        assert_eq!(&kind.type_tag(), b"JPEG");
    }
}
