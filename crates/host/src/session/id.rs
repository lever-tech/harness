//! Session ids: new ones, and the session an id names.
use crate::error::PathLabel;
use lh_core::error::{Error, Result};
use std::path::{Path, PathBuf};

/// Crockford's base32, lowercase: digits and letters but i, l, o, and u.
const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// A new session id: 8 characters of `ALPHABET`, 40 random bits.
pub fn new_id() -> Result<String> {
    let mut bytes = [0u8; 8];
    crate::file::fill(&mut bytes)?;
    let symbol = |b: &u8| char::from(ALPHABET[usize::from(b & 31)]);
    Ok(bytes.iter().map(symbol).collect())
}

/// A session id: one or more `/`-separated plain directory names, the
/// first under the sessions root; a child's is `PARENT/NAME`. Never a path.
pub fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && (id.split('/')).all(|part| !matches!(part, "" | "." | "..") && !part.contains('\\'))
        && !id.chars().any(char::is_control)
}

/// The session `id` names under `sessions`: each part by its exact name; the
/// first part may also match lowercased, with i and l read as 1 and o as 0,
/// as a typed id may. A child `PARENT/NAME` is in `PARENT/agents/NAME`.
/// Names are compared here, not by the filesystem, which may ignore case.
/// No prefix matches.
pub fn find(sessions: &Path, id: &str) -> Option<PathBuf> {
    let mut path = sessions.to_owned();
    for (index, part) in id.split('/').enumerate() {
        if index > 0 {
            path = real_dir(path.join("agents"))?;
        }
        let folded = (index == 0).then(|| {
            (part.chars())
                .map(|ch| match ch.to_ascii_lowercase() {
                    'i' | 'l' => '1',
                    'o' => '0',
                    ch => ch,
                })
                .collect::<String>()
        });
        // The exact name wins over the folded one.
        let name = (std::fs::read_dir(&path).ok()?)
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name == part || Some(name) == folded.as_ref())
            .min_by_key(|name| name != part)?;
        path = real_dir(path.join(name))?;
    }
    Some(path)
}

/// Argument syntax, shared with command validation; path prefixes live here only.
pub fn valid_argument(argument: &str) -> bool {
    explicit_path(argument) || valid_id(argument) || lh_core::text::valid_label(argument)
}
fn explicit_path(argument: &str) -> bool {
    ["/", "./", "../", "~/"]
        .iter()
        .any(|prefix| argument.starts_with(prefix))
}

/// A UI or CLI argument: explicit host path, exact/folded id, or unique recorded name.
/// Resolving a path does not create it or claim that it is a valid session.
pub fn locate(sessions: &Path, argument: &str) -> Result<PathBuf> {
    if explicit_path(argument) {
        let path = match argument.strip_prefix("~/") {
            Some(rest) => std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .ok_or(Error::new("HomeUnavailable"))?
                .join(rest),
            None => argument.into(),
        };
        return crate::file::absolute(&path);
    }
    if !valid_argument(argument) {
        return Err(Error::new("InvalidArgument"));
    }
    if valid_id(argument)
        && let Some(path) = find(sessions, argument)
    {
        return Ok(path);
    }
    // Explicit ids win. Labels are exact, case-sensitive recorded names, not
    // prompt previews. Incomplete discovery/settings can hide a duplicate;
    // refuse rather than selecting an arbitrary candidate.
    let inventory = match super::list::inventory(sessions, 64) {
        Ok(inventory) => inventory,
        Err(error) if error.name() == Error::FILE_NOT_FOUND => {
            return Err(Error::new(Error::UNKNOWN_SESSION).path(sessions.join(argument)));
        }
        Err(error) => return Err(error),
    };
    let mut matches = inventory.entries.iter().filter(|entry| {
        entry
            .settings
            .as_ref()
            .and_then(|settings| settings.name.as_deref())
            == Some(argument)
    });
    let found = matches.next();
    if matches.next().is_some() {
        return Err(
            Error::new("AmbiguousSession").with(lh_core::error::Fact::Reason(
                "more than one session has that name; use an exact id or path".into(),
            )),
        );
    }
    if inventory.limited
        || inventory.hidden != 0
        || inventory.unavailable != 0
        || inventory.entries.iter().any(|entry| !entry.settings_known)
    {
        return Err(
            Error::new("SessionLookupIncomplete").with(lh_core::error::Fact::Reason(
                "bounded name lookup is incomplete; use an exact id or path".into(),
            )),
        );
    }
    found
        .map(|entry| entry.path.clone())
        .ok_or_else(|| Error::new(Error::UNKNOWN_SESSION).path(sessions.join(argument)))
}

