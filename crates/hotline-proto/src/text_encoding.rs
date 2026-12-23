//! Wire text encoding, pluggable per [`Encoding`].
//!
//! The classic client uses Mac OS Roman; [`DEFAULT`] matches that. Any
//! other [WHATWG](https://encoding.spec.whatwg.org/) label works via
//! [`Encoding::from_label`].

use std::sync::Arc;

use arc_swap::ArcSwap;

/// A text encoding on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoding(&'static encoding_rs::Encoding);

/// A connection's active text encoding, shared and swappable across clones.
#[derive(Clone, Debug)]
pub struct EncodingHandle(Arc<ArcSwap<Encoding>>);

/// Default wire encoding: Mac OS Roman.
pub const DEFAULT: Encoding = Encoding(encoding_rs::MACINTOSH);

impl Default for EncodingHandle {
    fn default() -> Self {
        Self::from(DEFAULT)
    }
}

impl EncodingHandle {
    /// This handle's current encoding.
    pub fn get(&self) -> Encoding {
        **self.0.load()
    }

    /// Switch every clone of this handle to `encoding` from the next [`EncodingHandle::get`] on.
    pub fn set(&self, encoding: Encoding) {
        self.0.store(Arc::new(encoding));
    }
}

impl From<Encoding> for EncodingHandle {
    fn from(value: Encoding) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(value)))
    }
}

/// Byte substituted for an unmappable codepoint.
const FALLBACK_BYTE: u8 = b'?';

impl Encoding {
    /// The encoding with the [WHATWG](https://encoding.spec.whatwg.org/)
    /// label `label`, such as `macintosh` or `utf-8`. `Err` for an unknown
    /// label, or for an encoding that encodes to another one, such as UTF-16.
    pub fn from_label(label: &str) -> Result<Self, String> {
        match encoding_rs::Encoding::for_label(label.trim().as_bytes()) {
            Some(encoding) if encoding.output_encoding() == encoding => Ok(Self(encoding)),
            Some(encoding) => Err(format!("{} cannot encode text", encoding.name())),
            None => Err(format!("unknown encoding {label:?}")),
        }
    }

    /// Decode `bytes`.
    pub fn decode(self, bytes: &[u8]) -> String {
        self.0.decode_without_bom_handling(bytes).0.into_owned()
    }

    /// The longest start of `s` that encodes to at most `max` bytes, cut
    /// at a character boundary.
    pub fn cut(self, s: &str, max: usize) -> &str {
        if self.always_fits(s, max) {
            return s;
        }
        self.encode_start_into(s, max, &mut Vec::new())
    }

    /// Encode `s`. An unmappable codepoint becomes a single
    /// `FALLBACK_BYTE`, not `encoding_rs`'s own multi-byte numeric
    /// reference (`"&#127881;"`).
    pub fn encode(self, s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(s, &mut out);
        out
    }

    /// Whether the UTF-8 bytes of `s` are also its bytes in this encoding.
    pub(crate) fn is_verbatim(self, s: &str) -> bool {
        self.0 == encoding_rs::UTF_8 || (self.0.is_ascii_compatible() && s.is_ascii())
    }

    /// Whether each text as long as `s` encodes to at most `max` bytes.
    fn always_fits(self, s: &str, max: usize) -> bool {
        let encoder = self.0.new_encoder();
        let len = encoder.max_buffer_length_from_utf8_without_replacement(s.len());
        self.0.is_ascii_compatible() && len.is_some_and(|len| len <= max)
    }

    /// Append `s` to `out`, encoded as [`Encoding::encode`] does.
    pub(crate) fn encode_into(self, s: &str, out: &mut Vec<u8>) {
        if self.is_verbatim(s) {
            out.extend_from_slice(s.as_bytes());
            return;
        }
        let mut encoder = self.0.new_encoder();
        let mut remaining = s;
        loop {
            // Reserve worst case up front so `OutputFull` only recurs if `remaining` grew.
            out.reserve(
                encoder
                    .max_buffer_length_from_utf8_without_replacement(remaining.len())
                    .unwrap_or(remaining.len()),
            );
            let (result, read) =
                encoder.encode_from_utf8_to_vec_without_replacement(remaining, out, true);
            remaining = remaining.get(read..).unwrap_or_default();
            match result {
                encoding_rs::EncoderResult::InputEmpty => break,
                encoding_rs::EncoderResult::OutputFull => continue,
                encoding_rs::EncoderResult::Unmappable(_) => out.push(FALLBACK_BYTE),
            }
        }
    }

