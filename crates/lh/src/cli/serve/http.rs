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
    /// What followed `?`, if present.
    pub(super) query: Option<String>,
    pub(super) body: Vec<u8>,
    /// Whose page made it, as the browser says: see [`whose`].
    pub(super) site: Site,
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
    /// Conditional revalidation tag sent for static bundled assets.
    pub(super) if_none_match: Option<String>,
}

/// A request whose body is past [`BODY_LIMIT`], together with whose page
/// made it so the 413 answer still names the app's origin. None of the body
/// is read: the connection is answered and closed, since the rest stays on it.
#[derive(Debug)]
pub(super) struct TooLong(Site);

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("body is too long")
    }
}

impl std::error::Error for TooLong {}

/// Whose page sent a body past [`BODY_LIMIT`], where `error` is that refusal.
pub(super) fn too_long(error: &io::Error) -> Option<Site> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<TooLong>())
        .map(|too| too.0)
}

/// The origins an app loads the bundled page from: the desktop and mobile
/// webviews' own scheme, and the `http` one Windows and Android use, which a
/// window told `useHttpsScheme` moves to `https`. That page is this server's
/// own client at another origin, and the one page whose requests a browser
/// wants an `access-control` answer for. A page opened over the network at the
/// server's own address is loaded from that address and is no origin at all
/// here — it is this server's own page.
pub(super) const APP: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

/// What a preflight is answered with over and above the origin: the methods a
/// page of this server uses, and the heads of its own that are not the
/// browser's. A preflight carries no credential by the browser's own rule, so
/// this answer admits nothing and is said without one.
const PREFLIGHT: &str = concat!(
    "access-control-allow-methods: GET, HEAD, POST, PUT\r\n",
    "access-control-allow-headers: authorization, content-type, x-lh-session, x-lh-name, x-lh-tag\r\n",
    "access-control-max-age: 600\r\n",
);

/// Whose page a request is from, as the browser says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Site {
    /// This server's own page, or a program that names no site at all.
    Own,
    /// The app's bundle, at the origin it is loaded from.
    App(&'static str),
    /// A page of another site.
    Another,
}

impl Site {
    /// Whether a page of another site had the browser make this request.
    pub(super) fn foreign(self) -> bool {
        matches!(self, Self::Another)
    }

    /// What an answer to this request says of itself for the browser's sake.
    /// An app's page is another origin than the server it asks, and a browser
    /// shows it nothing of an answer without this line. What lets that page in
    /// is the bearer in its requests, so no answer of this server's ever says
    /// `access-control-allow-credentials`: an answer a page may read is never
    /// one a cookie of this server's was sent on.
    pub(super) fn allow(self) -> String {
        match self {
            Self::App(origin) => {
                format!("access-control-allow-origin: {origin}\r\nvary: origin\r\n")
            }
            Self::Own | Self::Another => String::new(),
        }
    }

    /// Whether this is the app's own page, which may preflight first.
    pub(super) fn app(self) -> bool {
        matches!(self, Self::App(_))
    }

    /// What a preflight this page asks is answered with.
    pub(super) fn preflight(self) -> String {
        match self {
            Self::App(_) => format!("{}{PREFLIGHT}", self.allow()),
            Self::Own | Self::Another => String::new(),
        }
    }
}

/// Whose page made a request. The origin is looked for among the app's own
/// first, and before the browser's own word on where the request is from: a
/// bundle is loaded from a scheme no page of another site has, and a webview
/// may call its own bundle's request one of another site's.
///
/// A browser sends a request it made for a page of another site with whatever
/// lets its person in (a cookie, a network they are on), so being let in says
/// nothing of who asks. Elsewhere the browser's word is taken where it gives
/// it; else the origin it names is the host it asks, or the request is of
/// another site. A program that names neither is no page.
fn whose(site: Option<&str>, origin: Option<&str>, host: Option<&str>) -> Site {
    let app = origin.and_then(|origin| {
        APP.iter()
            .copied()
            .find(|app| origin.eq_ignore_ascii_case(app))
    });

    if let Some(app) = app {
        return Site::App(app);
    }

    let own = match (site, origin) {
        (Some(site), _) => ["same-origin", "none"].contains(&site),
        (None, Some(origin)) => origin.split_once("://").map(|(_, at)| at) == host,
        (None, None) => true,
    };

    match own {
        true => Site::Own,
        false => Site::Another,
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what.to_owned())
}

