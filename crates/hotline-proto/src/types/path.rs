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
    /// Decoder-side safety bound on component count, well beyond any real
    /// client's directory depth, to avoid an oversized allocation from a
    /// malformed `levels` count.
    const MAX_COMPONENTS: usize = 256;

    /// Build a path from components.
    pub fn new(components: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            components: components.into_iter().map(Into::into).collect(),
        }
    }

    /// The parent path and the last name. An empty path gives itself and
    /// an empty name.
    pub fn split_last(mut self) -> (Self, String) {
        let name = self.components.pop().unwrap_or_default();
        (self, name)
    }

    /// Decode a path from a field's raw data.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let mut r = SliceReader::new(buf);
        let levels = r.u16().map(usize::from)?;
        if levels > Self::MAX_COMPONENTS {
            return Err(ProtoError::Malformed(format!(
                "path has {levels} components, more than the max of {}",
                Self::MAX_COMPONENTS
            )));
        }
        let mut components = Vec::with_capacity(levels);
        for _ in 0..levels {
            // 2 reserved bytes, then a 1-byte length prefix (pstring-style).
            let [_, _, name_len] = r.array()?;
            let bytes = r.bytes(name_len.into())?;
            components.push(encoding.decode(bytes));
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
    fn try_encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) -> Result<()> {
        let bytes = self.try_encode(encoding)?;
        out.extend_from_slice(&bytes);
        Ok(())
    }

    fn try_encode(&self, encoding: Encoding) -> Result<Vec<u8>> {
        let mut w = Vec::new();
        w.with_encoding(encoding).path(self)?;
        Ok(w.finish())
    }
}

impl TextWriter<'_> {
    /// Write `path` in the [`HlPath::try_encode`] form.
    pub(crate) fn path(&mut self, path: &HlPath) -> Result<&mut Self> {
        let count = path.components.len();
        let count = u16::try_from(count).map_err(|_| ProtoError::TooLong {
            what: "path components",
            len: count,
        })?;
        let mut w = self.u16(count);
        for name in &path.components {
            w = w.u16(0).pstring(name);
        }
        Ok(w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;
    use crate::wire::VecWriter;

    #[test]
    fn path_round_trips() {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::new(["Games", "Emulators"]);
        let bytes = path.try_encode(encoding).unwrap();
        assert_eq!(HlPath::decode(&bytes, encoding).unwrap(), path);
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
    fn empty_path_round_trips() {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::default();
        assert_eq!(
            HlPath::decode(&path.try_encode(encoding).unwrap(), encoding).unwrap(),
            path
        );
    }

    #[test]
    fn path_encode_cuts_a_component_to_255_bytes() {
        let encoding = text_encoding::DEFAULT;
        let path = HlPath::new(["x".repeat(256)]);
        let bytes = path.try_encode(encoding).unwrap();
        assert_eq!(
            HlPath::decode(&bytes, encoding).unwrap(),
            HlPath::new(["x".repeat(255)])
        );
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
