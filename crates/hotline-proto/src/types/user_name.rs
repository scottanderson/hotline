//! [`UserNameWithInfo`]: the packed `myField_UserNameWithInfo` (300) record.

use crate::Encode;
use crate::error::Result;
use crate::text_encoding::Encoding;
use crate::types::UserFlags;
use crate::wire::{ArrayReader, SliceReader, Writer};

/// The packed [`myField_UserNameWithInfo`] (300) record from userlist
/// replies.
///
/// [`myField_UserNameWithInfo`]: crate::FieldId::UserNameWithInfo
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserNameWithInfo {
    /// Socket / connection ID for this user.
    pub user_id: u16,
    /// Icon ID.
    pub icon: u16,
    /// See [`UserFlags`] bit meanings.
    pub flags: UserFlags,
    /// Display name.
    pub name: Box<str>,
}

impl UserNameWithInfo {
    /// Byte length of the fixed part, before the variable-length name:
    /// `user_id(2) | icon(2) | flags(2) | name_len(2)`.
    const LEN: usize = 8;

    /// The longest name that keeps the record within the 65535 bytes of a
    /// field: 65535 less [`Self::LEN`].
    const MAX_NAME_LEN: u16 = u16::MAX - Self::LEN as u16;

    /// Decode from a field's raw data.
    pub fn decode(buf: &[u8], encoding: Encoding) -> Result<Self> {
        let mut slice = SliceReader::new(buf);
        let mut r = slice.array::<{ Self::LEN }>().map(ArrayReader::new)?;
        let user_id = r.u16();
        let icon = r.u16();
        let flags = r.u16();
        let name_len = r.u16();
        r.finish();
        let bytes = slice.bytes(name_len.into())?;
        let name = encoding.decode(bytes);
        Ok(Self {
            user_id,
            icon,
            flags: UserFlags::from_bits_retain(flags),
            name: name.into(),
        })
    }
}

impl Encode for UserNameWithInfo {
    /// Append the packed wire representation. Cuts the name at a whole
    /// character so that the record fits in a field.
    fn encode_into(&self, encoding: Encoding, out: &mut Vec<u8>) {
        out.reserve(self.name.len().saturating_add(Self::LEN));
        out.u16(self.user_id)
            .u16(self.icon)
            .u16(self.flags.bits())
            .with_encoding(encoding)
            .wstring(&self.name, Self::MAX_NAME_LEN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_encoding;
    use crate::types::UserFlags;

    #[test]
    fn user_name_with_info_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let user = UserNameWithInfo {
            user_id: 7,
            icon: 128,
            flags: UserFlags::AWAY,
            name: "Virtual1".into(),
        };
        let bytes = user.encode(encoding);
        assert_eq!(UserNameWithInfo::decode(&bytes, encoding)?, user);
        Ok(())
    }

    #[test]
    fn user_name_with_info_round_trips_mac_roman_accented_name() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        // e-acute (0x8E) exists in Mac OS Roman, so it round-trips exactly.
        let user = UserNameWithInfo {
            user_id: 1,
            icon: 0,
            flags: UserFlags::empty(),
            name: "Ren\u{e9}".into(),
        };
        let bytes = user.encode(encoding);
        assert_eq!(
            &*UserNameWithInfo::decode(&bytes, encoding)?.name,
            "Ren\u{e9}"
        );
        Ok(())
    }

    #[test]
    fn user_name_with_info_falls_back_for_text_outside_mac_roman() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        // CJK text doesn't exist in Mac OS Roman, so each character is lossy.
        let user = UserNameWithInfo {
            user_id: 1,
            icon: 0,
            flags: UserFlags::empty(),
            name: "日本語".into(),
        };
        let bytes = user.encode(encoding);
        assert_eq!(&*UserNameWithInfo::decode(&bytes, encoding)?.name, "???");
        Ok(())
    }

    #[test]
    fn user_name_with_info_cuts_a_name_to_fit_in_a_field() {
        let user = UserNameWithInfo {
            user_id: 1,
            icon: 0,
            flags: UserFlags::empty(),
            name: "x".repeat(65536).into(),
        };
        assert_eq!(user.encode(text_encoding::DEFAULT).len(), 65535);
    }
}
