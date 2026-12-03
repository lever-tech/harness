//! As much of HTTP/1.1 as a page, and a proxy in front of it, needs: a
//! request with a head and a counted body, and an answer with a counted
//! body or one that ends with its connection.
use std::{
    fmt,
    io::{self, BufRead, ErrorKind, Read, Write},
};

/// The most a request's head is, and its body: a prompt is the largest
/// thing a page sends, and an upload the largest file a prompt carries.
const HEAD_LIMIT: u64 = 16 * 1024;
pub(super) const BODY_LIMIT: usize = lh_session::protocol::UPLOAD_LIMIT;

pub(super) struct Request {
    pub(super) method: String,
    /// The path asked for, without what follows a `?`.
    pub(super) path: String,
    pub(super) body: Vec<u8>,
    /// A page of another site made the browser send it: see `foreign`.
    pub(super) foreign: bool,
    /// The session an upload is for, as `x-lh-session`.
    pub(super) session: Option<String>,
    /// The name an upload was given, percent-encoded, as `x-lh-name`.
    pub(super) name: Option<String>,
    /// The client's own number for the upload, as `x-lh-tag`.
    pub(super) tag: Option<String>,
    /// What the request says it reads, as `accept`: an app asks for JSON in
    /// as many words, where a browser's camera asks for a page.
    pub(super) accept: Option<String>,
    /// What the body is, as `content-type`: a change to the page's settings
    /// is one, and another site cannot send one without asking first.
    pub(super) content_type: Option<String>,
    /// What the request carries as a credential, as `authorization`: a
    /// paired app's `bearer id.secret`, and nothing for a browser.
    pub(super) authorization: Option<String>,
    /// What a browser keeps for this server, as `cookie`: the devices it has
    /// already paired, and nothing for a program.
    pub(super) cookie: Option<String>,
}

/// A request whose body is past [`BODY_LIMIT`]. None of it is read: the
/// connection is answered and closed, since the rest stays on it.
#[derive(Debug)]
pub(super) struct TooLong;

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("body is too long")
    }
}

impl std::error::Error for TooLong {}

/// Whether `error` is a body past [`BODY_LIMIT`].
pub(super) fn too_long(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<TooLong>())
}

/// Whether a request is one a page of another site had the browser make.
/// A browser sends such a request with whatever lets its person in (a
/// cookie, a network they are on), so being let in says nothing of who
/// asks. The browser's own word on where the request is from is taken
/// where it gives it; else the origin it names is the host it asks, or the
/// request is of another site. A program that names neither is no page.
fn foreign(site: Option<&str>, origin: Option<&str>, host: Option<&str>) -> bool {
    match (site, origin) {
        (Some(site), _) => !["same-origin", "none"].contains(&site),
        (None, Some(origin)) => origin.split_once("://").map(|(_, at)| at) != host,
        (None, None) => false,
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what.to_owned())
}

/// `text` with its percent-encoded bytes undone, as UTF-8: `None` for an
/// escape that is cut, is not hex, or leaves no text.
pub(super) fn percent(text: &str) -> Option<String> {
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

/// RFC 9110 §5.6.2 token character for HTTP field names.
fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// The next line of a head, without its end; `None` where the peer left.
fn line(reader: &mut impl BufRead, left: &mut u64) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let count = reader.take(*left).read_until(b'\n', &mut bytes)?;

    *left -= count as u64;
    if count == 0 {
        return Ok(None);
    }
    if bytes.pop() != Some(b'\n') {
        return Err(invalid("a head that is too long, or cut"));
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }

    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| invalid("a head that is not text"))
}