    /// The length of `s` encoded as [`Encoding::encode`] does.
    pub fn encoded_len(self, s: &str) -> usize {
        if self.is_verbatim(s) {
            return s.len();
        }
        let mut encoder = self.0.new_encoder();
        let mut buf = [0; 256];
        let mut len: usize = 0;
        let mut remaining = s;
        loop {
            let (result, read, wrote) =
                encoder.encode_from_utf8_without_replacement(remaining, &mut buf, true);
            remaining = remaining.get(read..).unwrap_or_default();
            len = len.saturating_add(wrote);
            match result {
                encoding_rs::EncoderResult::InputEmpty => break len,
                encoding_rs::EncoderResult::OutputFull => {}
                encoding_rs::EncoderResult::Unmappable(_) => len = len.saturating_add(1),
            }
        }
    }

    /// Encode `s` as [`Encoding::encode`] does, cut at a whole character to
    /// at most `max` bytes.
    pub fn encode_truncated(self, s: &str, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_truncated_into(s, max, &mut out);
        out
    }

    /// Append `s` to `out`, encoded as [`Encoding::encode_truncated`] does.
    pub(crate) fn encode_truncated_into(self, s: &str, max: usize, out: &mut Vec<u8>) {
        self.encode_start_into(s, max, out);
    }

    /// Append the bytes of the longest start of `s` that encodes to at most
    /// `max` bytes to `out`, and give that start.
    fn encode_start_into<'s>(self, s: &'s str, max: usize, out: &mut Vec<u8>) -> &'s str {
        let start = s.get(..max).unwrap_or(s);
        if self.0.is_ascii_compatible() && start.is_ascii() {
            out.extend_from_slice(start.as_bytes());
            return start;
        }
        let base = out.len();
        let mut encoder = self.0.new_encoder();
        let len = encoder.max_buffer_length_from_utf8_without_replacement(s.len());
        out.resize(base.saturating_add(len.map_or(max, |len| len.min(max))), 0);
        let mut written = base;
        let mut read = 0_usize;
        let full = loop {
            let rest = out.get_mut(written..).unwrap_or_default();
            let input = s.get(read..).unwrap_or_default();
            let (result, r, w) = encoder.encode_from_utf8_without_replacement(input, rest, false);
            read = read.saturating_add(r);
            written = written.saturating_add(w);
            match (result, out.get_mut(written)) {
                (encoding_rs::EncoderResult::Unmappable(_), Some(byte)) => {
                    *byte = FALLBACK_BYTE;
                    written = written.saturating_add(1);
                }
                (encoding_rs::EncoderResult::Unmappable(c), None) => {
                    read = read.saturating_sub(c.len_utf8());
                    break false;
                }
                (result, _) => break result == encoding_rs::EncoderResult::OutputFull,
            }
        };
        out.truncate(written);
        let mut pending = false;
        if full {
            // The encoder asks for room for its longest character, but a shorter one can fit.
            for c in s.get(read..).unwrap_or_default().chars() {
                let was_pending = encoder.has_pending_state();
                let mut buf = [0; 16];
                let (result, _, w) = encoder.encode_from_utf8_without_replacement(
                    c.encode_utf8(&mut [0; 4]),
                    &mut buf,
                    false,
                );
                let fallback = matches!(result, encoding_rs::EncoderResult::Unmappable(_));
                let len = w.saturating_add(usize::from(fallback));
                if out.len().saturating_sub(base).saturating_add(len) > max {
                    // The encoder state now includes a character that is not in `out`.
                    pending = was_pending;
                    break;
                }
                out.extend_from_slice(buf.get(..w).unwrap_or_default());
                if fallback {
                    out.push(FALLBACK_BYTE);
                }
                read = read.saturating_add(c.len_utf8());
            }
        }
        let mut start = s.get(..read).unwrap_or_default();
        // A stateful encoding needs an end sequence after a character in a non-ASCII state.
        if pending || encoder.has_pending_state() {
            out.truncate(base);
            self.encode_into(start, out);
            while out.len().saturating_sub(base) > max {
                let end = start.char_indices().next_back().map_or(0, |(i, _)| i);
                start = start.get(..end).unwrap_or_default();
                out.truncate(base);
                self.encode_into(start, out);
            }
        }
        start
    }
}

