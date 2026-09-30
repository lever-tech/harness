//! Private API-key store and hidden terminal capture. A stored credential binds
//! one key to one endpoint origin; keys never reach config, sessions, logs, or
//! argv. One cooperating writer holds the store lock.
use crate::{
    auth,
    cancel::{self, Flag},
    config,
    error::{Error, Result},
    json,
    private::{self, Directory},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt},
    },
    path::Path,
    time::{Duration, Instant},
};

pub const STORE_FILE: &str = "keys.json";
pub const STORE_LIMIT: usize = 64 * 1024;
const MAX_PROVIDERS: usize = 64;
const MAX_NAME: usize = 64;
const MAX_SECRET: usize = 4096;
const LOCK_WAIT: Duration = Duration::from_secs(2);

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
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

impl Default for Keys {
    fn default() -> Self {
        Self {
            version: 2,
            providers: BTreeMap::new(),
        }
    }
}

impl Keys {
    fn validate(&self) -> Result<()> {
        if self.version != 2 {
            return Err(Error::new("UnsupportedCredentialStore"));
        }
        if self.providers.len() > MAX_PROVIDERS {
            return Err(Error::new("InvalidCredentialStore"));
        }
        for (name, entry) in &self.providers {
            if !valid_name(name) || config::credential_endpoint(&entry.endpoint).is_err() {
                return Err(Error::new("InvalidCredentialStore"));
            }
            auth::token(&entry.key)?;
        }
        Ok(())
    }
}

pub struct Store {
    dir: Directory,
    _lock: File,
}

