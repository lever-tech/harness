//! Private API-key store and hidden terminal capture. A stored key is bound to
//! one endpoint origin; keys never reach config, sessions, logs, or argv. One
//! cooperating writer holds the store lock.
use crate::{
    auth, cancel, config,
    error::{Error, Result},
    json,
    private::Store,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, OpenOptionsExt},
    },
    path::Path,
};

const STORE_FILE: &str = "keys.json";
const STORE_LIMIT: usize = 64 * 1024;
const VERSION: u32 = 2;
const MAX_PROVIDERS: usize = 64;
const MAX_SECRET: usize = 4096;

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    key: String,
    endpoint: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    version: u32,
    #[serde(default)]
    providers: BTreeMap<String, Entry>,
}

fn load(store: &Store) -> Result<Keys> {
    let Some(bytes) = store.read(STORE_FILE, STORE_LIMIT)? else {
        return Ok(Keys {
            version: VERSION,
            providers: BTreeMap::new(),
        });
    };
    let keys: Keys = json::parse(&bytes).map_err(|_| Error::new("InvalidCredentialStore"))?;
    if keys.version != VERSION {
        return Err(Error::new("UnsupportedCredentialStore"));
    }
    let invalid = |(name, entry): (&String, &Entry)| {
        !valid_name(name)
            || config::credential_endpoint(&entry.endpoint).is_err()
            || auth::token(&entry.key).is_err()
    };
    if keys.providers.len() > MAX_PROVIDERS || keys.providers.iter().any(invalid) {
        return Err(Error::new("InvalidCredentialStore"));
    }
    Ok(keys)
}

fn insert(store: &Store, name: &str, key: &str, endpoint: &str) -> Result<()> {
    if !valid_name(name) {
        return Err(Error::new("InvalidCredentialStore"));
    }
    auth::token(key)?;
    config::credential_endpoint(endpoint)?;
    let mut keys = load(store)?;
    let entry = Entry {
        key: key.into(),
        endpoint: endpoint.into(),
    };
    keys.providers.insert(name.into(), entry);
    if keys.providers.len() > MAX_PROVIDERS {
        return Err(Error::new("InvalidCredentialStore"));
    }
    store.write(STORE_FILE, &json::encode(&keys, STORE_LIMIT - 1)?)
}

/// The stored key named `name`, if it is bound to `endpoint`'s origin.
pub fn key(dir: &Path, name: &str, endpoint: &str, flag: &cancel::Flag) -> Result<String> {
    let store = Store::open(dir, false, flag).map_err(|error| match error.name() {
        "FileNotFound" => Error::new("MissingCredential"),
        _ => error,
    })?;
    let entry = load(&store)?
        .providers
        .remove(name)
        .ok_or(Error::new("MissingCredential"))?;
    if !config::same_origin(&entry.endpoint, endpoint)? {
        return Err(Error::new("CredentialEndpointMismatch"));
    }
    Ok(entry.key)
}

/// Read one secret line from the controlling terminal with echo disabled.
/// There is no stdin fallback: piped input cannot supply a credential.
pub fn prompt_secret(label: &str) -> Result<String> {
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/dev/tty")
        .map_err(|_| Error::new("TerminalRequired"))?;
    if !tty.metadata()?.file_type().is_char_device() {
        return Err(Error::new("TerminalRequired"));
    }
    prompt_on(&tty, label)
}

fn prompt_on(mut tty: &File, label: &str) -> Result<String> {
    let fd = tty.as_raw_fd();
    // SAFETY: a borrowed valid descriptor; zeroed termios is a valid output buffer.
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: fd is the borrowed descriptor; term has valid storage for the result.
    if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
        return Err(Error::new("TerminalUnavailable"));
    }
    let original = term;
    term.c_lflag &= !(libc::ECHO as libc::tcflag_t);
    // SAFETY: attributes captured from this descriptor; only ECHO changed.
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &term) } != 0 {
        return Err(Error::new("TerminalUnavailable"));
    }
    let guard = EchoGuard { tty, original };
    write!(tty, "{label}")?;
    tty.flush()?;
    let line = read_line(tty);
    drop(guard);
    writeln!(tty)?;
    tty.flush()?;
    parse_secret(&line?)
}

struct EchoGuard<'a> {
    tty: &'a File,
    original: libc::termios,
}
impl Drop for EchoGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: restoring the exact attributes captured before echo was disabled.
        unsafe {
            libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSAFLUSH, &self.original);
        }
    }
}