/// `text` with its percent-encoded bytes undone, as UTF-8: `None` for an
/// escape that is cut, is not hex, or leaves no text.
pub(crate) fn percent(text: &str) -> Option<String> {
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
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };

    let mut length: Option<usize> = None;
    let (mut site, mut origin, mut host) = (None, None, None);
    let (mut upload_session, mut upload_name, mut upload_tag) = (None, None, None);
    let (mut accept, mut content_type, mut authorization) = (None, None, None);
    let (mut cookie, mut if_none_match): (Option<String>, Option<String>) = (None, None);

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
            "if-none-match" => if_none_match = Some(value.to_owned()),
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

    let site = whose(site.as_deref(), origin.as_deref(), host.as_deref());
    let length = length.unwrap_or(0);
    if length > BODY_LIMIT {
        return Err(io::Error::new(ErrorKind::InvalidData, TooLong(site)));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    Ok(Some(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query,
        body,
        site,
        session: upload_session,
        name: upload_name,
        tag: upload_tag,
        accept,
        content_type,
        authorization,
        cookie,
        if_none_match,
    }))
}

/// What every answer says of itself: it is never kept by a cache, never
/// guessed to be another kind, and an address in it tells no other site
/// where it came from.
const SECURITY: &str = "x-content-type-options: nosniff\r\nreferrer-policy: no-referrer\r\n";
const ALWAYS: &str = concat!(
    "cache-control: no-store\r\n",
    "x-content-type-options: nosniff\r\n",
    "referrer-policy: no-referrer\r\n",
);

/// Deterministic strong ETag for an immutable-per-build bundled asset.
pub(super) fn etag(body: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;

    for &byte in body {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }

    format!("\"{hash:016x}\"")
}

/// Whether an `If-None-Match` header list matches `tag` (RFC 9110 weak comparison).
pub(super) fn matches_etag(header: &str, tag: &str) -> bool {
    header.split(',').any(|raw| {
        let candidate = raw.trim();

        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == tag
    })
}

/// Answers with `body`, whole; the connection stays for the next request.
/// `extra` is what this request's answer says of itself besides what every
/// answer does: where a browser goes next, the cookie that lets it in there,
/// and the origin an app's page may read the answer from.
pub(super) fn answer(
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

/// Temporarily redirects to `location`, keeping the connection open.
pub(super) fn redirect(out: &mut impl Write, location: &str, extra: &str) -> io::Result<()> {
    let head = format!("location: {location}\r\n{extra}");

    answer(
        out,
        "307 Temporary Redirect",
        "text/plain; charset=utf-8",
        &head,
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

/// Turns a peer away when there is no room for another connection, in one
/// write. Nothing of a request has been read here, so the answer says nothing of
/// an origin: a page that is turned away this early sees a connection that
/// failed, which is what happened.
pub(super) fn busy(out: &mut impl Write) -> io::Result<()> {
    out.write_all(BUSY)?;
    out.flush()
}

/// The bundled content can load only this origin's scripts, styles, fonts,
/// manifest, icons and connections. It cannot run inline JavaScript or be
/// embedded by a page.
const ASSET_CSP: &str = concat!(
    "content-security-policy: default-src 'none'; ",
    "img-src 'self' data: blob:; ",
    "font-src 'self'; ",
    "manifest-src 'self'; ",
    "script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; ",
    "connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n",
);

pub(super) fn asset(out: &mut impl Write, kind: &str, extra: &str, body: &[u8]) -> io::Result<()> {
    let head = format!("{ASSET_CSP}{extra}");

    answer(out, "200 OK", kind, &head, body)
}

/// Serves a static bundled asset with private revalidation (`no-cache` + `ETag`)
/// so reloads skip re-downloading unchanged Wasm, fonts, scripts, and styles.
pub(super) fn cached_asset(
    out: &mut impl Write,
    kind: &str,
    tag: &str,
    extra: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\ncache-control: private, no-cache\r\netag: {tag}\r\n{SECURITY}{ASSET_CSP}{extra}\r\n",
        body.len(),
    )?;
    out.write_all(body)?;
    out.flush()
}

/// Answers a matching `If-None-Match` with no body bytes.
pub(super) fn not_modified(out: &mut impl Write, tag: &str, extra: &str) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 304 Not Modified\r\ncache-control: private, no-cache\r\netag: {tag}\r\n{SECURITY}{extra}\r\n",
    )?;
    out.flush()
}

