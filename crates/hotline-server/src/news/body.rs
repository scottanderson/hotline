//! Article bodies: a text flavor is UTF-8 in storage and the connection's
//! encoding on the wire.

use hotline_proto::text_encoding::Encoding;

/// Whether `mime_type` names a text flavor.
fn is_text(mime_type: &str) -> bool {
    mime_type.starts_with("text/")
}

/// A body from the wire, as stored.
pub(crate) fn body_from_wire(mime_type: &str, data: Vec<u8>, encoding: Encoding) -> Box<[u8]> {
    if is_text(mime_type) {
        encoding.decode(&data).into_bytes().into()
    } else {
        data.into()
    }
}

/// A stored body, as sent on the wire.
pub(crate) fn body_to_wire(mime_type: &str, data: &[u8], encoding: Encoding) -> Vec<u8> {
    if is_text(mime_type) {
        encoding.encode(&String::from_utf8_lossy(data))
    } else {
        data.to_vec()
    }
}

/// The length of [`body_to_wire`]'s output.
pub(crate) fn body_wire_len(mime_type: &str, data: &[u8], encoding: Encoding) -> usize {
    if is_text(mime_type) {
        encoding.encoded_len(&String::from_utf8_lossy(data))
    } else {
        data.len()
    }
}

#[cfg(test)]
mod tests {
    use hotline_proto::text_encoding;

    use super::*;

    #[test]
    fn body_from_wire_stores_text_as_utf8() {
        let stored = body_from_wire("text/plain", b"caf\x8e".to_vec(), text_encoding::DEFAULT);
        assert_eq!(&*stored, "caf\u{e9}".as_bytes());
    }

    #[test]
    fn body_from_wire_keeps_other_flavors_as_bytes() {
        let stored = body_from_wire("image/gif", b"\x8e".to_vec(), text_encoding::DEFAULT);
        assert_eq!(&*stored, b"\x8e");
    }

    #[test]
    fn body_to_wire_encodes_text_in_the_connection_encoding() {
        let wire = body_to_wire("text/plain", "caf\u{e9}".as_bytes(), text_encoding::DEFAULT);
        assert_eq!(wire, b"caf\x8e");
    }

    #[test]
    fn body_wire_len_counts_the_body_on_the_wire() {
        let encoding = text_encoding::DEFAULT;
        for (mime_type, data) in [
            ("text/plain", "caf\u{e9}".as_bytes()),
            ("text/plain", b"\xff".as_slice()),
            ("image/gif", b"\x8e\x8e".as_slice()),
        ] {
            let wire = body_to_wire(mime_type, data, encoding);
            assert_eq!(body_wire_len(mime_type, data, encoding), wire.len());
        }
    }
}
