//! URLs as the harness sends them: `http` or `https`, an ASCII host, a port,
//! a path, and a query. Stricter than browsers and never normalized, so the
//! URL that was checked is the one that is sent.
use crate::error::{Error, Result};
use core::net::Ipv6Addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}
impl Scheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
    /// The port of a URL that writes none.
    pub const fn port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// Made only by `parse`, so every part is one that passed its checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    scheme: Scheme,
    /// Lowercase; an IPv6 address keeps its brackets.
    host: String,
    /// As written, else the scheme's own; never 0.
    port: u16,
    /// Starts with `/`.
    path: String,
    query: Option<String>,
}

impl Url {
    /// Rejects user names, passwords, fragments, non-ASCII text, and any
    /// character a URL would have to escape.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::new("InvalidEndpoint");
        if text.len() > 4096 {
            return Err(invalid());
        }
        let (scheme, rest) = text.split_once("://").ok_or_else(invalid)?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return Err(invalid()),
        };
        let split = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, rest) = rest.split_at(split);
        let (host, port) = match authority.strip_prefix('[') {
            Some(inner) => {
                let (address, after) = inner.split_once(']').ok_or_else(invalid)?;
                address.parse::<Ipv6Addr>().map_err(|_| invalid())?;
                (&authority[..address.len() + 2], after)
            }
            None => {
                let split = authority.find(':').unwrap_or(authority.len());
                authority.split_at(split)
            }
        };
        if !host.starts_with('[')
            && (host.is_empty()
                || !(host.bytes())
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
        {
            return Err(invalid());
        }
        let port = match port {
            "" => scheme.port(),
            port => {
                let digits = port.strip_prefix(':').ok_or_else(invalid)?;
                if digits.is_empty()
                    || digits.len() > 5
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(invalid());
                }
                digits.parse().ok().filter(|&n| n > 0).ok_or_else(invalid)?
            }
        };
        let (path, query) = match rest.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (rest, None),
        };
        if !path.is_empty() && !path.starts_with('/')
            || !escaped(path, b"/")
            || !query.is_none_or(|query| escaped(query, b"/?"))
        {
            return Err(invalid());
        }
        Ok(Self {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
            path: if path.is_empty() { "/" } else { path }.into(),
            query: query.map(Into::into),
        })
    }
    /// A profile's endpoint or a session frame's: a URL that asks for no
    /// more than a path, since a query can carry a key.
    pub fn endpoint(text: &str) -> Result<Self> {
        let url = Self::parse(text)?;
        match url.query.is_some() {
            true => Err(Error::new("InvalidEndpoint")),
            false => Ok(url),
        }
    }
    pub fn scheme(&self) -> Scheme {
        self.scheme
    }
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
    /// The host as a name to look up or verify: an IPv6 address without
    /// its brackets.
    pub fn name(&self) -> &str {
        (self.host.strip_prefix('['))
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(&self.host)
    }
    /// The path and query: what the request line asks for.
    pub fn target(&self) -> String {
        match &self.query {
            Some(query) => format!("{}?{query}", self.path),
            None => self.path.clone(),
        }
    }
    /// The host and, when it is not the scheme's own, the port.
    pub fn authority(&self) -> String {
        match self.port == self.scheme.port() {
            true => self.host.clone(),
            false => format!("{}:{}", self.host, self.port),
        }
    }
    /// The scheme and the authority: what a path is added to.
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme.as_str(), self.authority())
    }
    pub fn same_origin(&self, other: &Self) -> bool {
        (self.scheme, &self.host, self.port) == (other.scheme, &other.host, other.port)
    }
}

/// Only characters a URL may hold as they are, `extra`, and `%` escapes.
fn escaped(text: &str, extra: &[u8]) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).all(|i| match bytes[i] {
        b'%' => bytes
            .get(i + 1..i + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)),
        b => b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b) || extra.contains(&b),
    })
}

/// Google's OpenAI-compatible Gemini host.
pub const GEMINI_HOST: &str = "generativelanguage.googleapis.com";

/// One HTTPS host policy for backend headers, reasoning, routing state, and
/// continuation rules.
pub fn backend_host(endpoint: &str) -> Option<String> {
    Url::parse(endpoint)
        .ok()
        .filter(|url| url.scheme == Scheme::Https)
        .map(|url| url.host)
}

/// `application/x-www-form-urlencoded` text for `pairs`.
pub fn form(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (index, (name, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        encode(&mut out, name);
        out.push('=');
        encode(&mut out, value);
    }
    out
}
fn encode(out: &mut String, text: &str) {
    for b in text.bytes() {
        match b {
            b' ' => out.push('+'),
            b if b.is_ascii_alphanumeric() || b"*-._".contains(&b) => out.push(b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_are_split_and_checked_as_written() {
        let url = Url::parse("HTTPS://API.Example.com:8443/v1/x?a=b%20c").unwrap();
        assert_eq!(url.scheme, Scheme::Https);
        assert_eq!(url.origin(), "https://api.example.com:8443");
        assert_eq!(url.host, "api.example.com");
        assert_eq!(url.port, 8443);
        assert_eq!(url.target(), "/v1/x?a=b%20c");
        assert_eq!(url.authority(), "api.example.com:8443");
        let url = Url::parse("http://[::1]").unwrap();
        assert_eq!(
            (url.host.as_str(), url.name(), url.port),
            ("[::1]", "::1", 80)
        );
        assert_eq!(url.target(), "/");
        assert_eq!(Url::parse("https://h:443/").unwrap().authority(), "h");
        let same = |a: &str, b: &str| Url::parse(a).unwrap().same_origin(&Url::parse(b).unwrap());
        assert!(same("https://h/a?x", "HTTPS://H:443/b"));
        for other in ["http://h/", "https://h:444/", "https://i/"] {
            assert!(!same("https://h/", other), "{other}");
        }
        for bad in [
            "https://user@h/",
            "https://u:p@h/",
            "https://h/#x",
            "https://h/a b",
            "https://h/é",
            "https://h:/",
            "https://h:0/",
            "https://h:65536/",
            "https://h:1x/",
            "https:///x",
            "https://[::1/",
            "https://[nope]/",
            "https://h/%zz",
            "https://h\\x/",
            "h/x",
            "1http://h/",
            "ftp://h/x",
            "httpx://h/",
            "https://h/\u{0}",
        ] {
            assert_eq!(
                Url::parse(bad).unwrap_err().name(),
                "InvalidEndpoint",
                "{bad}"
            );
        }
        assert!(Url::parse(&format!("https://h/{}", "a".repeat(4096))).is_err());
    }

    #[test]
    fn backend_host_returns_lowercase_https_host_only() {
        assert_eq!(
            backend_host("HTTPS://GenerateLanguage.GoogleAPIs.com:443/v1").as_deref(),
            Some("generatelanguage.googleapis.com")
        );
        assert_eq!(
            backend_host(
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
            )
            .as_deref(),
            Some(GEMINI_HOST)
        );
        assert_eq!(
            backend_host("http://generativelanguage.googleapis.com/v1beta/openai/chat/completions"),
            None
        );
        assert_eq!(backend_host("not a url"), None);
    }

    #[test]
    fn form_escapes_everything_but_plain_characters() {
        assert_eq!(
            form(&[("a b", "x&y=z"), ("uri", "https://h/é")]),
            "a+b=x%26y%3Dz&uri=https%3A%2F%2Fh%2F%C3%A9"
        );
    }
}
