//! The profile, effort, and working directory the terminal UI used last, so
//! the next start can repeat them. Best effort: a missing or damaged file is
//! simply no memory.
use crate::{
    config::valid_name,
    error::{Error, Result},
    file::{self, Directory, Open},
    json,
    wire::Effort,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;
/// A record this small, with room for the newline the writer adds.
const LIMIT: usize = 4096;

/// What the next start repeats. One file, shared by every configuration: a
/// remembered profile only decides a configuration that is ambiguous, and a
/// remembered working directory only fills in when the configuration names
/// none, so no two files can disagree about either.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Last {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Where `:cd` last moved the working directory, absolute; a start in a
    /// directory the configuration does not fix reopens here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}
impl Default for Last {
    fn default() -> Self {
        Self {
            version: VERSION,
            profile: None,
            effort: None,
            cwd: None,
        }
    }
}
impl Last {
    pub fn new(profile: Option<String>, effort: Option<Effort>, cwd: Option<PathBuf>) -> Self {
        Self {
            version: VERSION,
            profile,
            effort,
            cwd,
        }
    }
    fn validate(&self) -> Result<()> {
        if self.version != VERSION
            || self
                .profile
                .as_deref()
                .is_some_and(|name| !valid_name(name))
            || self
                .cwd
                .as_deref()
                .is_some_and(|cwd| cwd.as_os_str().is_empty() || !cwd.is_absolute())
        {
            return Err(Error::new("InvalidLast"));
        }
        Ok(())
    }
    /// The record at `path`, or nothing. A convenience, never a gate: a
    /// damaged or unreadable file must not stop a start.
    pub fn load(path: &Path) -> Self {
        Self::read(path).unwrap_or_default()
    }
    /// A read never creates anything, so a start with no store yet leaves no
    /// directory behind.
    fn read(path: &Path) -> Result<Self> {
        let (parent, name) = parts(path)?;
        let name = name.to_str().ok_or(Error::new("InvalidPath"))?;
        let dir = Directory::open(parent)?;
        let bytes = file::read_all(dir.file(name, Open::Read)?, LIMIT)?;
        let last: Self = json::parse(&bytes)?;
        last.validate()?;
        Ok(last)
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let (parent, name) = parts(path)?;
        file::create_dir(parent)?;
        let name = name.to_str().ok_or(Error::new("InvalidPath"))?;
        file::replace(
            &Directory::open(parent)?,
            name,
            &json::encode(self, LIMIT - 1)?,
        )
    }
}
/// The record's parent directory, and its file name as bytes; neither is
/// created or checked here.
fn parts(path: &Path) -> Result<(&Path, &std::ffi::OsStr)> {
    let name = path.file_name().ok_or(Error::new("InvalidPath"))?;
    let parent = path.parent().ok_or(Error::new("InvalidPath"))?;
    Ok((parent, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::tempdir;
    use std::fs;

    #[test]
    fn a_record_round_trips_and_an_absent_one_is_empty() {
        let tmp = tempdir();
        let path = tmp.path().join("state/lh/last.json");
        assert_eq!(Last::load(&path), Last::default());
        let last = Last::new(
            Some("work".into()),
            Some(Effort::High),
            Some(PathBuf::from("/tmp")),
        );
        last.save(&path).unwrap();
        assert_eq!(Last::load(&path), last);
        let bytes = fs::read_to_string(&path).unwrap();
        assert_eq!(
            bytes,
            "{\"version\":1,\"profile\":\"work\",\"effort\":\"high\",\"cwd\":\"/tmp\"}\n"
        );
        // Every field but the version is optional.
        Last::new(None, Some(Effort::Default), None)
            .save(&path)
            .unwrap();
        assert_eq!(
            Last::load(&path),
            Last::new(None, Some(Effort::Default), None)
        );
        Last::new(Some("a".into()), None, None).save(&path).unwrap();
        assert_eq!(Last::load(&path).profile.as_deref(), Some("a"));
        assert_eq!(Last::load(&path).effort, None);
        assert_eq!(Last::load(&path).cwd, None);
    }

    #[test]
    fn a_damaged_or_foreign_record_is_no_memory() {
        let tmp = tempdir();
        let dir = tmp.path().join("state/lh");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("last.json");
        for bytes in [
            "",
            "not json",
            "{}",
            "{\"version\":2,\"profile\":\"a\"}",
            "{\"version\":1,\"profile\":\"a\",\"extra\":1}",
            "{\"version\":1,\"profile\":\"\"}",
            "{\"version\":1,\"profile\":\".hidden\"}",
            "{\"version\":1,\"effort\":\"enormous\"}",
            "{\"version\":1,\"cwd\":\"\"}",
            "{\"version\":1,\"cwd\":\"relative/dir\"}",
        ] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(Last::load(&path), Last::default(), "{bytes:?}");
        }
        // Private permissions are part of the store, not a suggestion.
        fs::write(&path, "{\"version\":1,\"profile\":\"a\"}").unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        assert_eq!(Last::load(&path), Last::default());
        // A record longer than the bound is no memory either.
        fs::write(&path, "x".repeat(LIMIT + 1)).unwrap();
        assert_eq!(Last::load(&path), Last::default());
    }

    #[test]
    fn a_saved_record_always_loads() {
        let tmp = tempdir();
        let path = tmp.path().join("last.json");
        for profile in [None, Some("GLM 5.3 Flash".to_owned())] {
            let last = Last::new(profile, Some(Effort::XHigh), Some(PathBuf::from("/x")));
            last.save(&path).unwrap();
            assert_eq!(Last::load(&path), last);
        }
    }
}