/// Reads the next request. `None` when the peer left between two.
pub(super) fn read(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut left = HEAD_LIMIT;

    let Some(first) = line(reader, &mut left)? else {
        return Ok(None);
    };
    let mut words = first.split(' ');
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return Err(invalid("no method and path"));
    };
    let path = target.split('?').next().unwrap_or(target);

    let mut length: Option<usize> = None;
    let (mut site, mut origin, mut host) = (None, None, None);
    let (mut upload_session, mut upload_name, mut upload_tag) = (None, None, None);
    let (mut accept, mut content_type, mut authorization) = (None, None, None);
    let mut cookie: Option<String> = None;

    loop {
        let header = line(reader, &mut left)?.ok_or_else(|| invalid("a head that is cut"))?;
        if header.is_empty() {
            break;
        }

        let (name, value) = header.split_once(':').ok_or_else(|| invalid("a header"))?;
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return Err(invalid("a header name"));
        }
        let (name, value) = (name.to_ascii_lowercase(), value.trim());

        match name.as_str() {
            "sec-fetch-site" => site = Some(value.to_owned()),
            "origin" => origin = Some(value.to_owned()),
            "host" => host = Some(value.to_owned()),
            "x-lh-session" => upload_session = Some(value.to_owned()),
            "x-lh-name" => upload_name = Some(value.to_owned()),
            "x-lh-tag" => upload_tag = Some(value.to_owned()),
            "accept" => accept = Some(value.to_owned()),
            "content-type" => content_type = Some(value.to_owned()),
            "authorization" => authorization = Some(value.to_owned()),
            // A browser may send its cookies in more than one head, and one
            // that is dropped would be a device that stops being paired.
            "cookie" => match cookie {
                Some(kept) => {
                    let mut joined = kept;

                    joined.push_str("; ");
                    joined.push_str(value);
                    cookie = Some(joined);
                }
                None => cookie = Some(value.to_owned()),
            },
            _ => {}
        }

        if name == "content-length" {
            if length.is_some() {
                return Err(invalid("duplicate content-length"));
            }
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid("a length"));
            }
            length = Some(value.parse().map_err(|_| invalid("a length"))?);
        }
        // A body that says its length piece by piece is not read: a page
        // sends none, and a proxy counts before it passes one on.
        if name == "transfer-encoding" {
            return Err(invalid("a body without a length"));
        }
    }

    let length = length.unwrap_or(0);
    if length > BODY_LIMIT {
        return Err(io::Error::new(ErrorKind::InvalidData, TooLong));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    Ok(Some(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        body,
        foreign: foreign(site.as_deref(), origin.as_deref(), host.as_deref()),
        session: upload_session,
        name: upload_name,
        tag: upload_tag,
        accept,
        content_type,
        authorization,
        cookie,
    }))
}

/// What every answer says of itself: it is never kept by a cache, never
/// guessed to be another kind, and an address in it tells no other site
/// where it came from.
const ALWAYS: &str = "cache-control: no-store\r\nx-content-type-options: nosniff\r\nreferrer-policy: no-referrer\r\n";

/// Answers with `body`, whole; the connection stays for the next request.
pub(super) fn answer(
    out: &mut impl Write,
    status: &str,
    kind: &str,
    body: &[u8],
) -> io::Result<()> {
    counted(out, status, kind, "", body)
}

/// Answers with `body` and headers of the answer's own, such as where a
/// browser goes next and the cookie that lets it in there.
pub(super) fn answer_with(
    out: &mut impl Write,
    status: &str,
    kind: &str,
    extra: &str,
    body: &[u8],
) -> io::Result<()> {
    counted(out, status, kind, extra, body)
}

/// Temporarily redirects to `location`, keeping the connection open.
pub(super) fn redirect(out: &mut impl Write, location: &str) -> io::Result<()> {
    let extra = format!("location: {location}\r\n");

    counted(
        out,
        "307 Temporary Redirect",
        "text/plain; charset=utf-8",
        &extra,
        b"",
    )
}

const BUSY: &[u8] = concat!(
    "HTTP/1.1 503 Service Unavailable\r\n",
    "content-type: text/plain; charset=utf-8\r\n",
    "content-length: 20\r\n",
    "cache-control: no-store\r\n",
    "x-content-type-options: nosniff\r\n",
    "referrer-policy: no-referrer\r\n",
    "connection: close\r\n",
    "\r\n",
    "too many connections",
)
.as_bytes();

/// Turns a peer away when there is no room for another connection, in one write.
pub(super) fn busy(out: &mut impl Write) -> io::Result<()> {
    out.write_all(BUSY)?;
    out.flush()
}

/// The bundled content can load only this origin's scripts, styles, fonts
/// and connections. It cannot run inline JavaScript or be embedded by a
/// page.
pub(super) fn asset(out: &mut impl Write, kind: &str, body: &[u8]) -> io::Result<()> {
    let policy = concat!(
        "content-security-policy: default-src 'none'; ",
        "img-src data:; ",
        "font-src 'self'; ",
        "script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; ",
        "connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n",
    );

    counted(out, "200 OK", kind, policy, body)
}

fn counted(
    out: &mut impl Write,
    status: &str,
    kind: &str,
    extra: &str,
    body: &[u8],
) -> io::Result<()> {
    head_written(out, status, kind, extra, body.len())?;
    out.write_all(body)?;
    out.flush()
}

/// Writes one answer's head: its status, what it is, how long its body is,
/// and what every answer of this server says of itself. The length is the
/// body's own, which a `HEAD` reports and does not send.
fn head_written(
    out: &mut impl Write,
    status: &str,
    kind: &str,
    extra: &str,
    length: usize,
) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {length}\r\n{ALWAYS}{extra}\r\n"
    )
}

