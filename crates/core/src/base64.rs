//! URL-safe base64 without padding (RFC 4648 section 5): random IDs, PKCE, and
//! login token claims and projection fragments. Standard base64 with padding
//! (section 4) for data URLs.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode(bytes: &[u8]) -> String {
    encode_with(bytes, ALPHABET, false)
}
/// Standard base64 with `+`, `/`, and padding.
pub fn standard(bytes: &[u8]) -> String {
    encode_with(bytes, STANDARD, true)
}
fn encode_with(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut group = 0u32;
        for (i, &byte) in chunk.iter().enumerate() {
            group |= u32::from(byte) << (16 - 8 * i);
        }
        for i in 0..=chunk.len() {
            out.push(char::from(
                alphabet[((group >> (18 - 6 * i)) & 63) as usize],
            ));
        }
        if pad {
            out.extend(std::iter::repeat_n('=', 3 - chunk.len()));
        }
    }
    out
}
/// The bytes of [`standard`]'s text, canonical padding and all: `None` for
/// what [`standard`] would not have written.
pub fn unstandard(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim_end_matches('=');

    if text.len() - trimmed.len() > 2 {
        return None;
    }
    let url = trimmed.replace('+', "-").replace('/', "_");
    let bytes = decode(&url)?;

    (standard(&bytes) == text).then_some(bytes)
}

/// `None` for padding, any other character, a cut group, or stray low bits.
pub fn decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    for chunk in text.as_bytes().chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut group = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let value = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'-' => 62,
                b'_' => 63,
                _ => return None,
            };
            group |= u32::from(value) << (18 - 6 * i);
        }
        let len = chunk.len() - 1;
        if group & (0xff_ffff >> (8 * len)) != 0 {
            return None;
        }
        out.extend_from_slice(&group.to_be_bytes()[1..=len]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_rfc_vectors_and_rejects_the_rest() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg"),
            (b"fooba", "Zm9vYmE"),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff], "-_8"),
        ] {
            assert_eq!(encode(bytes), text);
            assert_eq!(decode(text).as_deref(), Some(bytes), "{text}");
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&all)), Some(all));
        for text in ["Zg==", "Z", "Zm9vY", "Zh", "Zm9=", "+/8", "Zm 9v", "Zm9v\n"] {
            assert_eq!(decode(text), None, "{text}");
        }
    }
    #[test]
    fn ascii_range_boundaries_have_independent_fixed_decodings() {
        for (text, bytes) in [
            ("AAAA", [0x00, 0x00, 0x00]),
            ("ZZZZ", [0x65, 0x96, 0x59]),
            ("aaaa", [0x69, 0xa6, 0x9a]),
            ("zzzz", [0xcf, 0x3c, 0xf3]),
            ("0000", [0xd3, 0x4d, 0x34]),
            ("9999", [0xf7, 0xdf, 0x7d]),
            ("----", [0xfb, 0xef, 0xbe]),
            ("____", [0xff, 0xff, 0xff]),
        ] {
            assert_eq!(decode(text).as_deref(), Some(bytes.as_slice()), "{text}");
            assert_eq!(encode(&bytes), text);
        }
        for text in [
            "AB", "AAB", "_x", "__9", "A", "AA=", "AA+_", "AA/_", "é", "AA\0",
        ] {
            assert_eq!(decode(text), None, "{text:?}");
        }
    }
    #[test]
    fn unstandard_reads_what_standard_wrote_and_nothing_else() {
        for bytes in [&b""[..], b"f", b"fo", b"foo", b"\xfb\xff", &[0u8, 1, 2, 3]] {
            assert_eq!(unstandard(&standard(bytes)).as_deref(), Some(bytes));
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(unstandard(&standard(&all)), Some(all));
        for text in ["Zg", "Zg=", "Zg===", "Zg==\n", "Zm9v=", "_-8=", "Zg==Zg=="] {
            assert_eq!(unstandard(text), None, "{text:?}");
        }
    }

    #[test]
    fn standard_matches_rfc_vectors_with_padding() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff], "+/8="),
        ] {
            assert_eq!(standard(bytes), text);
        }
    }
}
