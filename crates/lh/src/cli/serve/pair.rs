//! Pairing: one code, shown once, that a browser or an app trades for a grant
//! it keeps; and the grants themselves, in one file a person can edit.
//!
//! A code is the weaker credential of the two on purpose. It lives in memory
//! and dies in a minute, so a screenshot of one is worth one device; a grant
//! lives in the state directory until it is removed, and every device has its
//! own, so one can be forgotten without moving the others.
use lh_core::error::Result;
use lh_host::file;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// How long a code is worth: one scan, and a person at the other end of it.
const CODE_TTL: Duration = Duration::from_secs(60);

/// The most codes outstanding at once: the one last drawn, and the few before
/// it, for a terminal that is read a minute late.
const CODES: usize = 4;

/// The most grants one server keeps. One past it is the least lately made
/// one's place, which the caller says out loud.
pub(super) const GRANTS: usize = 32;

/// The most the grants file is read as: a line a device, and a person's own
/// edit.
const GRANTS_LIMIT: usize = 4 * 1024;

/// What every grants file begins with, so a person who opens one knows what
/// it is and what a line of it that does not read as a grant comes to.
const HEADER: &str = "\
# lh serve device grants: one per line, `id secret label`.
# A device is forgotten by removing its line; every device by removing the
# file. A line that does not read as one of these is skipped, not a grant.
";

/// The cookie a paired browser keeps. It is never read by the page — no
/// script can see it — and it is not sent by a page of another site, which
/// is why a cookie-admitted route is never reached from one.
pub(super) const COOKIE: &str = "lh_device";

/// How long a paired browser keeps its cookie: a phone that suspends one
/// would otherwise pair again every morning, and every grant is revocable.
const KEPT: u64 = 15552000;

/// The code in a `cookie` head, if it carries this server's.
pub(super) fn cookie(head: &str) -> Option<&str> {
    head.split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE)
        .map(|(_, code)| code)
        .filter(|code| !code.is_empty())
}

/// The credential in an `authorization` head: `bearer id.secret`, the scheme
/// in whatever case it was written, and nothing for any other scheme or for a
/// head that says more than that.
pub(super) fn bearer(head: &str) -> Option<&str> {
    let mut words = head.split_whitespace();
    let scheme = words.next()?;
    let token = words.next()?;

    (scheme.eq_ignore_ascii_case("bearer") && words.next().is_none() && !token.is_empty())
        .then_some(token)
}

/// The line that gives a browser `token` for `path`, and the attributes that
/// keep it out of the page's reach and off every other site's requests.
/// `secure` where the address a phone reaches is https: on a mesh address,
/// which is not, a secure cookie would be silently dropped.
pub(super) fn set_cookie(token: &str, path: &str, secure: bool) -> String {
    let lock = "HttpOnly; SameSite=Strict";

    match secure {
        true => {
            format!("set-cookie: {COOKIE}={token}; Path={path}; {lock}; Max-Age={KEPT}; Secure\r\n")
        }
        false => format!("set-cookie: {COOKIE}={token}; Path={path}; {lock}; Max-Age={KEPT}\r\n"),
    }
}

/// The codes that have not been spent yet, and the moment each stops being
/// worth anything.
#[derive(Default)]
pub(super) struct Codes {
    held: Vec<Held>,
}

struct Held {
    code: String,
    until: Instant,
}

impl Codes {
    /// A new code, worth a minute from `now`: `None` where the system has no
    /// randomness to make one of.
    pub(super) fn mint(&mut self, now: Instant) -> Option<String> {
        self.sweep(now);

        // The one turned away is the oldest: a person who asks for another
        // code has stopped looking at that one.
        if self.held.len() >= CODES {
            self.held.remove(0);
        }

        let code = mixed(16).ok()?;

        self.held.push(Held {
            code: code.clone(),
            until: now + CODE_TTL,
        });

        Some(code)
    }

    /// The code `asked` for, spent by taking it: whether it was one of them.
    /// A spent code and one there never was are the same answer, so a code
    /// cannot be guessed at.
    pub(super) fn take(&mut self, asked: &str, now: Instant) -> bool {
        self.sweep(now);

        let found = self
            .held
            .iter()
            .position(|held| same(held.code.as_bytes(), asked.as_bytes()));

        match found {
            Some(at) => self.held.remove(at),
            None => return false,
        };

        true
    }

    /// Drops the codes whose minute ran out. Nothing else has to: a code
    /// that is never asked for again is dropped when the next one is made.
    fn sweep(&mut self, now: Instant) {
        self.held.retain(|held| held.until > now);
    }
}