/// The most of a head that is held while its end is looked for: an answer
/// whose head is longer is no answer of this server's.
const HEAD_KEPT: usize = 8 * 1024;

/// A writer that keeps an answer's head and lets its body go: what a `HEAD`
/// request is answered with, by the very code that answers its `GET`. The
/// two heads cannot come apart, and no body byte reaches the connection
/// that a page would read as the answer to its next request.
pub(super) struct HeadOnly<'a, W: Write> {
    out: &'a mut W,
    /// The head read so far, until the blank line that ends it.
    head: Vec<u8>,
    /// The head is written: what follows it is the body, and goes.
    ended: bool,
}

impl<'a, W: Write> HeadOnly<'a, W> {
    pub(super) fn new(out: &'a mut W) -> Self {
        Self {
            out,
            head: Vec::new(),
            ended: false,
        }
    }

    /// Ends the answer: one whose head never ended wrote no head at all.
    pub(super) fn done(self) -> io::Result<()> {
        if !self.ended {
            return Err(invalid("an answer without a head"));
        }
        self.out.flush()
    }
}

impl<W: Write> Write for HeadOnly<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.ended {
            return Ok(bytes.len());
        }
        self.head.extend_from_slice(bytes);

        match ended_at(&self.head) {
            Some(end) => {
                self.out.write_all(&self.head[..end])?;
                self.head.clear();
                self.ended = true;
            }
            None if self.head.len() > HEAD_KEPT => {
                return Err(invalid("an answer whose head is past its bound"));
            }
            None => {}
        }

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Where a head ends: the byte after the blank line that ends it.
fn ended_at(head: &[u8]) -> Option<usize> {
    let end = head.windows(4).position(|window| window == b"\r\n\r\n")?;

    Some(end + 4)
}