/// Writes the head of an answer whose body its caller sends: a file too
/// long to hold, which a `HEAD` must not read at all.
pub(super) fn head(
    out: &mut impl Write,
    status: &str,
    kind: &str,
    extra: &str,
    length: usize,
) -> io::Result<()> {
    head_written(out, status, kind, extra, length)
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
pub(super) fn events(out: &mut impl Write, extra: &str) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\nx-accel-buffering: no\r\n{ALWAYS}{extra}\r\n"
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
        let site = |headers: &str| {
            let read = requests(&format!(
                "POST /up/a HTTP/1.1\r\nHost: lh.example\r\n{headers}\r\n"
            ));

            read.unwrap()[0].site
        };
        let foreign = |headers: &str| site(headers).foreign();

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

        // The app's own bundle is loaded from an origin of its own, and a
        // webview calls its own request one of another site's: the origin is
        // read before that word, and the answer says which one it was.
        for app in APP {
            assert_eq!(site(&format!("Origin: {app}\r\n")), Site::App(app), "{app}");
            assert_eq!(
                site(&format!("Sec-Fetch-Site: cross-site\r\nOrigin: {app}\r\n")),
                Site::App(app),
                "{app}"
            );
            assert_eq!(
                Site::App(app).allow(),
                format!("access-control-allow-origin: {app}\r\nvary: origin\r\n")
            );
            assert!(
                Site::App(app)
                    .preflight()
                    .contains("access-control-allow-headers: authorization")
            );
        }

        // Nothing else is the app, and no other site is let in by its origin.
        assert!(foreign("Origin: tauri://evil\r\n"));
        assert!(foreign("Origin: https://tauri.localhost.evil.example\r\n"));
        assert_eq!(
            Site::Own.allow(),
            "",
            "the page's own answer says nothing extra"
        );
        assert_eq!(
            Site::Another.preflight(),
            "",
            "another site is shown nothing"
        );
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

        assert_eq!(too_long(&error), Some(Site::Own), "{error}");
        assert_eq!(error.to_string(), "body is too long");
        assert_eq!(too_long(&invalid("a header")), None);

        let app = format!(
            "POST /upload/a HTTP/1.1\r\nOrigin: tauri://localhost\r\nContent-Length: {}\r\n\r\n",
            BODY_LIMIT + 1
        );
        let app_error = requests(&app).err().expect("an app body past its bound");

        assert_eq!(
            too_long(&app_error),
            Some(Site::App("tauri://localhost")),
            "{app_error}"
        );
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
        asset(&mut got, "text/html; charset=utf-8", "", body).unwrap();

        let mut head = Vec::new();
        {
            let mut only = HeadOnly::new(&mut head);
            asset(&mut only, "text/html; charset=utf-8", "", body).unwrap();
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
            answer(&mut got, status, "text/plain; charset=utf-8", "", body).unwrap();

            let mut head = Vec::new();
            {
                let mut only = HeadOnly::new(&mut head);
                answer(&mut only, status, "text/plain; charset=utf-8", "", body).unwrap();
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

    /// The stream is the rest of a connection, and the app's page reads it from
    /// another origin: an answer of events without the origin it may be read
    /// from leaves that page with no stream at all.
    #[test]
    fn the_answer_of_events_says_which_origin_may_read_it() {
        let allow = Site::App("tauri://localhost").allow();
        let mut out = Vec::new();

        events(&mut out, &allow).unwrap();

        let head = String::from_utf8(out).unwrap();

        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(
            head.contains("content-type: text/event-stream\r\n"),
            "{head}"
        );
        assert!(head.contains("x-accel-buffering: no\r\n"), "{head}");
        assert!(
            head.contains("access-control-allow-origin: tauri://localhost\r\n"),
            "{head}"
        );
        assert!(head.ends_with("\r\n\r\n"), "{head}");
    }

    #[test]
    fn etag_is_deterministic_and_matches_weak_lists_and_wildcard() {
        let a = etag(b"hello");
        let b = etag(b"hello");
        let c = etag(b"world");

        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(matches_etag(&a, &a));
        assert!(matches_etag(&format!("W/{a}"), &a));
        assert!(matches_etag(&format!("\"other\", {a}"), &a));
        assert!(matches_etag("*", &a));
        assert!(!matches_etag(&c, &a));
    }

    #[test]
    fn redirect_and_busy_carry_expected_status_and_headers() {
        let mut out = Vec::new();
        redirect(&mut out, "/abc/", "").unwrap();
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
