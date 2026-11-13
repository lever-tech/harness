//! HTTP/1.1 response framing: the head, then a body sized by its length, by
//! chunks, or by the end of the connection. Every line and count is bounded.
use lh_core::error::{Error, Result};
use std::io::{self, BufRead, Read};

const HEAD_LIMIT: u64 = 64 * 1024;
const LINE_LIMIT: u64 = 4096;
const HEADER_LIMIT: usize = 64;

pub(super) struct Head {
    pub(super) status: u16,
    /// The minor version: `HTTP/1.0` or `HTTP/1.1`.
    version: u8,
    pub(super) headers: Vec<(String, Vec<u8>)>,
}
impl Head {
    /// The final head. Interim `1xx` replies are skipped, within the same
    /// byte bound as the head, so a stream of them cannot stall a request; a
    /// protocol switch is a failure.
    pub(super) fn read(reader: &mut impl BufRead) -> Result<Self> {
        let mut left = HEAD_LIMIT;
        loop {
            let head = Self::one(reader, &mut left)?;
            match head.status {
                101 => return Err(failed()),
                100..=199 => {}
                _ => return Ok(head),
            }
        }
    }
    /// Lines up to the empty one, within `left` bytes, parsed by httparse.
    /// Names are lowercased; a value must hold no control byte but tab.
    fn one(reader: &mut impl BufRead, left: &mut u64) -> Result<Self> {
        let mut bytes = Vec::new();
        loop {
            let line = raw(reader, left)?;
            bytes.extend_from_slice(&line);
            if matches!(line.as_slice(), b"\n" | b"\r\n") {
                break;
            }
        }
        let mut headers = [httparse::EMPTY_HEADER; HEADER_LIMIT];
        let mut response = httparse::Response::new(&mut headers);
        if response.parse(&bytes) != Ok(httparse::Status::Complete(bytes.len())) {
            return Err(failed());
        }
        let status = response
            .code
            .filter(|&code| code >= 100)
            .ok_or_else(failed)?;
        let version = response.version.ok_or_else(failed)?;
        let headers = (response.headers.iter())
            .map(|header| {
                let value = header.value.trim_ascii();
                (!controls(value)).then(|| (header.name.to_ascii_lowercase(), value.to_vec()))
            })
            .collect::<Option<_>>()
            .ok_or_else(failed)?;
        Ok(Self {
            status,
            version,
            headers,
        })
    }
    /// Whether the connection may carry another request: HTTP/1.1 that did
    /// not say `connection: close`.
    pub(super) fn keep_alive(&self) -> bool {
        let close = self.values("connection").any(|value| {
            (value.split(|&b| b == b','))
                .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"close"))
        });
        self.version == 1 && !close
    }
    fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        (self.headers.iter())
            .filter(move |(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
    }
    /// `retry-after` in seconds; the date form is ignored. A number too large
    /// for a u64 saturates: it is still a long wait.
    pub(super) fn retry_after(&self) -> Option<u64> {
        let digits = self.values("retry-after").next()?;
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let text = std::str::from_utf8(digits).ok()?;
        Some(text.parse().unwrap_or(u64::MAX))
    }
    /// False when `content-type` names something other than an event
    /// stream, such as a JSON error or a portal's HTML page.
    pub(super) fn event_stream(&self) -> bool {
        self.values("content-type").next().is_none_or(|value| {
            let value = String::from_utf8_lossy(value).to_ascii_lowercase();
            value.trim_start().starts_with("text/event-stream")
        })
    }
    pub(super) fn content_type(&self) -> Option<String> {
        let mut values = self.values("content-type");
        let first = std::str::from_utf8(values.next()?).ok()?;
        if values.next().is_some() {
            return None;
        }
        Some(first.split(';').next()?.trim().to_ascii_lowercase())
    }
    pub(super) fn www_authenticate(&self) -> Vec<String> {
        self.values("www-authenticate")
            .filter_map(|v| std::str::from_utf8(v).ok().map(str::to_owned))
            .collect()
    }
    /// Private routing state for an external MCP adapter: one nonempty,
    /// visible-ASCII value within the line budget. Reject even identical
    /// duplicates; never include the value in an error.
    pub(super) fn mcp_session_id(&self) -> Result<Option<String>> {
        let mut values = self.values("mcp-session-id");
        let Some(value) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some()
            || value.is_empty()
            || value.len() > LINE_LIMIT as usize
            || !value.iter().all(u8::is_ascii_graphic)
        {
            return Err(Error::new("InvalidResponse"));
        }
        Ok(Some(String::from_utf8_lossy(value).into_owned()))
    }
    /// `request-id`, the provider's name for the request, if it is a plain
    /// token of at most 128 bytes.
    pub(super) fn request_id(&self) -> Option<String> {
        let value = self
            .values("request-id")
            .chain(self.values("x-request-id"))
            .next()?;
        let plain = |b: &u8| b.is_ascii_alphanumeric() || b"-_.:".contains(b);
        let valid = !value.is_empty() && value.len() <= 128 && value.iter().all(plain);
        valid.then(|| String::from_utf8_lossy(value).into_owned())
    }
    /// Private routing state, echoed only by the ChatGPT caller. Ignore
    /// ambiguous duplicates, empty/non-ASCII values and anything over one
    /// line's byte budget; never put an invalid value in an error.
    pub(super) fn codex_turn_state(&self) -> Option<String> {
        let mut values = self.values("x-codex-turn-state");
        let value = values.next()?;
        let text = |b: &u8| *b == b'\t' || (b' '..=b'~').contains(b);
        let valid = values.next().is_none()
            && !value.is_empty()
            && value.len() <= LINE_LIMIT as usize
            && value.iter().all(text);
        valid.then(|| String::from_utf8_lossy(value).into_owned())
    }
    /// How the body ends. Conflicting or unknown framing is a failure.
    pub(super) fn framing(&self) -> Result<Framing> {
        let lengths: Vec<_> = self.values("content-length").collect();
        let codings: Vec<_> = self.values("transfer-encoding").collect();
        if matches!(self.status, 204 | 304) {
            return Ok(Framing::Length(0));
        }
        match (lengths.as_slice(), codings.as_slice()) {
            ([], []) => Ok(Framing::Close),
            ([], [coding]) if coding.trim_ascii().eq_ignore_ascii_case(b"chunked") => {
                Ok(Framing::Chunked(Chunks::Size))
            }
            ([first, rest @ ..], []) if rest.iter().all(|v| v == first) => Ok(Framing::Length(
                number(first.trim_ascii(), 10).ok_or_else(failed)?,
            )),
            _ => Err(failed()),
        }
    }
}

