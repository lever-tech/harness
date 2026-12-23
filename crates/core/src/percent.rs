//! Percent-encoding, as a URL and a header write bytes.

/// `text` with its percent-encoded bytes undone, as UTF-8: `None` for an
/// escape that is cut, is not hex, or leaves no text.
pub fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;

    while at < bytes.len() {
        if bytes[at] != b'%' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }

        let escape = bytes.get(at + 1..at + 3)?;
        let digit = |byte: u8| (byte as char).to_digit(16);

        out.push((digit(escape[0])? * 16 + digit(escape[1])?) as u8);
        at += 3;
    }

    String::from_utf8(out).ok()
}
