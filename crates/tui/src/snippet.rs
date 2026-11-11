//! `$` words insert file text from mounts, or an explicit `/`, `~/`, `./` path.
use super::state::Host;
use lh_core::error::{Error, Result};
use lh_host::file;
use std::path::{Path, PathBuf};

/// Caps matching entries examined across mounts and the distinct names listed.
const SCAN_LIMIT: usize = 256;
const LIST_LIMIT: usize = 64;

/// Holds what Tab on a `$` word finds.
#[derive(Debug)]
pub(crate) enum Found {
    One {
        path: PathBuf,
    },
    Many,
    /// This Tab only completes the spelling; it never reads or executes the file.
    Prefix(String),
}

pub(crate) fn complete(rest: &str, host: &Host) -> Result<Option<Found>> {
    if let Some(path) = path(rest, host)? {
        if path.is_file() {
            return Ok(Some(Found::One { path }));
        }
        let mut found = matching(rest, host);
        return Ok(match found.len() {
            0 => None,
            1 => found.pop().map(|(word, _)| Found::Prefix(word)),
            _ => Some(Found::Many),
        });
    }
    let mut found = candidates(rest, &host.mounts);
    if let Some((_, path)) = found.iter().find(|(name, _)| name == rest) {
        return Ok(Some(Found::One { path: path.clone() }));
    }
    Ok(match found.len() {
        0 => None,
        1 => found.pop().map(|(word, _)| Found::Prefix(word)),
        _ => Some(Found::Many),
    })
}
/// Lists the bounded choices a name or a literal path prefix matches.
pub(crate) fn matching(rest: &str, host: &Host) -> Vec<(String, PathBuf)> {
    let Ok(Some(path)) = path(rest, host) else {
        return candidates(rest, &host.mounts);
    };
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let prefix = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let word_parent = rest.rsplit_once('/').map_or("", |(parent, _)| parent);
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .take(lh_host::mounts::ENTRY_LIMIT)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with(prefix)
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return None;
            }
            let path = entry.path();
            let suffix = if path.is_dir() { "/" } else { "" };
            Some((format!("{word_parent}/{name}{suffix}"), path))
        })
        .take(SCAN_LIMIT)
        .collect();
    out.sort();
    out.truncate(LIST_LIMIT);
    out
}

pub(crate) fn path(rest: &str, host: &Host) -> Result<Option<PathBuf>> {
    if rest.starts_with('/') {
        return lh_config::document::resolve(Path::new("/"), Path::new(rest)).map(Some);
    }
    if rest == "~" || rest.starts_with("~/") {
        let home = host.home.as_deref().ok_or(Error::new("InvalidPath"))?;
        let tail = rest.strip_prefix("~/").unwrap_or("");
        if tail.is_empty() {
            return Ok(Some(home.to_path_buf()));
        }
        return lh_config::document::resolve(home, Path::new(tail)).map(Some);
    }
    if let Some(tail) = rest.strip_prefix("./") {
        let tail = if tail.is_empty() { "." } else { tail };
        return lh_config::document::resolve(&host.cwd, Path::new(tail)).map(Some);
    }
    Ok(None)
}

fn candidates(prefix: &str, entries: &[PathBuf]) -> Vec<(String, PathBuf)> {
    choices(
        prefix,
        entries
            .iter()
            .filter_map(|root| std::fs::read_dir(root).ok())
            .map(|children| {
                children
                    .take(lh_host::mounts::ENTRY_LIMIT)
                    .flatten()
                    .map(|child| {
                        (
                            child.file_name().to_string_lossy().into_owned(),
                            child.path(),
                        )
                    })
            }),
    )
}

/// Bound each mount's traversal, then matching and collection across all mounts.
fn choices<I: Iterator<Item = (String, PathBuf)>>(
    prefix: &str,
    mounts: impl Iterator<Item = I>,
) -> Vec<(String, PathBuf)> {
    let mut found: Vec<_> = mounts
        .flat_map(|entries| entries.take(lh_host::mounts::ENTRY_LIMIT))
        .filter(|(name, _)| !name.starts_with('.') && name.starts_with(prefix))
        .take(SCAN_LIMIT)
        .filter_map(|(name, path)| Some((name, lh_host::mounts::entry(&path)?)))
        .collect();
    // Stable by name: duplicate names keep the first mount's file.
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    found.truncate(LIST_LIMIT);
    found
}