pub(super) enum Framing {
    Length(u64),
    Chunked(Chunks),
    Close,
}
pub(super) enum Chunks {
    Size,
    Data(u64),
    Done,
}

/// The body of a response, without its framing.
pub(super) struct Body<R> {
    pub(super) reader: R,
    pub(super) framing: Framing,
}
impl<R> Body<R> {
    /// Whether a framed body was read to its end, so the next bytes on the
    /// connection belong to the next response.
    pub(super) fn done(&self) -> bool {
        matches!(
            self.framing,
            Framing::Length(0) | Framing::Chunked(Chunks::Done)
        )
    }
}
impl<R: BufRead> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.framing {
            Framing::Close => self.reader.read(buf),
            Framing::Length(0) => Ok(0),
            Framing::Length(left) => part(&mut self.reader, buf, left),
            Framing::Chunked(chunks) => loop {
                match chunks {
                    Chunks::Done => return Ok(0),
                    Chunks::Size => {
                        let text = line(&mut self.reader, &mut { LINE_LIMIT })?;
                        let size = text.split(|&b| b == b';').next().unwrap_or_default();
                        let size = number(size.trim_ascii(), 16).ok_or_else(failed)?;
                        if size == 0 {
                            // Trailers are read and dropped.
                            for _ in 0..64 {
                                if line(&mut self.reader, &mut { LINE_LIMIT })?.is_empty() {
                                    *chunks = Chunks::Done;
                                    return Ok(0);
                                }
                            }
                            return Err(failed().into());
                        }
                        *chunks = Chunks::Data(size);
                    }
                    Chunks::Data(0) => {
                        if !line(&mut self.reader, &mut { LINE_LIMIT })?.is_empty() {
                            return Err(failed().into());
                        }
                        *chunks = Chunks::Size;
                    }
                    Chunks::Data(left) => return part(&mut self.reader, buf, left),
                }
            },
        }
    }
}
/// Up to `left` bytes; the connection ending first is a truncated body.
fn part(reader: &mut impl Read, buf: &mut [u8], left: &mut u64) -> io::Result<usize> {
    let room = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
    let count = reader.read(&mut buf[..room])?;
    if count == 0 {
        return Err(failed().into());
    }
    *left -= count as u64;
    Ok(count)
}
pub(super) fn token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}
fn controls(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| b.is_ascii_control() && b != b'\t')
}
/// One line with its end, which must come within `left` bytes.
fn raw(reader: &mut impl BufRead, left: &mut u64) -> io::Result<Vec<u8>> {
    let bytes = crate::file::line(reader, *left as usize)?;
    *left -= bytes.len() as u64;
    match bytes.ends_with(b"\n") {
        true => Ok(bytes),
        false => Err(failed().into()),
    }
}
/// One line without its end, which must come within `left` bytes.
fn line(reader: &mut impl BufRead, left: &mut u64) -> io::Result<Vec<u8>> {
    let bytes = raw(reader, left)?;
    let text = &bytes[..bytes.len() - 1];
    Ok(text.strip_suffix(b"\r").unwrap_or(text).to_vec())
}
/// Digits in `radix`, at most 16 of them.
fn number(digits: &[u8], radix: u32) -> Option<u64> {
    if digits.is_empty() || digits.len() > 16 || !digits.iter().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(digits).ok()?, radix).ok()
}
fn failed() -> Error {
    Error::new("TransportFailed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::{Pieces, Rng, fuzz};
    use std::io::BufReader;

    fn body(framing: Framing, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut body = Body {
            reader: bytes,
            framing,
        };
        body.read_to_end(&mut out)?;
        Ok(out)
    }
    fn parse(text: &str) -> Result<Head> {
        Head::read(&mut text.as_bytes())
    }

    #[test]
    fn heads_skip_interim_replies_and_pick_one_framing() {
        let head =
            parse("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n")
                .unwrap();
        assert_eq!(head.status, 200);
        assert!(matches!(head.framing().unwrap(), Framing::Length(3)));
        for (text, framing) in [
            ("HTTP/1.1 200 OK\r\n\r\n", "close"),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n",
                "chunked",
            ),
            (
                "HTTP/1.1 204 No Content\r\nContent-Length: 9\r\n\r\n",
                "empty",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n",
                "two",
            ),
        ] {
            let found = match parse(text).unwrap().framing().unwrap() {
                Framing::Close => "close",
                Framing::Chunked(_) => "chunked",
                Framing::Length(0) => "empty",
                Framing::Length(2) => "two",
                Framing::Length(_) => "other",
            };
            assert_eq!(found, framing, "{text}");
        }
        for text in [
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 0x1\r\n\r\n",
        ] {
            assert!(parse(text).unwrap().framing().is_err(), "{text}");
        }
        for text in [
            "HTTP/1.1 101 Switching\r\n\r\n",
            "HTTP/1.1 200 OK\r\n",
            "HTTP/1.1 OK\r\n\r\n",
            "garbage\r\n\r\n",
        ] {
            assert_eq!(parse(text).err(), Some(failed()), "{text}");
        }
        let long = format!("HTTP/1.1 200 OK\r\nx: {}\r\n\r\n", "a".repeat(70_000));
        assert_eq!(parse(&long).err(), Some(failed()));
        // Interim replies share the head's bound: a flood of them fails.
        let flood = "HTTP/1.1 100 Continue\r\n\r\n".repeat(3000) + "HTTP/1.1 200 OK\r\n\r\n";
        assert_eq!(parse(&flood).err(), Some(failed()));
    }

    #[test]
    fn heads_hold_tokens_and_plain_values_within_limits() {
        let head = parse("HTTP/1.0 404\nX-Id:  a\tb \nx-id:c\n\n").unwrap();
        assert_eq!(head.status, 404);
        assert_eq!(
            head.headers,
            [
                ("x-id".into(), b"a\tb".to_vec()),
                ("x-id".into(), b"c".to_vec())
            ]
        );
        for text in [
            "HTTP/2 200 OK\r\n\r\n",
            "HTTP/1.1 099 Low\r\n\r\n",
            "HTTP/1.1 2000 OK\r\n\r\n",
            "HTTP/1.1 200 O\x01K\r\n\r\n",
            "HTTP/1.1 200 OK\r\nno colon\r\n\r\n",
            "HTTP/1.1 200 OK\r\nbad name: x\r\n\r\n",
            "HTTP/1.1 200 OK\r\n: empty\r\n\r\n",
            "HTTP/1.1 200 OK\r\nx: a\rb\r\n\r\n",
            "HTTP/1.1 200 OK\r\nx: a\r\n folded\r\n\r\n",
        ] {
            assert_eq!(parse(text).err(), Some(failed()), "{text:?}");
        }
        for (text, keep) in [
            ("HTTP/1.1 200 OK\r\n\r\n", true),
            ("HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\r\n", true),
            (
                "HTTP/1.1 200 OK\r\nConnection: Upgrade, Close\r\n\r\n",
                false,
            ),
            ("HTTP/1.0 200 OK\r\n\r\n", false),
        ] {
            assert_eq!(parse(text).unwrap().keep_alive(), keep, "{text}");
        }
        let many = |count| format!("HTTP/1.1 200 OK\r\n{}\r\n", "x: y\r\n".repeat(count));
        assert_eq!(parse(&many(64)).unwrap().headers.len(), 64);
        assert_eq!(parse(&many(65)).err(), Some(failed()));
    }

    #[test]
    fn a_wait_a_stream_type_and_a_plain_request_id_are_read() {
        let head = |line: &str| parse(&format!("HTTP/1.1 429 Slow\r\n{line}\r\n\r\n")).unwrap();
        assert_eq!(head("Retry-After: 30").retry_after(), Some(30));
        assert_eq!(head("retry-after: 0").retry_after(), Some(0));
        let huge = "Retry-After: 99999999999999999999999";
        assert_eq!(head(huge).retry_after(), Some(u64::MAX));
        for value in ["-1", "1.5", "0x1", "", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            let line = format!("retry-after: {value}");
            assert_eq!(head(&line).retry_after(), None, "{value}");
        }
        assert!(head("Content-Type: Text/Event-Stream; charset=utf-8").event_stream());
        assert!(
            head("x: y").event_stream(),
            "no content-type may still stream"
        );
        assert!(!head("Content-Type: application/json").event_stream());
        let id = head("Request-Id: req_011CX-a.b:c").request_id();
        assert_eq!(id.as_deref(), Some("req_011CX-a.b:c"));
        let long = format!("request-id: {}", "a".repeat(129));
        for line in ["request-id: a b", "request-id: a/b", &long] {
            assert_eq!(head(line).request_id(), None, "{line}");
        }
        assert_eq!(head("x: y").request_id(), None);
    }

    #[test]
    fn codex_state_is_one_bounded_forwardable_value_from_the_final_head() {
        let head = |lines: &str| parse(&format!("HTTP/1.1 200 OK\r\n{lines}\r\n\r\n")).unwrap();
        let value = "opaque+/= ;,\tstate";
        assert_eq!(
            head(&format!("X-Codex-Turn-State: {value}"))
                .codex_turn_state()
                .as_deref(),
            Some(value)
        );
        let maximum = "s".repeat(LINE_LIMIT as usize);
        assert_eq!(
            head(&format!("x-codex-turn-state: {maximum}")).codex_turn_state(),
            Some(maximum)
        );
        for lines in [
            "x: y".into(),
            "x-codex-turn-state: \t ".into(),
            "x-codex-turn-state: non-ASCII-\u{e9}".into(),
            format!(
                "x-codex-turn-state: {}",
                "s".repeat(LINE_LIMIT as usize + 1)
            ),
            "x-codex-turn-state: first\r\nX-Codex-Turn-State: second".into(),
            "x-codex-turn-state: same\r\nx-codex-turn-state: same".into(),
        ] {
            assert_eq!(head(&lines).codex_turn_state(), None);
        }
        let final_head = parse(
            "HTTP/1.1 100 Continue\r\nx-codex-turn-state: interim\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
        )
        .unwrap();
        assert_eq!(final_head.codex_turn_state(), None);
        let error = parse("HTTP/1.1 200 OK\r\nx-codex-turn-state: private\u{1}value\r\n\r\n")
            .err()
            .unwrap();
        assert_eq!(error, failed());
        assert!(!error.to_string().contains("private"));
    }

    #[test]
    fn bodies_end_where_their_framing_says() {
        assert_eq!(body(Framing::Length(3), b"abcdef").unwrap(), b"abc");
        assert_eq!(body(Framing::Close, b"abcdef").unwrap(), b"abcdef");
        let chunked = b"3;x=y\r\nabc\r\n2\r\nde\r\n0\r\ntrailer: t\r\n\r\nafter";
        assert_eq!(
            body(Framing::Chunked(Chunks::Size), chunked).unwrap(),
            b"abcde"
        );
        for (framing, bytes) in [
            (Framing::Length(9), &b"short"[..]),
            (Framing::Chunked(Chunks::Size), b"5\r\nab"),
            (Framing::Chunked(Chunks::Size), b"2\r\nabX\r\n0\r\n\r\n"),
            (Framing::Chunked(Chunks::Size), b"z\r\n"),
            (Framing::Chunked(Chunks::Size), b"11111111111111111\r\n"),
            (Framing::Chunked(Chunks::Size), b"0\r\n"),
        ] {
            assert_eq!(body(framing, bytes).err(), Some(failed()));
        }
    }

    fn end(rng: &mut Rng) -> &'static [u8] {
        rng.pick(&[&b"\r\n"[..], b"\n"])
    }
    /// `content` in chunks of random size, with extensions and trailers.
    fn chunked(rng: &mut Rng, content: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        for chunk in rng.split(content, 40) {
            let size = format!("{:x}", chunk.len());
            let size = if rng.chance(50) {
                size.to_uppercase()
            } else {
                size
            };
            wire.extend(size.as_bytes());
            if rng.chance(20) {
                wire.extend(b";name=value");
            }
            wire.extend(end(rng));
            wire.extend(chunk);
            wire.extend(end(rng));
        }
        wire.extend(b"0");
        wire.extend(end(rng));
        for _ in 0..rng.below(3) {
            wire.extend(b"trailer: t");
            wire.extend(end(rng));
        }
        wire.extend(end(rng));
        wire
    }
    fn read(rng: &mut Rng, framing: Framing, wire: &[u8]) -> Result<Vec<u8>> {
        let width = *rng.pick(&[1, 3, 64, 8192]);
        let mut out = Vec::new();
        let mut body = Body {
            reader: BufReader::with_capacity(width, Pieces::new(wire, rng)),
            framing,
        };
        body.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn random_bodies_come_back_whole_or_fail_when_cut() {
        fuzz!(1000, |rng| {
            let content = rng.bytes(300);
            let (framing, mut wire) = match rng.below(3) {
                0 => (Framing::Length(content.len() as u64), content.clone()),
                1 => (Framing::Close, content.clone()),
                _ => (Framing::Chunked(Chunks::Size), chunked(rng, &content)),
            };
            let close = matches!(framing, Framing::Close);
            let cut = if rng.chance(50) {
                wire.len()
            } else {
                rng.below(wire.len() + 1)
            };
            let whole = cut == wire.len();
            wire.truncate(cut);
            if whole && !close {
                // A framed body ends where its framing says.
                wire.extend(b"HTTP/1.1 200 OK");
            }
            let got = read(rng, framing, &wire);
            match (close, whole) {
                (true, _) => assert_eq!(got.unwrap(), content[..cut]),
                (false, true) => assert_eq!(got.unwrap(), content),
                (false, false) => assert_eq!(got.err(), Some(failed())),
            }
        });
    }
    #[test]
    fn random_heads_are_read_back() {
        fuzz!(1000, |rng| {
            let mut wire = Vec::new();
            for _ in 0..rng.below(3) {
                wire.extend(b"HTTP/1.1 100 Continue");
                wire.extend(end(rng));
                wire.extend(end(rng));
            }
            let status = rng.range(200..=599) as u16;
            let reason = *rng.pick(&["", " OK", " Not\tFound", " "]);
            wire.extend(format!("HTTP/1.{} {status}{reason}", rng.below(2)).as_bytes());
            wire.extend(end(rng));
            let mut headers = Vec::new();
            for _ in 0..rng.below(6) {
                let name = *rng.pick(&["X-Id", "content-type", "Retry-After", "x"]);
                let value = *rng.pick(&["", "a", " a b ", "\t1\t", "é"]);
                wire.extend(format!("{name}:{value}").as_bytes());
                wire.extend(end(rng));
                headers.push((name.to_ascii_lowercase(), value.trim().as_bytes().to_vec()));
            }
            wire.extend(end(rng));
            let width = *rng.pick(&[1, 3, 64, 8192]);
            let mut reader = BufReader::with_capacity(width, Pieces::new(&wire, rng));
            let head = Head::read(&mut reader).unwrap();
            assert_eq!((head.status, head.headers), (status, headers));
        });
    }
    #[test]
    fn damaged_replies_fail_by_name_and_never_panic() {
        fuzz!(2000, |rng| {
            let content = rng.bytes(100);
            let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            wire.extend(chunked(rng, &content));
            let wire = rng.mutate(&wire);
            let mut reader = BufReader::with_capacity(64, Pieces::new(&wire, rng));
            let result = Head::read(&mut reader).and_then(|head| {
                let framing = head.framing()?;
                let mut out = Vec::new();
                Body { reader, framing }.read_to_end(&mut out)?;
                Ok(out)
            });
            if let Err(error) = result {
                assert_eq!(error, failed());
            }
        });
    }
}