impl Store {
    pub fn open(path: &Path, create: bool, flag: &Flag) -> Result<Self> {
        cancel::check(flag)?;
        if create {
            let parent = path.parent().ok_or(Error::new("InvalidPath"))?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let dir = Directory::open(path)?;
        let lock = match dir.file("lock", create, true) {
            Ok(file) => file,
            Err(e) if create && e.name() == "PathAlreadyExists" => dir.file("lock", false, true)?,
            Err(e) => return Err(e),
        };
        let deadline = Instant::now() + LOCK_WAIT;
        while !private::lock(&lock, true)? {
            if Instant::now() >= deadline {
                return Err(Error::new("CredentialStoreBusy"));
            }
            cancel::sleep(flag, Duration::from_millis(5))?;
        }
        cancel::check(flag)?;
        Ok(Self { dir, _lock: lock })
    }

    fn load(&self) -> Result<Keys> {
        let file = match self.dir.file(STORE_FILE, false, false) {
            Ok(file) => file,
            Err(e) if e.name() == "FileNotFound" => return Ok(Keys::default()),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take((STORE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > STORE_LIMIT {
            return Err(Error::new("CredentialLimit"));
        }
        let keys: Keys = json::parse(&bytes).map_err(|_| Error::new("InvalidCredentialStore"))?;
        keys.validate()?;
        Ok(keys)
    }

    fn save(&self, keys: &Keys) -> Result<()> {
        keys.validate()?;
        let bytes = json::encode(keys, STORE_LIMIT - 1)?;
        let name = format!("keys-{}.tmp", auth::random()?);
        let mut file = self.dir.file(&name, true, true)?;
        let result: Result<()> = (|| {
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            self.dir.rename(&name, STORE_FILE)?;
            self.dir.sync()
        })();
        let _ = self.dir.remove(&name);
        result
    }

    pub fn insert(&self, name: &str, key: &str, endpoint: &str) -> Result<()> {
        if !valid_name(name) {
            return Err(Error::new("InvalidCredentialStore"));
        }
        auth::token(key)?;
        config::credential_endpoint(endpoint)?;
        let mut keys = self.load()?;
        keys.providers.insert(
            name.into(),
            Entry {
                key: key.into(),
                endpoint: endpoint.into(),
            },
        );
        self.save(&keys)
    }

    pub fn key(&self, name: &str) -> Result<String> {
        if !valid_name(name) {
            return Err(Error::new("InvalidCredentialStore"));
        }
        self.load()?
            .providers
            .remove(name)
            .map(|entry| entry.key)
            .ok_or(Error::new("MissingCredential"))
    }

    pub fn endpoint(&self, name: &str) -> Result<String> {
        if !valid_name(name) {
            return Err(Error::new("InvalidCredentialStore"));
        }
        self.load()?
            .providers
            .remove(name)
            .map(|entry| entry.endpoint)
            .ok_or(Error::new("MissingCredential"))
    }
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

fn prompt_on(tty: &File, label: &str) -> Result<String> {
    let mut tty = tty;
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
    let line = line?;
    writeln!(tty)?;
    tty.flush()?;
    parse_secret(&line)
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

fn read_line(tty: &File) -> Result<Vec<u8>> {
    let mut tty = tty;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match tty.read(&mut byte) {
            Ok(0) => return Err(Error::new("IncompleteSetupInput")),
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(line);
                }
                if line.len() > MAX_SECRET {
                    return Err(Error::new("CredentialLimit"));
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                cancel::check(&cancel::CANCELLED)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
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

/// Store one prompted API key bound to an endpoint origin under a name in the
/// private credential store. No provider is contacted, so the key is stored
/// unvalidated; re-running replaces the stored key.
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
    let replaced = if dir.is_dir() {
        match Store::open(dir, false, &cancel::CANCELLED)?.key(name) {
            Ok(_) => true,
            Err(error) if error.name() == "MissingCredential" => false,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    writeln!(
        out,
        "Storing an API key in {} as {name} for {endpoint}; configuration, sessions, and logs never contain it.",
        dir.display()
    )?;
    let mut key = None;
    for attempt in 1..=3 {
        match secret("API key (input hidden): ") {
            Ok(candidate) => {
                key = Some(candidate);
                break;
            }
            Err(error) if error.name() == "InvalidCredential" && attempt < 3 => {
                writeln!(out, "That key is not usable; try again.")?;
                out.flush()?;
            }
            Err(error) => return Err(error),
        }
    }
    let key = key.ok_or(Error::new("InvalidCredential"))?;
    let store = Store::open(dir, true, &cancel::CANCELLED)?;
    store.insert(name, &key, endpoint)?;
    writeln!(
        out,
        "{} API key for {name}.",
        if replaced { "Replaced" } else { "Stored" }
    )?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::tempdir;

    const KEY: &str = "sk-or-synthetic-secret";
    const ENDPOINT: &str = "https://provider.invalid/v1/chat/completions";

    #[test]
    fn store_roundtrip_is_private_and_atomic() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("state/harness/credentials");
        let store = Store::open(&path, true, &cancel::CANCELLED).unwrap();
        store.insert("openrouter", KEY, ENDPOINT).unwrap();
        assert_eq!(store.key("openrouter").unwrap(), KEY);
        assert_eq!(store.endpoint("openrouter").unwrap(), ENDPOINT);
        drop(store);
        let dir = fs::metadata(&path).unwrap();
        assert_eq!(dir.mode() & 0o7777, 0o700);
        let file = fs::metadata(path.join(STORE_FILE)).unwrap();
        assert_eq!(file.mode() & 0o7777, 0o600);
        assert_eq!(file.nlink(), 1);
        assert_eq!(
            fs::read_dir(&path)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count(),
            0
        );
        let reopened = Store::open(&path, false, &cancel::CANCELLED).unwrap();
        assert_eq!(reopened.key("openrouter").unwrap(), KEY);
        assert_eq!(reopened.endpoint("openrouter").unwrap(), ENDPOINT);
        reopened
            .insert("openrouter", "sk-or-synthetic-second", ENDPOINT)
            .unwrap();
        assert_eq!(
            reopened.key("openrouter").unwrap(),
            "sk-or-synthetic-second"
        );
    }

    #[test]
    fn missing_store_and_missing_provider_are_distinct() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("credentials");
        assert_eq!(
            Store::open(&path, false, &cancel::CANCELLED)
                .err()
                .unwrap()
                .name(),
            "FileNotFound"
        );
        let store = Store::open(&path, true, &cancel::CANCELLED).unwrap();
        assert_eq!(
            store.key("openrouter").err().unwrap().name(),
            "MissingCredential"
        );
        assert_eq!(
            store.endpoint("openrouter").err().unwrap().name(),
            "MissingCredential"
        );
    }

    #[test]
    fn invalid_names_keys_endpoints_and_records_are_rejected() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("credentials");
        let store = Store::open(&path, true, &cancel::CANCELLED).unwrap();
        for name in ["", ".hidden", "has space", "has/slash"] {
            assert!(store.insert(name, KEY, ENDPOINT).is_err());
            assert!(store.key(name).is_err());
            assert!(store.endpoint(name).is_err());
        }
        for key in ["", "has space", "has\nnewline"] {
            assert!(store.insert("openrouter", key, ENDPOINT).is_err());
        }
        for endpoint in [
            "",
            "not a url",
            "ftp://provider.invalid/v1",
            "https://user@provider.invalid/v1",
            "https://provider.invalid/v1?query=1",
            "http://provider.invalid/v1",
        ] {
            assert!(store.insert("openrouter", KEY, endpoint).is_err());
        }
        for record in [
            br#"{"version":2,"providers":{"openrouter":{"key":"sk-or-synthetic"}},"extra":1}"#.as_slice(),
            br#"{"version":2,"providers":{"openrouter":{"key":"sk-or-synthetic"},"openrouter":{"key":"x"}}}"#,
            br#"{"version":2,"providers":{"bad name":{"key":"sk-or-synthetic"}}}"#,
            br#"{"version":2,"providers":{"openrouter":{"key":"sk-or-synthetic"}}}"#,
            br#"{"version":2,"providers":{"openrouter":{"key":"sk-or-synthetic","endpoint":"http://provider.invalid/v1"}}}"#,
            br#"{"version":2,"providers":{"openrouter":{"key":"sk-or-synthetic","endpoint":"not a url"}}}"#,
        ] {
            fs::write(path.join(STORE_FILE), record).unwrap();
            fs::set_permissions(path.join(STORE_FILE), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(store.load().err().unwrap().name(), "InvalidCredentialStore");
        }
        for record in [
            br#"{"version":1,"providers":{}}"#.as_slice(),
            br#"{"version":3,"providers":{}}"#,
        ] {
            fs::write(path.join(STORE_FILE), record).unwrap();
            fs::set_permissions(path.join(STORE_FILE), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                store.load().err().unwrap().name(),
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
        let long = vec![b'a'; MAX_SECRET + 1];
        assert!(parse_secret(&long).is_err());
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
    fn add_retries_keeps_the_key_out_of_output_and_replaces() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("credentials");
        let mut attempts = 0;
        let mut secret = |_: &str| {
            attempts += 1;
            if attempts == 1 {
                Err(Error::new("InvalidCredential"))
            } else {
                Ok("sk-synthetic-secret".to_string())
            }
        };
        let mut out = Vec::new();
        add(&mut out, &mut secret, "provider", ENDPOINT, &dir).unwrap();
        assert_eq!(attempts, 2);
        assert!(!out.windows(7).any(|window| window == b"sk-synt"));
        let store = Store::open(&dir, false, &cancel::CANCELLED).unwrap();
        assert_eq!(store.key("provider").unwrap(), "sk-synthetic-secret");
        assert_eq!(store.endpoint("provider").unwrap(), ENDPOINT);
        drop(store);

        let mut replaced = |_: &str| Ok("sk-synthetic-second".to_string());
        let mut out = Vec::new();
        add(&mut out, &mut replaced, "provider", ENDPOINT, &dir).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Replaced"));
        let store = Store::open(&dir, false, &cancel::CANCELLED).unwrap();
        assert_eq!(store.key("provider").unwrap(), "sk-synthetic-second");
    }

    #[test]
    fn add_rejects_invalid_names_and_plaintext_endpoints_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("credentials");
        let mut asked = false;
        let mut secret = |_: &str| {
            asked = true;
            Ok("sk-synthetic-secret".to_string())
        };
        assert_eq!(
            add(&mut Vec::new(), &mut secret, "bad name", ENDPOINT, &dir)
                .err()
                .unwrap()
                .name(),
            "InvalidCredentialSource"
        );
        assert_eq!(
            add(
                &mut Vec::new(),
                &mut secret,
                "provider",
                "http://provider.invalid/v1/chat/completions",
                &dir,
            )
            .err()
            .unwrap()
            .name(),
            "PlaintextCredentialsNotAllowed"
        );
        assert!(!asked);
        assert!(!dir.exists());
    }

    #[test]
    fn add_rejects_an_incompatible_store_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("credentials");
        drop(Store::open(&dir, true, &cancel::CANCELLED).unwrap());
        let store_file = dir.join(STORE_FILE);
        fs::write(&store_file, br#"{"version":1,"providers":{}}"#).unwrap();
        fs::set_permissions(&store_file, fs::Permissions::from_mode(0o600)).unwrap();
        let mut asked = false;
        let mut secret = |_: &str| {
            asked = true;
            Ok("sk-synthetic-secret".to_string())
        };
        assert_eq!(
            add(&mut Vec::new(), &mut secret, "provider", ENDPOINT, &dir)
                .err()
                .unwrap()
                .name(),
            "UnsupportedCredentialStore"
        );
        assert!(!asked);
    }
}