/// Fails on empty text, which would take the word it replaces with it.
pub(crate) fn text(path: &Path, room: usize) -> Result<String> {
    let bytes = file::read(path, room)?.into_bytes();
    let text = String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8"))?;
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() {
        return Err(Error::new("EmptySnippet"));
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;
    use std::os::unix::fs::PermissionsExt;

    fn meta(dir: &Path) -> Host {
        Host {
            mounts: vec![dir.to_path_buf()],
            cwd: dir.to_path_buf(),
            home: Some(dir.to_path_buf()),
            ..Host::default()
        }
    }
    fn inserted(rest: &str, room: usize, host: &Host) -> Result<String> {
        match complete(rest, host)? {
            Some(Found::One { path }) => text(&path, room),
            _ => panic!("expected one file"),
        }
    }
    fn listed(rest: &str, host: &Host) -> Vec<String> {
        assert!(matches!(complete(rest, host), Ok(Some(Found::Many))));
        let found = candidates(rest, &host.mounts);
        found.into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn one_match_reads_the_file_and_several_list() {
        let tmp = tempdir();
        for (name, body) in [
            ("notes", "notes\n"),
            ("review.md", "review it\n\n"),
            ("review.txt", "text"),
            (".notes", "hidden"),
            ("tool", "#!/bin/sh\n"),
        ] {
            std::fs::write(tmp.path().join(name), body).unwrap();
        }
        let tool = tmp.path().join("tool");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let meta = meta(tmp.path());
        assert_eq!(inserted("notes", 100, &meta).unwrap(), "notes");
        assert!(
            matches!(complete("to", &meta).unwrap(), Some(Found::Prefix(word)) if word == "tool")
        );
        assert_eq!(inserted("tool", 100, &meta).unwrap(), "#!/bin/sh");
        assert_eq!(listed("review", &meta), ["review.md", "review.txt"]);
        assert_eq!(
            listed("", &meta),
            ["notes", "review.md", "review.txt", "tool"]
        );
        assert!(complete("gone", &meta).unwrap().is_none());
    }

    #[test]
    fn a_path_form_reads_the_file_as_named() {
        let tmp = tempdir();
        std::fs::write(tmp.path().join("draft.md"), "draft").unwrap();
        let meta = meta(tmp.path());
        assert_eq!(inserted("./draft.md", 100, &meta).unwrap(), "draft");
        assert_eq!(inserted("~/draft.md", 100, &meta).unwrap(), "draft");
        // A path form never runs a file, executable or not.
        let tool = tmp.path().join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(inserted("./tool", 100, &meta).unwrap(), "#!/bin/sh");
        let absolute = tmp.path().join("draft.md");
        let rest = absolute.to_str().unwrap();
        assert_eq!(inserted(rest, 100, &meta).unwrap(), "draft");
        // A partial path completes without reading or executing it, and a prefix
        // that matches nothing leaves the user's word unchanged.
        assert!(
            matches!(complete("./dra", &meta).unwrap(), Some(Found::Prefix(word)) if word == "./draft.md")
        );
        assert!(complete("./gone", &meta).unwrap().is_none());
        let home_less = Host { home: None, ..meta };
        assert_eq!(
            complete("~/x", &home_less).unwrap_err().name(),
            "InvalidPath"
        );
    }

    #[test]
    fn a_snippet_past_its_bounds_fails() {
        let tmp = tempdir();
        std::fs::write(tmp.path().join("empty"), "").unwrap();
        std::fs::write(tmp.path().join("big"), "123456").unwrap();
        let meta = meta(tmp.path());
        let error = |rest: &str, room| inserted(rest, room, &meta).unwrap_err().name();
        assert_eq!(error("empty", 100), "EmptySnippet");
        assert_eq!(error("big", 3), "InputLimit");
        for n in 0..300 {
            std::fs::write(tmp.path().join(format!("c{n:03}")), "x").unwrap();
        }
        assert_eq!(listed("c", &meta).len(), LIST_LIMIT);
        std::fs::write(tmp.path().join("zz"), "last").unwrap();
        assert_eq!(inserted("zz", 100, &meta).unwrap(), "last");
    }

    #[test]
    fn mounts_are_searched_in_order_and_skill_directories_resolve() {
        let tmp = tempdir();
        let other = tempdir();
        std::fs::create_dir(tmp.path().join("review")).unwrap();
        std::fs::write(tmp.path().join("review/SKILL.md"), "review it").unwrap();
        std::fs::create_dir(tmp.path().join("empty-dir")).unwrap();
        std::fs::write(other.path().join("review"), "other").unwrap();
        let host = Host {
            mounts: vec![tmp.path().into(), other.path().into()],
            ..meta(tmp.path())
        };
        assert_eq!(inserted("review", 100, &host).unwrap(), "review it");
        assert!(complete("empty-dir", &host).unwrap().is_none());
        let reversed = Host {
            mounts: host.mounts.iter().rev().cloned().collect(),
            ..host
        };
        assert_eq!(inserted("review", 100, &reversed).unwrap(), "other");
    }

    #[test]
    fn exact_matches_and_bare_completion_span_mounts() {
        let tmp = tempdir();
        for name in ["a", "b"] {
            std::fs::create_dir(tmp.path().join(name)).unwrap();
        }
        for (name, text) in [
            ("a/review-old", "old"),
            ("a/duplicate", "first"),
            ("b/review", "exact"),
            ("b/duplicate", "second"),
        ] {
            std::fs::write(tmp.path().join(name), text).unwrap();
        }
        let host = Host {
            mounts: vec![tmp.path().join("a"), tmp.path().join("b")],
            ..meta(tmp.path())
        };
        assert_eq!(inserted("review", 100, &host).unwrap(), "exact");
        assert_eq!(inserted("duplicate", 100, &host).unwrap(), "first");
        assert_eq!(listed("", &host), ["duplicate", "review", "review-old"]);
        assert_eq!(listed("rev", &host), ["review", "review-old"]);
    }

    #[test]
    fn mount_traversal_and_candidate_scans_are_bounded() {
        let tmp = tempdir();
        let plain = tmp.path().join("plain");
        std::fs::write(&plain, "x").unwrap();
        let absent = tmp.path().join("absent");
        // Metadata resolution is bounded even when each matching entry is unusable.
        let entries = (0..SCAN_LIMIT)
            .map(|n| (format!("c{n}"), absent.clone()))
            .chain(std::iter::once(("chosen".into(), plain.clone())));
        assert!(choices("c", std::iter::once(entries)).is_empty());
        // Traversal is bounded even when none of the examined names matches.
        let entries = (0..lh_host::mounts::ENTRY_LIMIT)
            .map(|n| (format!("x{n}"), absent.clone()))
            .chain(std::iter::once(("chosen".into(), plain.clone())));
        assert!(choices("c", std::iter::once(entries)).is_empty());
        let entries = (0..SCAN_LIMIT).map(|n| (format!("c{n:03}"), plain.clone()));
        assert_eq!(choices("c", std::iter::once(entries)).len(), LIST_LIMIT);
        let entries = (0..SCAN_LIMIT - 1)
            .map(|n| (format!("c{n}"), absent.clone()))
            .chain(std::iter::once(("chosen".into(), plain)));
        assert_eq!(choices("c", std::iter::once(entries)).len(), 1);
        // Both budgets apply to the combined list, not once per mount.
        let first: Vec<_> = (0..SCAN_LIMIT)
            .map(|n| (format!("c{n:03}"), absent.clone()))
            .collect();
        let second = vec![("chosen".into(), tmp.path().join("plain"))];
        assert!(choices("c", [first, second].into_iter().map(Vec::into_iter)).is_empty());
        let roots = (0..2).map(|root| {
            (0..LIST_LIMIT)
                .map(|n| (format!("c{root}-{n:03}"), tmp.path().join("plain")))
                .collect::<Vec<_>>()
        });
        assert_eq!(choices("c", roots.map(Vec::into_iter)).len(), LIST_LIMIT);
    }
}
