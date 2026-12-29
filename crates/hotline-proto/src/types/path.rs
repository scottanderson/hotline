//! [`HlPath`]: a file/news path field.

use crate::TryEncode;
use crate::error::{ProtoError, Result};
use crate::text_encoding::Encoding;
use crate::wire::{SliceReader, TextWriter, Writer};

/// A file/news path: a sequence of directory-level names from root to leaf.
/// Wire shape per the older guide: `levels(2)` then, per level,
/// `reserved(2)=0 | name_len(1) | name`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HlPath {
    /// Directory components, root-to-leaf (does not include the file name
    /// itself for file operations, that's a separate [`myField_FileName`] (201) field).
    ///
    /// [`myField_FileName`]: crate::FieldId::FileName
    pub components: Vec<String>,
}

impl HlPath {
    /// The most components that the decoder accepts.
    const MAX_COMPONENTS: usize = 256;

    /// Build a path from components.
    pub fn new(components: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            components: components.into_iter().map(Into::into).collect(),
        }
    }

    /// The path of `name` in the folder at this path.
    pub fn join(&self, name: impl Into<String>) -> Self {
        let components = self.components.iter().cloned();
        Self {
            components: components.chain([name.into()]).collect(),
        }
    }

    /// The last name. Empty for an empty path.
    pub fn name(&self) -> &str {
        self.components.last().map_or("", String::as_str)
    }

    /// The path of the folder that holds this one. `None` for an empty path.
    pub fn parent(&self) -> Option<Self> {
        let (_, parent) = self.components.split_last()?;
        Some(Self::new(parent))
    }

    /// The parent path and the last name. An empty path gives itself and
    /// an empty name.
    pub fn split_last(mut self) -> (Self, String) {
        let name = self.components.pop().unwrap_or_default();
        (self, name)
    }

    /// Decode a path from a field's raw data.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let mut r = SliceReader::new(buf).with_encoding(encoding);
        let levels = r.u16().map(usize::from)?;
        if levels > Self::MAX_COMPONENTS {
            return Err(ProtoError::Malformed(format!(
                "path has {levels} components, more than the max of {}",
                Self::MAX_COMPONENTS
            )));
        }
        let mut components = Vec::with_capacity(levels);
        for _ in 0..levels {
            let _reserved = r.u16()?;
            let component = r.pstring()?;
            components.push(component);
        }
        Ok(Self { components })
    }
}

impl TryEncode for HlPath {
    /// Append the bytes of a [`myField_FilePath`] (202) or
    /// [`myField_NewsPath`] (325) field.
    ///
    /// Cuts each component name at a whole character to 255 bytes. Fails
    /// if the path has more than 65535 components.
    ///
    /// [`myField_FilePath`]: crate::FieldId::FilePath
    /// [`myField_NewsPath`]: crate::FieldId::NewsPath
    fn try_encode_into(&self, w: &mut TextWriter<'_>) -> Result<()> {
        w.path(self)?;
        Ok(())
    }
}

impl TextWriter<'_> {
    /// Write `path` in the [`HlPath::try_encode`] form.
    pub(crate) fn path(&mut self, path: &HlPath) -> Result<&mut Self> {
        self.count_prefixed_with("path components", &path.components, |w, name| {
            w.u16(0).pstring(name)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;
    use crate::wire::VecWriter;

    #[test]
    fn path_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::new(["Games", "Emulators"]);
        let bytes = path.try_encode(encoding)?;
        assert_eq!(HlPath::decode(&bytes, encoding)?, path);
        Ok(())
    }

    #[test]
    fn split_last_gives_the_parent_and_the_last_name() {
        let path = HlPath::new(["a", "b"]);
        assert_eq!(path.split_last(), (HlPath::new(["a"]), "b".into()));
        assert_eq!(
            HlPath::default().split_last(),
            (HlPath::default(), String::new())
        );
    }

    #[test]
    fn join_and_parent_walk_the_path() {
        let games = HlPath::default().join("Games");
        let doom = games.join("Doom");
        assert_eq!(doom, HlPath::new(["Games", "Doom"]));
        assert_eq!(doom.name(), "Doom");
        assert_eq!(doom.parent(), Some(games));
        assert_eq!(HlPath::default().parent(), None);
        assert_eq!(HlPath::default().name(), "");
    }

    #[test]
    fn empty_path_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::default();
        assert_eq!(HlPath::decode(&path.try_encode(encoding)?, encoding)?, path);
        Ok(())
    }

    #[test]
    fn path_encode_cuts_a_component_to_255_bytes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::new(["x".repeat(256)]);
        let bytes = path.try_encode(encoding)?;
        assert_eq!(
            HlPath::decode(&bytes, encoding)?,
            HlPath::new(["x".repeat(255)])
        );
        Ok(())
    }

    #[test]
    fn path_decode_rejects_too_many_components() {
        let encoding = text_encoding::DEFAULT;
        let buf = VecWriter::new()
            .u16((HlPath::MAX_COMPONENTS + 1) as u16)
            .bytes(&[0; HlPath::MAX_COMPONENTS + 1])
            .finish();
        assert!(matches!(
            HlPath::decode(&buf, encoding),
            Err(ProtoError::Malformed(_))
        ));
    }

    #[test]
    fn path_encode_rejects_more_than_65535_components() {
        let path = HlPath::new(vec![""; 65536]);
        assert!(matches!(
            path.try_encode(text_encoding::DEFAULT),
            Err(ProtoError::TooLong {
                what: "path components",
                len: 65536
            })
        ));
    }
}