/// The id of the session at `path` under `sessions`: its directory's name,
/// after its parents' for a child in `PARENT/agents/NAME`. Outside
/// `sessions`, `agents` is an ordinary name and the id is the name alone.
pub fn id(sessions: &Path, path: &Path) -> String {
    under(sessions, path).unwrap_or_else(|| {
        (path.file_name()).map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    })
}
/// What `--session` opens the session at `path` by: its id under
/// `sessions`, else the path itself.
pub fn argument(sessions: Option<&Path>, path: &Path) -> String {
    (sessions.and_then(|sessions| under(sessions, path)))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}
/// Whether `path` is a session or a child session under `sessions`, each
/// component a real directory: lh made it there, so its files are lh's to
/// delete with it. A link is never followed.
pub fn under_root(sessions: &Path, path: &Path) -> bool {
    under(sessions, path).is_some() && real_components(sessions, path)
}
/// Whether each component of `path` under `sessions`, the last included, is a
/// directory rather than a link.
fn real_components(sessions: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(sessions) else {
        return false;
    };
    let mut at = sessions.to_owned();
    (rel.components()).all(|part| {
        at.push(part);
        std::fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_dir())
    })
}
/// The id that `find` maps to `path`, if `path` is a session or a child
/// under `sessions`.
fn under(sessions: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(sessions).ok()?;
    let parts: Vec<String> = (rel.components())
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    let child = parts.len() % 2 == 1 && (parts.iter().skip(1).step_by(2)).all(|p| p == "agents");
    child.then(|| {
        parts
            .iter()
            .step_by(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("/")
    })
}

/// `path` if it is a directory and not a symlink, so a lookup never goes
/// through a link.
fn real_dir(path: PathBuf) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(&path).ok()?;
    meta.is_dir().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn navigation_and_cli_arguments_share_path_and_nested_id_rules() {
        use std::os::unix::fs::DirBuilderExt;
        let tmp = lh_testkit::tempdir();
        let parent = named(tmp.path(), "parent", "lead");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(parent.join("agents"))
            .unwrap();
        let child = named(&parent.join("agents"), "review", "reviewer");
        assert_eq!(locate(tmp.path(), "parent/review").unwrap(), child);
        assert_eq!(locate(tmp.path(), child.to_str().unwrap()).unwrap(), child);
        assert_eq!(
            locate(tmp.path(), "parent/unknown").unwrap_err().name(),
            "UnknownSession"
        );
        for invalid in ["..", "parent/\nreview", "parent/\0review"] {
            assert_eq!(
                locate(tmp.path(), invalid).unwrap_err().name(),
                "InvalidArgument"
            );
        }
        let missing = tmp.path().join("missing");
        assert_eq!(
            locate(tmp.path(), missing.to_str().unwrap()).unwrap(),
            missing
        );
        assert!(!missing.exists());
    }

    fn named(root: &Path, id: &str, name: &str) -> PathBuf {
        use std::io::Write;
        let path = root.join(id);
        let directory = crate::file::Directory::create(&path).unwrap();
        let mut log = directory
            .file(super::super::LOG, crate::file::Open::New)
            .unwrap();
        for record in [
            serde_json::json!({"type":"session","version":crate::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":0}),
            serde_json::json!({"type":"settings","name":name,"profile":"fixture","effort":null,"shell":null}),
        ] {
            serde_json::to_writer(&mut log, &record).unwrap();
            writeln!(log).unwrap();
        }
        path
    }
    #[test]
    fn recorded_names_are_exact_unique_and_bounded_without_hiding_id_matches() {
        let tmp = lh_testkit::tempdir();
        let name = "😀".repeat(64);
        let first = named(tmp.path(), "first", &name);
        assert!(valid_argument(&name));
        assert_eq!(locate(tmp.path(), &name).unwrap(), first);
        named(tmp.path(), "second", "first");
        assert_eq!(
            locate(tmp.path(), "first").unwrap(),
            first,
            "an exact id wins over a label"
        );
        named(tmp.path(), "third", &name);
        assert_eq!(
            locate(tmp.path(), &name).unwrap_err().name(),
            "AmbiguousSession"
        );
    }
    #[test]
    fn a_hidden_candidate_makes_name_resolution_incomplete_not_unique() {
        let tmp = lh_testkit::tempdir();
        for index in 0..65 {
            named(tmp.path(), &format!("id-{index}"), "same name");
        }
        assert_eq!(
            locate(tmp.path(), "not known").unwrap_err().name(),
            "SessionLookupIncomplete"
        );
    }
    #[test]
    fn new_ids_are_short_and_plain() {
        for _ in 0..256 {
            let id = new_id().unwrap();
            assert_eq!(id.len(), 8, "{id}");
            assert!(id.bytes().all(|b| ALPHABET.contains(&b)), "{id}");
            assert!(valid_id(&id));
        }
        assert_eq!(
            ALPHABET
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            32
        );
        assert!(!ALPHABET.iter().any(|b| b"ilou".contains(b)));
    }
    #[test]
    fn a_childs_id_names_its_parents_under_the_root() {
        let root = Path::new("/s");
        assert_eq!(id(root, Path::new("/s/k7m2x9qd")), "k7m2x9qd");
        assert_eq!(
            id(root, Path::new("/s/k7m2x9qd/agents/review")),
            "k7m2x9qd/review"
        );
        assert_eq!(id(root, Path::new("/s/p/agents/a/agents/b")), "p/a/b");
        // A plain directory beside a session's files is a plain session.
        assert_eq!(id(root, Path::new("/s/k7m2x9qd/flat")), "flat");
        assert_eq!(id(root, Path::new("/s/agents/notes")), "notes");
        // Outside the root, `agents` is only a name.
        assert_eq!(id(root, Path::new("/home/agents/notes")), "notes");
        assert_eq!(id(root, Path::new("/tmp/agents")), "agents");
        // `--session` takes the id under the root, else the path.
        let child = Path::new("/s/p/agents/a");
        assert_eq!(argument(Some(root), child), "p/a");
        assert_eq!(argument(None, child), "/s/p/agents/a");
        let elsewhere = Path::new("/home/p/agents/a");
        assert_eq!(argument(Some(root), elsewhere), "/home/p/agents/a");
    }
    #[test]
    fn only_a_real_directory_under_the_root_is_a_session_to_delete() {
        let tmp = lh_testkit::tempdir();
        let (sessions, elsewhere) = (tmp.path().join("sessions"), tmp.path().join("elsewhere"));
        std::fs::create_dir_all(elsewhere.join("agents/child")).unwrap();
        std::fs::create_dir_all(sessions.join("real/agents")).unwrap();
        symlink(&elsewhere, sessions.join("linked")).unwrap();
        symlink(
            elsewhere.join("agents/child"),
            sessions.join("real/agents/child"),
        )
        .unwrap();
        std::fs::write(sessions.join("plain"), b"").unwrap();
        assert!(under_root(&sessions, &sessions.join("real")));
        for path in [
            sessions.join("linked"),
            sessions.join("linked/agents/child"),
            sessions.join("real/agents/child"),
            sessions.join("plain"),
            sessions.join("missing"),
        ] {
            assert!(!under_root(&sessions, &path), "{path:?}");
        }
    }

    #[test]
    fn session_ids_are_plain_names_and_children() {
        assert!(valid_id("a0cov4qv772CJn9K6RvxzA_ZATnaVtF-trHaYsTU_dY"));
        assert!(valid_id("session-1"));
        assert!(valid_id("k7m2x9qd/review"));
        assert!(valid_id("a/b/c"));
        for id in [
            "", ".", "..", "/a", "a/", "a//b", "a/..", "./a", "a\\b", "a\nb", "a\0b",
        ] {
            assert!(!valid_id(id), "{id:?}");
        }
        assert!(!valid_id(&"x".repeat(129)));
    }
    #[test]
    fn ids_are_found_exact_then_folded() {
        let tmp = lh_testkit::tempdir();
        let old = "a0cov4qv772CJn9K6RvxzA_ZATnaVtF-trHaYsTU_dY";
        for dir in [
            "k7m2x9qd/agents/Review/agents/Deep",
            "k7m2x9qd/flat",
            "10a0b1cd",
            old,
            "Mixed",
            "1o",
            "10",
        ] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        let found =
            |id| find(tmp.path(), id).map(|path| path.strip_prefix(tmp.path()).unwrap().to_owned());
        for (id, expected) in [
            ("k7m2x9qd", Some("k7m2x9qd")),
            ("K7M2X9QD", Some("k7m2x9qd")),
            ("lOAoBICD", Some("10a0b1cd")),
            ("iOaObLcd", Some("10a0b1cd")),
            ("K7M2X9QD/Review", Some("k7m2x9qd/agents/Review")),
            (
                "K7M2X9QD/Review/Deep",
                Some("k7m2x9qd/agents/Review/agents/Deep"),
            ),
            ("k7m2x9qd/review", None),
            // A child is never a plain directory beside its parent's files.
            ("k7m2x9qd/flat", None),
            (old, Some(old)),
            (&old.to_lowercase(), None),
            ("Mixed", Some("Mixed")),
            // The exact name wins over the one it folds to.
            ("1o", Some("1o")),
            ("1O", Some("10")),
            ("k7m2", None),
            ("k7m2x9qd0", None),
        ] {
            assert_eq!(found(id), expected.map(PathBuf::from), "{id}");
        }
        // A file is not a session.
        std::fs::write(tmp.path().join("plain"), "").unwrap();
        assert_eq!(find(tmp.path(), "plain"), None);
    }
    #[test]
    fn runtime_and_offline_auditor_share_lookup_cases() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/session-lookup.json"
        ))
        .unwrap();
        let tmp = lh_testkit::tempdir();
        for directory in fixture["directories"].as_array().unwrap() {
            std::fs::create_dir_all(tmp.path().join(directory.as_str().unwrap())).unwrap();
        }
        for (link, target) in fixture["symlinks"].as_object().unwrap() {
            symlink(
                tmp.path().join(target.as_str().unwrap()),
                tmp.path().join(link),
            )
            .unwrap();
        }
        for case in fixture["cases"].as_array().unwrap() {
            let id = case["id"].as_str().unwrap();
            let actual =
                find(tmp.path(), id).map(|path| path.strip_prefix(tmp.path()).unwrap().to_owned());
            let expected = case["expected"].as_str().map(PathBuf::from);
            assert_eq!(actual, expected, "{id}");
        }
    }

    #[test]
    fn a_link_is_never_followed_inside_an_id() {
        let tmp = lh_testkit::tempdir();
        let (sessions, elsewhere) = (tmp.path().join("sessions"), tmp.path().join("elsewhere"));
        std::fs::create_dir_all(elsewhere.join("child")).unwrap();
        std::fs::create_dir_all(sessions.join("k7m2x9qd")).unwrap();
        // A linked parent, a linked `agents`, and a linked last part, each
        // pointing at a real session outside the root.
        symlink(&elsewhere, sessions.join("evil")).unwrap();
        symlink(&elsewhere, sessions.join("k7m2x9qd/agents")).unwrap();
        symlink(elsewhere.join("child"), sessions.join("linked")).unwrap();
        for id in ["evil/child", "evil", "k7m2x9qd/child", "linked"] {
            assert_eq!(find(&sessions, id), None, "{id}");
        }
    }
}
