//! A binary property list (`bplist00`) that holds one string, as macOS
//! keeps a Finder comment.

use hotline_proto::wire::Writer;

/// The magic number and version at the start of the list.
const MAGIC: &[u8; 8] = b"bplist00";
/// The length of the trailer at the end of the list.
const TRAILER_LEN: usize = 32;

/// `s` as a property list. An ASCII string is one byte for each
/// character, and another string is UTF-16BE.
pub(crate) fn encode_string(s: &str) -> Vec<u8> {
    let mut list = Vec::new();
    let list = list.bytes(MAGIC);
    let list = if s.is_ascii() {
        write_marker(list, 0x50, s.len()).bytes(s.as_bytes())
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut list = write_marker(list, 0x60, units.len());
        for unit in units {
            list = list.u16(unit);
        }
        list
    };
    let table_at = list.len() as u64;
    // The offset table: the one object starts after the magic number.
    list.u8(MAGIC.len() as u8)
        .bytes(&[0; 6])
        .bytes(&[1, 1])
        .u64(1)
        .u64(0)
        .u64(table_at)
        .finish()
}

/// Write the marker of an object of `kind` with `count` units. A count of
/// 15 or more follows the marker as an integer object.
fn write_marker(list: &mut Vec<u8>, kind: u8, count: usize) -> &mut Vec<u8> {
    if count < 15 {
        return list.u8(kind | count as u8);
    }
    let list = list.u8(kind | 0x0F);
    match count {
        0..=0xFF => list.u8(0x10).u8(count as u8),
        0x100..=0xFFFF => list.u8(0x11).u16(count as u16),
        0x1_0000..=0xFFFF_FFFF => list.u8(0x12).u32(count as u32),
        _ => list.u8(0x13).u64(count as u64),
    }
}

/// The string at the top of the property list `list`. `None` if `list` is
/// not a property list, or if its top object is not a string.
pub(crate) fn decode_string(list: &[u8]) -> Option<String> {
    if !list.starts_with(MAGIC) {
        return None;
    }
    let trailer_at = list.len().checked_sub(TRAILER_LEN)?;
    let trailer = list.get(trailer_at..)?;
    let offset_size = trailer.get(6).copied().map(usize::from)?;
    let top = trailer.get(16..24).and_then(be_usize)?;
    let table_at = trailer.get(24..32).and_then(be_usize)?;
    let table_len = top.checked_mul(offset_size)?;
    let entry_at = table_at.checked_add(table_len)?;
    let entry_end = entry_at.checked_add(offset_size)?;
    let object_at = list.get(entry_at..entry_end).and_then(be_usize)?;
    let object = list.get(object_at..)?;
    let (&marker, rest) = object.split_first()?;
    let (count, rest) = match marker & 0x0F {
        0x0F => {
            let (&int_marker, rest) = rest.split_first()?;
            if int_marker & 0xF0 != 0x10 {
                return None;
            }
            let len = 1usize.checked_shl(u32::from(int_marker & 0x0F))?;
            let count = rest.get(..len).and_then(be_usize)?;
            let rest = rest.get(len..)?;
            (count, rest)
        }
        count => (usize::from(count), rest),
    };
    match marker & 0xF0 {
        0x50 => {
            let bytes = rest.get(..count)?;
            bytes
                .is_ascii()
                .then(|| String::from_utf8_lossy(bytes).into_owned())
        }
        0x60 => {
            let len = count.checked_mul(2)?;
            let bytes = rest.get(..len)?;
            let units: Vec<u16> = bytes
                .as_chunks()
                .0
                .iter()
                .copied()
                .map(u16::from_be_bytes)
                .collect();
            String::from_utf16(&units).ok()
        }
        _ => None,
    }
}

/// The big-endian unsigned integer in `bytes`, of at most 8 bytes, if it
/// fits in a `usize`.
fn be_usize(bytes: &[u8]) -> Option<usize> {
    (bytes.len() <= 8)
        .then(|| {
            bytes
                .iter()
                .fold(0u64, |n, &byte| (n << 8) | u64::from(byte))
        })
        .and_then(|n| usize::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    use hotline_proto::wire::VecWriter;

    use super::*;

    #[test]
    fn an_ascii_string_is_one_byte_for_each_character() {
        let expected = VecWriter::new()
            .bytes(b"bplist00\x56a note\x08")
            .bytes(&[0, 0, 0, 0, 0, 0, 1, 1])
            .u64(1)
            .u64(0)
            .u64(15)
            .finish();
        assert_eq!(encode_string("a note"), expected);
        assert_eq!(decode_string(&expected).as_deref(), Some("a note"));
    }

    #[test]
    fn another_string_is_utf16() {
        let list = encode_string("café");
        assert_eq!(&list[8..17], b"\x64\x00c\x00a\x00f\x00\xe9");
        assert_eq!(decode_string(&list).as_deref(), Some("café"));
    }

    #[test]
    fn a_long_string_has_its_count_as_an_integer() {
        let text = "x".repeat(300);
        let list = encode_string(&text);
        assert_eq!(&list[8..12], &[0x5F, 0x11, 0x01, 0x2C]);
        assert_eq!(decode_string(&list), Some(text));
    }

    #[test]
    fn a_list_that_is_not_a_string_is_none() {
        assert_eq!(decode_string(b"not a list"), None);
        let mut list = encode_string("a");
        list[8] = 0x08;
        assert_eq!(decode_string(&list), None);
    }
}
