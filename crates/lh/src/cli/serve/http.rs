//! As much of HTTP/1.1 as a page, and a proxy in front of it, needs: a
//! request with a head and a counted body, and an answer with a counted
//! body or one that ends with its connection.
use std::io::{self, BufRead, ErrorKind, Read, Write};

/// The most a request's head is, and its body: a prompt is the largest
/// thing a page sends.
const HEAD_LIMIT: u64 = 16 * 1024;
const BODY_LIMIT: usize = 8 * 1024 * 1024;

pub(super) struct Request {
    pub(super) method: String,
    /// The path asked for, without what follows a `?`.
    pub(super) path: String,
    pub(super) body: Vec<u8>,
    /// A page of another site made the browser send it: see `foreign`.
    pub(super) foreign: bool,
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
        return Err(invalid("a body that is too long"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    Ok(Some(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        body,
        foreign: foreign(site.as_deref(), origin.as_deref(), host.as_deref()),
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

/// The bundled content can load only this origin's scripts, styles and
/// connections. It cannot run inline JavaScript or be embedded by a page.
pub(super) fn asset(out: &mut impl Write, kind: &str, body: &[u8]) -> io::Result<()> {
    let policy = concat!(
        "content-security-policy: default-src 'none'; ",
        "img-src data:; ",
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
    let length = body.len();

    write!(
        out,
        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {length}\r\n{ALWAYS}{extra}\r\n"
    )?;
    out.write_all(body)?;
    out.flush()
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