/// One line, read a byte at a time so nothing past it is consumed.
fn read_line(mut tty: &File) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.last() != Some(&b'\n') {
        if line.len() > MAX_SECRET {
            return Err(Error::new("CredentialLimit"));
        }
        match tty.read(&mut byte) {
            Ok(0) => return Err(Error::new("IncompleteSetupInput")),
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == ErrorKind::Interrupted => cancel::check(&cancel::CANCELLED)?,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(line)
}

fn parse_secret(line: &[u8]) -> Result<String> {
    let text = line
        .strip_suffix(b"\n")
        .ok_or(Error::new("IncompleteSetupInput"))?;
    let text = std::str::from_utf8(text).map_err(|_| Error::new("InvalidUtf8"))?;
    if text.len() > MAX_SECRET {
        return Err(Error::new("CredentialLimit"));
    }
    auth::token(text)?;
    Ok(text.into())
}

/// Store one prompted API key, bound to an endpoint origin, under a name.
/// No provider is contacted, so the key is stored unvalidated; re-running
/// replaces it.
pub fn add(
    out: &mut dyn Write,
    secret: &mut dyn FnMut(&str) -> Result<String>,
    name: &str,
    endpoint: &str,
    dir: &Path,
) -> Result<()> {
    if !valid_name(name) {
        return Err(Error::new("InvalidCredentialSource"));
    }
    config::credential_endpoint(endpoint)?;
    // An unreadable store fails before the user types a key.
    if dir.is_dir() {
        load(&Store::open(dir, false, &cancel::CANCELLED)?)?;
    }
    writeln!(
        out,
        "Storing an API key in {} as {name} for {endpoint}; configuration, sessions, and logs never contain it.",
        dir.display()
    )?;
    let key = secret("API key (input hidden): ")?;
    insert(
        &Store::open(dir, true, &cancel::CANCELLED)?,
        name,
        &key,
        endpoint,
    )?;
    writeln!(out, "Stored API key for {name}.")?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    const KEY: &str = "sk-or-synthetic-secret";
    const ENDPOINT: &str = "https://provider.invalid/v1/chat/completions";
    fn open(path: &Path, create: bool) -> Result<Store> {
        Store::open(path, create, &cancel::CANCELLED)
    }
    fn key_of(path: &Path, name: &str, endpoint: &str) -> Result<String> {
        key(path, name, endpoint, &cancel::CANCELLED)
    }

    #[test]
    fn store_roundtrip_is_private_atomic_and_bound_to_an_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state/harness/credentials");
        assert_eq!(
            key_of(&path, "or", ENDPOINT).unwrap_err().name(),
            "MissingCredential"
        );
        insert(&open(&path, true).unwrap(), "or", KEY, ENDPOINT).unwrap();
        assert_eq!(
            key_of(&path, "or", "https://provider.invalid/other").unwrap(),
            KEY
        );
        assert_eq!(
            key_of(&path, "other", ENDPOINT).unwrap_err().name(),
            "MissingCredential"
        );
        assert_eq!(
            key_of(&path, "or", "https://elsewhere.invalid/v1")
                .unwrap_err()
                .name(),
            "CredentialEndpointMismatch"
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o700);
        let file = fs::metadata(path.join(STORE_FILE)).unwrap();
        assert_eq!((file.mode() & 0o7777, file.nlink()), (0o600, 1));
        let names: Vec<_> = fs::read_dir(&path)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(!names.iter().any(|n| n.to_string_lossy().ends_with(".tmp")));
        insert(
            &open(&path, false).unwrap(),
            "or",
            "sk-or-synthetic-second",
            ENDPOINT,
        )
        .unwrap();
        assert_eq!(
            key_of(&path, "or", ENDPOINT).unwrap(),
            "sk-or-synthetic-second"
        );
    }

    #[test]
    fn invalid_names_keys_endpoints_and_records_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("credentials");
        let store = open(&path, true).unwrap();
        for name in ["", ".hidden", "has space", "has/slash"] {
            assert!(insert(&store, name, KEY, ENDPOINT).is_err());
        }
        for key in ["", "has space", "has\nnewline"] {
            assert!(insert(&store, "or", key, ENDPOINT).is_err());
        }
        for endpoint in [
            "",
            "not a url",
            "ftp://provider.invalid/v1",
            "https://user@provider.invalid/v1",
            "https://provider.invalid/v1?query=1",
            "http://provider.invalid/v1",
        ] {
            assert!(insert(&store, "or", KEY, endpoint).is_err());
        }
        let write = |record: &[u8]| {
            fs::write(path.join(STORE_FILE), record).unwrap();
            fs::set_permissions(path.join(STORE_FILE), fs::Permissions::from_mode(0o600)).unwrap();
        };
        for record in [
            br#"{"version":2,"providers":{"or":{"key":"sk-or-synthetic"}},"extra":1}"#.as_slice(),
            br#"{"version":2,"providers":{"or":{"key":"sk-or-synthetic"},"or":{"key":"x"}}}"#,
            br#"{"version":2,"providers":{"bad name":{"key":"sk","endpoint":"https://a.invalid"}}}"#,
            br#"{"version":2,"providers":{"or":{"key":"sk-or-synthetic"}}}"#,
            br#"{"version":2,"providers":{"or":{"key":"sk","endpoint":"http://provider.invalid/v1"}}}"#,
            br#"{"version":2,"providers":{"or":{"key":"sk","endpoint":"not a url"}}}"#,
            br#"{"version":2,"providers":{"or":{"key":"has space","endpoint":"https://a.invalid"}}}"#,
        ] {
            write(record);
            assert_eq!(load(&store).err().unwrap().name(), "InvalidCredentialStore");
        }
        for record in [
            br#"{"version":1,"providers":{}}"#.as_slice(),
            br#"{"version":3}"#,
        ] {
            write(record);
            assert_eq!(
                load(&store).err().unwrap().name(),
                "UnsupportedCredentialStore"
            );
        }
    }

    #[test]
    fn secret_lines_are_strict() {
        assert_eq!(
            parse_secret(b"sk-or-synthetic\n").unwrap(),
            "sk-or-synthetic"
        );
        for line in [
            b"sk-or-synthetic".as_slice(),
            b"\n",
            b"has space\n",
            b"tab\tkey\n",
            b"nul\0key\n",
        ] {
            assert!(parse_secret(line).is_err());
        }
        assert!(parse_secret(&[b'a'; MAX_SECRET + 1]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prompt_disables_echo_and_restores_it() {
        use std::os::fd::FromRawFd;
        const SECRET: &str = "sk-or-synthetic";
        // SAFETY: posix_openpt takes only constant flags and returns a fresh descriptor.
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        if master_fd < 0 {
            return;
        }
        // SAFETY: master_fd is the valid descriptor just returned.
        let ready = unsafe { libc::grantpt(master_fd) == 0 && libc::unlockpt(master_fd) == 0 };
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: name is a writable buffer of the given length.
        let named =
            ready && unsafe { libc::ptsname_r(master_fd, name.as_mut_ptr(), name.len()) } == 0;
        if !named {
            // SAFETY: closing the owned descriptor exactly once on this path.
            unsafe { libc::close(master_fd) };
            return;
        }
        // SAFETY: ptsname_r wrote a NUL-terminated path into name.
        let slave_name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_string_lossy();
        let slave = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(slave_name.as_ref())
            .unwrap();
        // SAFETY: master_fd is a valid descriptor not owned elsewhere.
        let mut master = unsafe { File::from_raw_fd(master_fd) };
        let reader = std::thread::spawn(move || prompt_on(&slave, "Secret: "));
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        while !seen.windows(8).any(|window| window == b"Secret: ") {
            let read = master.read(&mut buf).unwrap();
            seen.extend_from_slice(&buf[..read]);
        }
        master.write_all(format!("{SECRET}\n").as_bytes()).unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), SECRET);
        loop {
            match master.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(read) => seen.extend_from_slice(&buf[..read]),
            }
        }
        assert!(
            !String::from_utf8_lossy(&seen).contains(SECRET),
            "the terminal echoed the secret"
        );
    }

    #[test]
    fn add_keeps_the_key_out_of_output_and_checks_everything_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("credentials");
        let mut out = Vec::new();
        add(
            &mut out,
            &mut |_| Ok(KEY.into()),
            "provider",
            ENDPOINT,
            &dir,
        )
        .unwrap();
        assert!(!String::from_utf8_lossy(&out).contains(KEY));
        assert_eq!(key_of(&dir, "provider", ENDPOINT).unwrap(), KEY);
        let mut asked = false;
        let mut secret = |_: &str| {
            asked = true;
            Ok(KEY.to_string())
        };
        let plain = "http://provider.invalid/v1/chat/completions";
        let mut add = |name, endpoint| add(&mut Vec::new(), &mut secret, name, endpoint, &dir);
        assert_eq!(
            add("bad name", ENDPOINT).unwrap_err().name(),
            "InvalidCredentialSource"
        );
        assert_eq!(
            add("provider", plain).unwrap_err().name(),
            "PlaintextCredentialsNotAllowed"
        );
        fs::write(dir.join(STORE_FILE), br#"{"version":1,"providers":{}}"#).unwrap();
        assert_eq!(
            add("provider", ENDPOINT).unwrap_err().name(),
            "UnsupportedCredentialStore"
        );
        assert!(!asked);
    }
}
