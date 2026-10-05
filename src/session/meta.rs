//! The record that names a session and says when it began. It lives beside
//! the log, never in it: a name is a label that may change, and listing many
//! sessions reads one small file each. Best effort, like `last.json`: a
//! damaged record is no name.
use crate::{
    config::valid_name,
    error::{Error, Result},
    file::{self, Directory, Open},
    json,
};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const VERSION: u32 = 1;
const METADATA: &str = "meta.json";
/// A record this small, with room for the newline the writer adds.
const LIMIT: usize = 4096;

/// What the user calls a session, and when it began. An absent name or date
/// is unknown: a session that started before its record existed has neither.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<u64>,
}
impl Meta {
    /// The record of the session at `path`. A missing, foreign, or damaged
    /// one is `None`, and only ever a label: nothing else reads this.
    pub fn load(path: &Path) -> Option<Self> {
        Self::read(path).ok()
    }
    /// Start the record of a session that begins now. A record that is
    /// already there is kept whole: the name written in the meantime, and
    /// the date of the first creation, both outrank a stray later call.
    pub fn begin(path: &Path) -> Result<()> {
        if Self::load(path).is_some() {
            return Ok(());
        }
        let meta = Self {
            version: VERSION,
            name: None,
            created_ms: Some(now()),
        };
        meta.save(path)
    }
    /// Whether `name` may be written: a label shown as written, like a
    /// profile name. Checked wherever one is taken, so no name is ever
    /// shown or saved that the record would not load back.
    pub fn check_name(name: &str) -> Result<()> {
        match valid_name(name) {
            true => Ok(()),
            false => Err(Error::new("InvalidName")),
        }
    }
    /// Write `name` for the session at `path`, keeping when it began;
    /// `None` clears the name. A session that has no date yet keeps none.
    pub fn set_name(path: &Path, name: Option<&str>) -> Result<()> {
        if let Some(name) = name {
            Self::check_name(name)?;
        }
        let meta = Self {
            version: VERSION,
            name: name.map(str::to_owned),
            created_ms: Self::load(path).and_then(|meta| meta.created_ms),
        };
        meta.save(path)
    }
    fn read(path: &Path) -> Result<Self> {
        let dir = Directory::open(path)?;
        let bytes = file::read_all(dir.file(METADATA, Open::Read)?, LIMIT)?;
        let meta: Self = json::parse(&bytes)?;
        meta.validate()?;
        Ok(meta)
    }
    fn validate(&self) -> Result<()> {
        let name_valid = self.name.as_deref().is_none_or(valid_name);
        if self.version != VERSION || !name_valid || self.created_ms == Some(0) {
            return Err(Error::new("InvalidSessionMeta"));
        }
        Ok(())
    }
    fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        // The session's own private directory, never created here: a name
        // belongs to a session, and writing one must not start one.
        let dir = Directory::open(path)?;
        file::replace(&dir, METADATA, &json::encode(self, LIMIT - 1)?)
    }
}
/// The wall clock in unix milliseconds.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::tempdir;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    /// A private session directory, the kind `begin` and `set_name` write in.
    fn session(tmp: &crate::test_support::TempDir, name: &str) -> PathBuf {
        let path = tmp.path().join(name);
        file::create_dir(&path).unwrap();
        path
    }
    fn write_private(path: &Path, bytes: &str) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn a_name_round_trips_and_keeps_the_start() {
        let tmp = tempdir();
        let path = session(&tmp, "sessions/one");
        assert_eq!(Meta::load(&path), None, "no session yet");
        Meta::begin(&path).unwrap();
        let begun = Meta::load(&path).unwrap();
        assert_eq!(begun.name, None);
        assert!(begun.created_ms.is_some_and(|ms| ms > 0), "{begun:?}");
        Meta::set_name(&path, Some("parser")).unwrap();
        let named = Meta::load(&path).unwrap();
        assert_eq!(named.name.as_deref(), Some("parser"));
        assert_eq!(
            named.created_ms, begun.created_ms,
            "a rename keeps the start"
        );
        // Clearing keeps the record, and the date with it.
        Meta::set_name(&path, None).unwrap();
        assert_eq!(Meta::load(&path), Some(begun));
        // A session that began before the record did keeps no date.
        let old = session(&tmp, "sessions/two");
        Meta::set_name(&old, Some("docs")).unwrap();
        let meta = Meta::load(&old).unwrap();
        assert_eq!(meta.name.as_deref(), Some("docs"));
        assert_eq!(meta.created_ms, None);
    }

    #[test]
    fn beginning_again_keeps_the_name_and_the_first_date() {
        let tmp = tempdir();
        let path = session(&tmp, "sessions/one");
        Meta::begin(&path).unwrap();
        let begun = Meta::load(&path).unwrap();
        Meta::set_name(&path, Some("keep")).unwrap();
        Meta::begin(&path).unwrap();
        let again = Meta::load(&path).unwrap();
        assert_eq!(again.name.as_deref(), Some("keep"));
        assert_eq!(again.created_ms, begun.created_ms);
    }

    #[test]
    fn a_bad_name_is_refused_before_it_is_written() {
        let tmp = tempdir();
        let path = session(&tmp, "sessions/one");
        Meta::begin(&path).unwrap();
        for bad in ["", ".hidden", " trailing", "leading ", "over\nline"] {
            assert_eq!(
                Meta::set_name(&path, Some(bad)).unwrap_err().name(),
                "InvalidName",
                "{bad:?}"
            );
        }
        // The record still holds no name.
        assert_eq!(Meta::load(&path).unwrap().name, None);
    }

    #[test]
    fn writing_never_creates_the_session() {
        let tmp = tempdir();
        let path = tmp.path().join("sessions/one");
        assert!(Meta::begin(&path).is_err());
        assert!(Meta::set_name(&path, Some("a")).is_err());
        assert!(!path.exists(), "a name must not start a session");
    }

    #[test]
    fn a_written_record_always_loads() {
        let tmp = tempdir();
        let path = session(&tmp, "sessions/one");
        for name in [None, Some("MiMo V2.6 Pro [EXPENSIVE]")] {
            Meta::set_name(&path, name).unwrap();
            assert_eq!(Meta::load(&path).unwrap().name.as_deref(), name);
        }
    }

    #[test]
    fn a_damaged_foreign_or_public_record_is_no_name() {
        let tmp = tempdir();
        let path = session(&tmp, "sessions/one");
        let meta = path.join(METADATA);
        for bytes in [
            "",
            "not json",
            "{}",
            "{\"version\":2,\"name\":\"a\"}",
            "{\"version\":1,\"name\":\"a\",\"extra\":1}",
            "{\"version\":1,\"name\":\"\"}",
            "{\"version\":1,\"name\":\".hidden\"}",
            "{\"version\":1,\"name\":\"a \"}",
            "{\"version\":1,\"created_ms\":0}",
        ] {
            write_private(&meta, bytes);
            assert_eq!(Meta::load(&path), None, "{bytes:?}");
        }
        write_private(&meta, "{\"version\":1,\"name\":\"a\"}");
        assert_eq!(Meta::load(&path).unwrap().name.as_deref(), Some("a"));
        // Permissions are part of the store, not a suggestion.
        fs::set_permissions(&meta, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(Meta::load(&path), None);
        // A record longer than the bound is no name either.
        write_private(&meta, &"x".repeat(LIMIT + 1));
        assert_eq!(Meta::load(&path), None);
        // A directory cannot be read as a record.
        fs::remove_file(&meta).unwrap();
        file::create_dir(&meta).unwrap();
        assert_eq!(Meta::load(&path), None);
    }
}