/// `s` with each CRLF or LF as `\r`, the Hotline line separator.
pub fn to_wire_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some((line, tail)) = rest.split_once('\n') {
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
        out.push('\r');
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// `s` with each `\r` as `\n`.
pub fn from_wire_lines(s: &str) -> String {
    s.replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    #[test]
    fn to_wire_lines_ends_each_line_with_cr() {
        assert_eq!(to_wire_lines("a\r\nb\nc\rd"), "a\rb\rc\rd");
    }

    #[test]
    fn to_wire_lines_keeps_a_cr_before_a_crlf() {
        assert_eq!(to_wire_lines("a\r\r\n"), "a\r\r");
        assert_eq!(to_wire_lines("\n\n"), "\r\r");
    }

    #[test]
    fn from_wire_lines_ends_each_line_with_lf() {
        assert_eq!(from_wire_lines("a\rb"), "a\nb");
    }

    #[test]
    fn cut_keeps_whole_characters_within_the_encoded_limit() {
        assert_eq!(DEFAULT.cut("caf\u{e9}s", 4), "caf\u{e9}");
        assert_eq!(Encoding(encoding_rs::UTF_8).cut("caf\u{e9}s", 4), "caf");
        assert_eq!(DEFAULT.cut("short", 31), "short");
    }

    #[test]
    fn cut_counts_each_escape_of_a_stateful_encoding_once() {
        let jp = Encoding(encoding_rs::ISO_2022_JP);
        assert_eq!(
            jp.cut("\u{3042}\u{3044}\u{3046}\u{3048}", 12),
            "\u{3042}\u{3044}\u{3046}"
        );
    }

    #[test]
    fn cut_leaves_room_for_the_end_sequence_of_a_stateful_encoding() {
        let jp = Encoding(encoding_rs::ISO_2022_JP);
        assert_eq!(jp.cut("\u{3042}\u{3044}\u{3046}", 11), "\u{3042}\u{3044}");
        assert_eq!(jp.cut("\u{3042}", 7), "");
    }

    #[test]
    fn cut_gives_the_longest_start_that_fits() {
        let samples = [
            "",
            "caf\u{e9}s",
            "a\u{1f389}b",
            "\u{3042}\u{3044}\u{3046}",
            "ab\u{3042}c\u{3044}\u{1f389}d\u{3046}e",
        ];
        let encodings = [
            encoding_rs::MACINTOSH,
            encoding_rs::SHIFT_JIS,
            encoding_rs::ISO_2022_JP,
            encoding_rs::UTF_8,
        ];
        for encoding in encodings.map(Encoding) {
            for s in samples {
                for max in 0..32 {
                    let c = encoding.cut(s, max);
                    assert!(s.starts_with(c));
                    assert!(encoding.encode(c).len() <= max);
                    assert_eq!(encoding.encode_truncated(s, max), encoding.encode(c));
                    let rest = s.get(c.len()..).unwrap_or_default();
                    if let Some(next) = rest.chars().next() {
                        assert!(encoding.encode(&format!("{c}{next}")).len() > max);
                    }
                }
            }
        }
    }

    #[test]
    fn from_label_reads_a_known_label() {
        assert_eq!(Encoding::from_label("macintosh"), Ok(DEFAULT));
        assert_eq!(
            Encoding::from_label("UTF-8"),
            Ok(Encoding(encoding_rs::UTF_8))
        );
        assert_eq!(
            Encoding::from_label("shift_jis"),
            Ok(Encoding(encoding_rs::SHIFT_JIS))
        );
    }

    #[test]
    fn from_label_rejects_an_unknown_label_and_utf16() {
        assert!(Encoding::from_label("klingon").is_err());
        assert!(Encoding::from_label("utf-16le").is_err());
        assert!(Encoding::from_label("replacement").is_err());
    }

    #[test]
    fn default_is_mac_os_roman() {
        assert_eq!(DEFAULT.0.name(), "macintosh");
    }

    #[test]
    fn for_label_accepts_macintosh_case_insensitively() {
        assert_eq!(
            encoding_rs::Encoding::for_label(b"MACINTOSH"),
            Some(DEFAULT.0)
        );
        assert_eq!(
            encoding_rs::Encoding::for_label(b"macintosh"),
            Some(DEFAULT.0)
        );
    }

    #[test]
    fn for_label_accepts_the_other_three_requested_labels() -> anyhow::Result<()> {
        assert_eq!(
            encoding_rs::Encoding::for_label(b"utf-8")
                .context("no encoding has this label")?
                .name(),
            "UTF-8"
        );
        assert_eq!(
            encoding_rs::Encoding::for_label(b"shift-jis")
                .context("no encoding has this label")?
                .name(),
            "Shift_JIS"
        );
        // WHATWG maps both labels to windows-1252, not strict ISO 8859-1.
        assert_eq!(
            encoding_rs::Encoding::for_label(b"iso-8859-1")
                .context("no encoding has this label")?
                .name(),
            "windows-1252"
        );
        assert_eq!(
            encoding_rs::Encoding::for_label(b"latin1")
                .context("no encoding has this label")?
                .name(),
            "windows-1252"
        );
        Ok(())
    }

    #[test]
    fn for_label_rejects_an_unrecognized_label() {
        assert_eq!(encoding_rs::Encoding::for_label(b"bogus-encoding"), None);
    }

    #[test]
    fn mac_os_roman_round_trips_ascii_and_high_bytes() {
        assert_eq!(DEFAULT.decode(b"RustHL 123!"), "RustHL 123!");
        assert_eq!(DEFAULT.encode("RustHL 123!"), b"RustHL 123!");
        // e-acute (0x8E) has a Mac OS Roman encoding, so it round-trips exactly.
        let bytes = DEFAULT.encode("h\u{e9}llo");
        assert_eq!(bytes, vec![b'h', 0x8E, b'l', b'l', b'o']);
        assert_eq!(DEFAULT.decode(&bytes), "h\u{e9}llo");
    }

    #[test]
    fn mac_os_roman_falls_back_to_question_mark_for_an_unmappable_codepoint() {
        assert_eq!(DEFAULT.encode("hi \u{1f389}"), b"hi ?");
    }

    #[test]
    fn shift_jis_round_trips_japanese_text() -> anyhow::Result<()> {
        let sjis = Encoding::from_label("shift-jis").map_err(anyhow::Error::msg)?;
        let bytes = sjis.encode("\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}"); // "こんにちは"
        assert_eq!(
            sjis.decode(&bytes),
            "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}"
        );
        Ok(())
    }

    #[test]
    fn shift_jis_falls_back_to_question_mark_for_an_unmappable_codepoint() -> anyhow::Result<()> {
        let sjis = Encoding::from_label("shift-jis").map_err(anyhow::Error::msg)?;
        assert_eq!(sjis.encode("hi \u{1f389}"), b"hi ?");
        Ok(())
    }

    #[test]
    fn latin1_round_trips_its_accented_range() -> anyhow::Result<()> {
        let latin1 = Encoding::from_label("latin1").map_err(anyhow::Error::msg)?;
        let bytes = latin1.encode("caf\u{e9}");
        assert_eq!(latin1.decode(&bytes), "caf\u{e9}");
        Ok(())
    }

    #[test]
    fn an_escape_based_encoding_round_trips_without_hanging() -> anyhow::Result<()> {
        // ISO-2022-JP's escapes can make output longer than the input byte count.
        let jp = Encoding::from_label("iso-2022-jp").map_err(anyhow::Error::msg)?;
        let s = "hi \u{3053}\u{3093}\u{306b}\u{3061}\u{306f} bye";
        let bytes = jp.encode(s);
        assert_eq!(jp.decode(&bytes), s);
        Ok(())
    }

    #[test]
    fn utf8_round_trips_anything_including_emoji() -> anyhow::Result<()> {
        let utf8 = Encoding::from_label("utf-8").map_err(anyhow::Error::msg)?;
        let s = "hi \u{1f389}";
        assert_eq!(utf8.encode(s), s.as_bytes());
        assert_eq!(utf8.decode(s.as_bytes()), s);
        Ok(())
    }

    #[test]
    fn encoded_len_counts_the_bytes_that_encode_gives() -> anyhow::Result<()> {
        let sjis = Encoding::from_label("shift-jis").map_err(anyhow::Error::msg)?;
        let jp = Encoding(encoding_rs::ISO_2022_JP);
        let long = "caf\u{e9} \u{3042}\u{1f389} ".repeat(40);
        for encoding in [DEFAULT, sjis, jp, Encoding(encoding_rs::UTF_8)] {
            for s in ["", "caf\u{e9}", "a\u{1f389}b", long.as_str()] {
                assert_eq!(encoding.encoded_len(s), encoding.encode(s).len());
            }
        }
        Ok(())
    }

    #[test]
    fn ascii_text_encodes_as_encoding_rs_encodes_it() {
        let ascii: String = (0..=0x7F_u8).map(char::from).collect();
        for encoding in [
            encoding_rs::MACINTOSH,
            encoding_rs::SHIFT_JIS,
            encoding_rs::EUC_JP,
            encoding_rs::EUC_KR,
            encoding_rs::BIG5,
            encoding_rs::GB18030,
            encoding_rs::WINDOWS_1252,
            encoding_rs::KOI8_R,
            encoding_rs::UTF_8,
        ]
        .map(Encoding)
        {
            let (expected, ..) = encoding.0.encode(&ascii);
            assert_eq!(encoding.encode(&ascii), *expected);
            assert_eq!(encoding.encoded_len(&ascii), expected.len());
            assert_eq!(encoding.encode_truncated(&ascii, 100), expected[..100]);
        }
        assert!(!Encoding(encoding_rs::ISO_2022_JP).is_verbatim("a"));
    }

    #[test]
    fn utf8_text_encodes_as_it_is() {
        let utf8 = Encoding(encoding_rs::UTF_8);
        let s = "caf\u{e9} \u{1f389}";
        assert_eq!(utf8.encode(s), s.as_bytes());
        assert_eq!(utf8.encoded_len(s), s.len());
        assert_eq!(utf8.cut(s, 8), "caf\u{e9} ");
        assert_eq!(utf8.cut(s, s.len()), s);
    }

    #[test]
    fn encode_truncated_cuts_before_a_wide_character_past_the_limit() {
        assert_eq!(DEFAULT.encode_truncated("cafe\u{e9}", 4), b"cafe");
        assert_eq!(DEFAULT.encode_truncated("cafe\u{e9}", 5), b"cafe\x8e");
    }

    #[test]
    fn encode_truncated_keeps_text_that_fits() {
        assert_eq!(DEFAULT.encode_truncated("caf\u{e9}", 10), b"caf\x8e");
    }

    #[test]
    fn encode_truncated_cuts_at_a_whole_utf8_character() -> anyhow::Result<()> {
        let utf8 = Encoding::from_label("utf-8").map_err(anyhow::Error::msg)?;
        assert_eq!(utf8.encode_truncated("a\u{e9}", 2), b"a");
        assert_eq!(utf8.encode_truncated("a\u{e9}", 3), "a\u{e9}".as_bytes());
        Ok(())
    }

    #[test]
    fn encode_truncated_cuts_at_a_whole_shift_jis_character() -> anyhow::Result<()> {
        let sjis = Encoding::from_label("shift-jis").map_err(anyhow::Error::msg)?;
        let bytes = sjis.encode_truncated("\u{3042}\u{3044}", 3);
        assert_eq!(sjis.decode(&bytes), "\u{3042}");
        Ok(())
    }

    #[test]
    fn encode_truncated_falls_back_for_an_unmappable_codepoint() {
        assert_eq!(DEFAULT.encode_truncated("a\u{1f389}b", 2), b"a?");
    }

    #[test]
    fn encode_truncated_keeps_a_fallback_byte_that_fits_in_shift_jis() {
        let sjis = Encoding(encoding_rs::SHIFT_JIS);
        assert_eq!(sjis.encode_truncated("caf\u{e9}s", 4), b"caf?");
    }

    #[test]
    fn encode_truncated_into_counts_only_the_bytes_it_appends() {
        let mut out = vec![1, 2, 3];
        DEFAULT.encode_truncated_into("abcdef", 4, &mut out);
        assert_eq!(out, b"\x01\x02\x03abcd");
    }

    #[test]
    fn encode_truncated_into_ends_iso_2022_jp_in_ascii_after_the_bytes_in_out() {
        let jp = Encoding(encoding_rs::ISO_2022_JP);
        let mut out = vec![7];
        jp.encode_truncated_into("\u{3042}\u{3044}\u{3046}", 11, &mut out);
        assert_eq!(out, [&[7][..], &jp.encode("\u{3042}\u{3044}")].concat());
    }

    #[test]
    fn encode_truncated_ends_iso_2022_jp_in_ascii() {
        let jp = Encoding(encoding_rs::ISO_2022_JP);
        let bytes = jp.encode_truncated("\u{3042}\u{3044}\u{3046}", 11);
        assert_eq!(bytes, jp.encode("\u{3042}\u{3044}"));
    }
}