/// The devices this server has paired with, read from `serve.creds` in the
/// state directory: a file, so a person can forget one with an editor and
/// every device with `rm`.
pub(super) struct Grants {
    path: PathBuf,
    kept: Mutex<Kept>,
}

/// What the file said, and what the file was when it said it. A request
/// reads it again only where the file changed, so a device forgotten from
/// outside is forgotten here at the next request.
#[derive(Default)]
struct Kept {
    stamp: Option<(i64, i64, u64)>,
    grants: Vec<Grant>,
}

#[derive(Clone)]
struct Grant {
    /// Eight random bytes: what a request is looked up by, never compared.
    id: String,
    /// Thirty-two, compared in full every time.
    secret: String,
    /// What a person calls this device in the file: `browser` or `app`.
    label: String,
}

impl Grants {
    /// The grants kept in the state directory `state`.
    pub(super) fn in_state(state: &Path) -> Self {
        Self {
            path: state.join("serve.creds"),
            kept: Mutex::default(),
        }
    }

    /// Whether `token` is one of the grants, written `{id}.{secret}`.
    pub(super) fn holds(&self, token: &str) -> bool {
        let Some((id, secret)) = token.split_once('.') else {
            return false;
        };

        self.read()
            .iter()
            .any(|grant| grant.id == id && same(grant.secret.as_bytes(), secret.as_bytes()))
    }

    /// A new grant for a device `label` names, written down before it is
    /// given out: `{id}.{secret}`, and the label of the grant it took the
    /// place of when there was no room for another.
    pub(super) fn mint(&self, label: &str) -> Result<(String, Option<String>)> {
        let mut kept = self.lock();
        let mut grants = self.load(&mut kept);
        let gone = (grants.len() >= GRANTS).then(|| grants.remove(0).label);

        let grant = Grant {
            id: mixed(8)?,
            secret: file::random()?,
            label: label.to_owned(),
        };
        let token = format!("{}.{}", grant.id, grant.secret);

        grants.push(grant);
        Self::write(&self.path, &grants, &mut kept)?;

        Ok((token, gone))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The grants as the file has them now, read again where it changed.
    fn read(&self) -> Vec<Grant> {
        let mut kept = self.lock();

        self.load(&mut kept)
    }

    fn load(&self, kept: &mut Kept) -> Vec<Grant> {
        let stamp = stamp(&self.path);

        if kept.stamp != stamp {
            let grants = match file::missing(file::read(&self.path, GRANTS_LIMIT)) {
                Ok(Some(text)) => parse(&text),
                // A file that cannot be read admits nobody, which is the
                // side to fail on.
                _ => Vec::new(),
            };

            kept.stamp = stamp;
            kept.grants = grants;
        }

        kept.grants.clone()
    }

    fn write(path: &Path, grants: &[Grant], kept: &mut Kept) -> Result<()> {
        let state = path.parent().unwrap_or(Path::new("."));
        let dir = file::Directory::open(state)?;
        let mut text = String::from(HEADER);

        for grant in grants {
            text.push_str(&format!("{} {} {}\n", grant.id, grant.secret, grant.label));
        }

        file::replace(&dir, "serve.creds", text.as_bytes())?;

        kept.stamp = stamp(path);
        kept.grants = grants.to_vec();

        Ok(())
    }
}

/// What `serve.creds` says, one grant a line. A line that is not one — a
/// comment, a half edit, a label with a space in it — is skipped.
fn parse(text: &str) -> Vec<Grant> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (id, secret, label) = (words.next()?, words.next()?, words.next()?);

            let whole = words.next().is_none()
                && (8..=16).contains(&id.len())
                && (32..=64).contains(&secret.len())
                && !label.is_empty()
                && label.len() <= 64
                && id
                    .bytes()
                    .chain(secret.bytes())
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');