/// Begins an answer of events that ends when its connection does. A proxy
/// is told not to hold any of it back.
pub(super) fn events(out: &mut impl Write) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\nx-accel-buffering: no\r\n{ALWAYS}\r\n"
    )?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(bytes: &str) -> io::Result<Vec<Request>> {
        let mut reader = io::BufReader::new(bytes.as_bytes());
        let mut requests = Vec::new();

        while let Some(request) = read(&mut reader)? {
            requests.push(request);
        }
        Ok(requests)
    }

    #[test]
    fn requests_follow_each_other_on_one_connection_each_with_its_counted_body() {
        let read = requests(
            "POST /k/up/a?x=1 HTTP/1.1\r\nHost: h\r\nContent-Length: 3\r\n\r\nab\nGET /k/ HTTP/1.1\r\n\r\n",
        )
        .unwrap();

        assert_eq!(read.len(), 2);
        assert_eq!(
            (read[0].method.as_str(), read[0].path.as_str()),
            ("POST", "/k/up/a")
        );
        assert_eq!(read[0].body, b"ab\n");
        assert_eq!(
            (read[1].method.as_str(), read[1].path.as_str()),
            ("GET", "/k/")
        );
        assert!(read[1].body.is_empty());
    }

    #[test]
    fn a_request_another_sites_page_made_is_known_by_the_browsers_word_or_its_origin() {
        let foreign = |headers: &str| {
            let read = requests(&format!(
                "POST /up/a HTTP/1.1\r\nHost: lh.example\r\n{headers}\r\n"
            ));

            read.unwrap()[0].foreign
        };

        // The page's own requests, and a program's.
        assert!(!foreign(
            "Sec-Fetch-Site: same-origin\r\nOrigin: https://lh.example\r\n"
        ));
        assert!(!foreign("Origin: https://lh.example\r\n"));
        assert!(!foreign(""));

        // Another page's, whatever a proxy made of the host.
        assert!(foreign("Sec-Fetch-Site: cross-site\r\n"));
        assert!(foreign(
            "Sec-Fetch-Site: same-site\r\nOrigin: https://lh.example\r\n"
        ));
        assert!(foreign("Origin: https://evil.example\r\n"));
        assert!(foreign("Origin: null\r\n"));
    }

    #[test]
    fn a_body_is_bounded_by_the_largest_file_a_prompt_carries() {
        assert_eq!(BODY_LIMIT, lh_session::protocol::UPLOAD_LIMIT);
    }

    #[test]
    fn a_body_past_its_bound_is_its_own_error() {
        let over = format!(
            "POST /upload/a HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            BODY_LIMIT + 1
        );
        let error = requests(&over).err().expect("a body past its bound");

        assert!(too_long(&error), "{error}");
        assert_eq!(error.to_string(), "body is too long");
        assert!(!too_long(&invalid("a header")));
    }

    #[test]
    fn a_percent_escape_is_undone_and_nothing_else() {
        assert_eq!(percent("shot.png").as_deref(), Some("shot.png"));
        assert_eq!(percent("a%20b%E6%97%A5.png").as_deref(), Some("a b日.png"));
        assert_eq!(percent("%41").as_deref(), Some("A"));

        for cut in ["%", "%4", "%zz", "%4g", "%ff", "a%"] {
            assert_eq!(percent(cut), None, "{cut}");
        }
    }

    #[test]
    fn a_head_that_is_cut_or_long_and_a_body_without_a_length_are_refused() {
        assert!(requests("GET / HTTP/1.1\r\nHost: h\r\n").is_err());
        assert!(requests(&format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(20_000))).is_err());
        assert!(requests("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").is_err());
        assert!(requests("POST / HTTP/1.1\r\nContent-Length: 99999999999\r\n\r\n").is_err());
        assert!(
            requests("POST / HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc")
                .is_err()
        );
        assert!(
            requests("POST / HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 5\r\n\r\nabcde")
                .is_err()
        );
        assert!(
            requests("POST / HTTP/1.1\r\nContent-Length: 3\r\ncontent-length: 3\r\n\r\nabc")
                .is_err()
        );
        assert!(requests("POST / HTTP/1.1\r\nContent-Length : 3\r\n\r\nabc").is_err());
        assert!(requests("POST / HTTP/1.1\r\n Content-Length: 3\r\n\r\nabc").is_err());
        assert!(requests("POST / HTTP/1.1\r\nTransfer-Encoding : chunked\r\n\r\n").is_err());
        assert!(requests("POST / HTTP/1.1\r\nContent-Length: +3\r\n\r\nabc").is_err());
        assert!(requests("POST / HTTP/1.1\r\n: empty\r\n\r\n").is_err());
    }

    #[test]
    fn a_head_answer_is_the_head_of_its_get_answer_and_no_body_bytes() {
        let body = b"<!doctype html><p>the page</p>".as_slice();
        let mut got = Vec::new();
        asset(&mut got, "text/html; charset=utf-8", body).unwrap();

        let mut head = Vec::new();
        {
            let mut only = HeadOnly::new(&mut head);
            asset(&mut only, "text/html; charset=utf-8", body).unwrap();
            only.done().unwrap();
        }
        let end = ended_at(&got).expect("a head");
        let (get_head, get_body) = got.split_at(end);

        assert_eq!(head, get_head, "the same status and headers, byte for byte");
        assert_eq!(get_body, body, "the GET's body, and the HEAD's none");

        let said = String::from_utf8(head).unwrap();
        assert!(said.contains(&format!("content-length: {}\r\n", body.len())));
        assert!(said.contains("content-security-policy: default-src 'none';"));
        assert!(said.contains("cache-control: no-store\r\n"));
        assert!(said.contains("referrer-policy: no-referrer\r\n"));

        // Words of this server's are one answer, said whole or by its head.
        let words = [
            ("403 Forbidden", b"not from this page".as_slice()),
            ("404 Not Found", b"nothing here".as_slice()),
        ];

        for (status, body) in words {
            let mut got = Vec::new();
            answer(&mut got, status, "text/plain; charset=utf-8", body).unwrap();

            let mut head = Vec::new();
            {
                let mut only = HeadOnly::new(&mut head);
                answer(&mut only, status, "text/plain; charset=utf-8", body).unwrap();
                only.done().unwrap();
            }
            let end = ended_at(&got).expect("a head");
            let (get_head, get_body) = got.split_at(end);

            assert_eq!(head, get_head, "{status}");
            assert_eq!(get_body, body, "{status}");
        }
    }

    #[test]
    fn a_head_that_never_ends_is_no_answer_and_one_past_its_bound_is_refused() {
        let mut out = Vec::new();
        {
            let mut only = HeadOnly::new(&mut out);
            only.write_all(b"HTTP/1.1 200 OK\r\n").unwrap();

            assert!(only.done().is_err(), "nothing ended the head");
        }
        assert!(out.is_empty(), "no head, no bytes");

        let mut out = Vec::new();
        let mut only = HeadOnly::new(&mut out);

        assert!(only.write_all(&vec![b'a'; HEAD_KEPT + 1]).is_err());
        assert!(out.is_empty(), "no answer past its bound");
    }

    #[test]
    fn redirect_and_busy_carry_expected_status_and_headers() {
        let mut out = Vec::new();
        redirect(&mut out, "/abc/").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"));
        assert!(text.contains("location: /abc/\r\n"));
        assert!(text.contains("cache-control: no-store\r\n"));
        assert!(text.contains("content-length: 0\r\n"));

        let mut out = Vec::new();
        busy(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(text.contains("connection: close\r\n"));
        assert!(text.ends_with("\r\n\r\ntoo many connections"));
    }
}