            whole.then(|| Grant {
                id: id.to_owned(),
                secret: secret.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect()
}

/// When the file was last written, and how big it was then: what a request
/// compares before it reads the grants again.
fn stamp(path: &Path) -> Option<(i64, i64, u64)> {
    let meta = fs::metadata(path).ok()?;

    Some((meta.mtime(), meta.mtime_nsec(), meta.len()))
}

/// `bytes` random, as URL-safe base64: what a name no one can guess is made
/// of.
fn mixed(bytes: usize) -> Result<String> {
    let mut random = vec![0u8; bytes];

    file::fill(&mut random)?;

    Ok(lh_core::base64::encode(&random))
}

/// Whether two strings are the same, in the time it takes to compare all of
/// both of them: a secret is not a thing to learn a byte at a time.
fn same(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    left.iter()
        .zip(right)
        .fold(0u8, |seen, (one, other)| seen | (one ^ other))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;

    #[test]
    fn a_grant_is_made_kept_and_checked_and_a_wrong_one_is_not() {
        let dir = tempdir();
        let grants = Grants::in_state(dir.path());
        let (token, gone) = grants.mint("browser").unwrap();

        assert!(gone.is_none());
        assert!(grants.holds(&token));

        let (id, secret) = token.split_once('.').unwrap();

        assert_eq!(id.len(), 11);
        assert_eq!(secret.len(), 43);
        assert!(!grants.holds(&format!("{id}.{}", "A".repeat(43))));
        assert!(!grants.holds(&format!("nonsense.{secret}")));
        assert!(!grants.holds(secret));
        assert!(!grants.holds(""));
        assert!(!grants.holds(&format!("{token}x")));
    }

    #[test]
    fn the_grants_are_a_file_a_person_can_read_and_edit() {
        let dir = tempdir();
        let grants = Grants::in_state(dir.path());
        let (token, _) = grants.mint("app").unwrap();
        let text = fs::read_to_string(dir.path().join("serve.creds")).unwrap();
        let (id, secret) = token.split_once('.').unwrap();

        assert!(text.starts_with("# lh serve device grants"));
        assert!(text.contains(&format!("{id} {secret} app\n")));
        assert!(text.contains("is skipped, not a grant"));

        // A second server of the same directory sees what the first wrote.
        let again = Grants::in_state(dir.path());

        assert!(again.holds(&token));

        // A device forgotten from outside is forgotten here too: the file
        // is read again because it changed.
        fs::write(dir.path().join("serve.creds"), HEADER).unwrap();
        assert!(!again.holds(&token));
    }

    #[test]
    fn a_line_that_is_not_a_grant_is_skipped_rather_than_read_as_one() {
        let (token, _) = {
            let dir = tempdir();
            let grants = Grants::in_state(dir.path());
            let minted = grants.mint("browser").unwrap();

            (minted.0, dir)
        };
        let (id, secret) = token.split_once('.').unwrap();
        let text = format!(
            "{HEADER}\n\
             {id} {secret} browser\n\
             {id} {secret}\n\
             {id} {secret} two words\n\
             nothex! {secret} browser\n\
             \t\n\
             {id} {} browser\n",
            "A".repeat(20)
        );
        let read = parse(&text);

        assert_eq!(read.len(), 1);
        assert_eq!(read[0].label, "browser");
        assert_eq!(read[0].id, id);
    }

    #[test]
    fn at_most_thirty_two_grants_and_the_least_lately_made_goes() {
        let dir = tempdir();
        let grants = Grants::in_state(dir.path());
        let mut made = Vec::new();
        let mut evicted = Vec::new();

        for at in 0..GRANTS + 1 {
            let label = format!("device{at}");
            let (token, gone) = grants.mint(&label).unwrap();

            if let Some(gone) = gone {
                evicted.push(gone);
            }
            made.push(token);
        }

        assert_eq!(made.len(), GRANTS + 1);
        assert_eq!(evicted, ["device0"]);
        assert!(!grants.holds(&made[0]));
        assert!(grants.holds(&made[GRANTS]));
        assert_eq!(
            parse(&fs::read_to_string(dir.path().join("serve.creds")).unwrap()).len(),
            GRANTS
        );
    }

    #[test]
    fn a_code_is_taken_once_and_not_at_all_after_its_minute() {
        let now = Instant::now();
        let mut codes = Codes::default();
        let code = codes.mint(now).unwrap();

        assert_eq!(code.len(), 22);

        // Another code is another: the one asked for is the one that was
        // made.
        assert!(!codes.take("nonsense", now));
        assert!(codes.take(&code, now));

        // Spent is the same as never made.
        assert!(!codes.take(&code, now));

        // A minute from the making of it, and not a moment past.
        let late = codes.mint(now).unwrap();
        let almost = codes.mint(now).unwrap();

        assert!(codes.take(&late, now + CODE_TTL - Duration::from_millis(1)));
        assert!(!codes.take(&almost, now + CODE_TTL));
    }

    #[test]
    fn at_most_four_codes_and_the_oldest_goes_first() {
        let now = Instant::now();
        let mut codes = Codes::default();
        let made: Vec<String> = (0..CODES + 1).map(|_| codes.mint(now).unwrap()).collect();

        assert!(!codes.take(&made[0], now));

        for code in &made[1..] {
            assert!(codes.take(code, now), "{code}");
        }
    }

    #[test]
    fn two_secrets_are_the_same_only_when_every_byte_is() {
        assert!(same(b"", b""));
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
        assert!(!same(b"abc", b"bc"));
    }
}
