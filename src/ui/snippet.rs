//! `$` snippets for the prompt: the word before the cursor, replaced on Tab
//! by a file's text. A name is the first match under the config's
//! `snippets` entries, and one that is executable gives what it prints. A
//! path starts with `/`, `~/`, or `./`, and only ever gives its text: a
//! file anyone could leave there never runs.
use super::state::Host;
use lh_core::error::{Error, Result};
use lh_host::file;
use std::path::{Path, PathBuf};

/// Matching children examined per directory entry, and names listed when
/// several match; both bound one Tab.
const SCAN_LIMIT: usize = 256;
const LIST_LIMIT: usize = 64;

/// The `$` word ending at `at`: where it starts, and what follows its `$`.
/// `None` when no word ends there or it does not start with `$`.
pub fn word(text: &str, at: usize) -> Option<(usize, &str)> {
    let start = text[..at]
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    text[start..at].strip_prefix('$').map(|rest| (start, rest))
}

/// What Tab on a `$` word finds.
#[derive(Debug)]
pub enum Found {
    /// One file; `runs` when an executable one gives what it prints.
    One { path: PathBuf, runs: bool },
    /// Several names start with the word.
    Many,
}

/// What Tab on the word `rest` does. `None` when no snippet matches.
pub fn complete(rest: &str, host: &Host) -> Result<Option<Found>> {
    if let Some(path) = path(rest, host)? {
        return Ok(Some(Found::One { path, runs: false }));
    }
    let mut found = candidates(rest, &host.snippets);
    Ok(match found.len() {
        0 => None,
        1 => found.pop().map(|(_, path)| Found::One { path, runs: true }),
        _ => Some(Found::Many),
    })
}

/// A path form: `/`, `~/`, or `./`, folded; `None` when `rest` is a name.
pub(super) fn path(rest: &str, host: &Host) -> Result<Option<PathBuf>> {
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

/// Every name Tab can expand, each from the first entry that has it, in
/// order: what a list of snippets offers.
pub fn names(host: &Host) -> Vec<(String, PathBuf)> {
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in &host.snippets {
        for (name, path) in candidates("", std::slice::from_ref(entry)) {
            if !names.iter().any(|(seen, _)| *seen == name) {
                names.push((name, path));
            }
        }
    }
    names
}

/// Files whose name starts with `prefix`, from the first entry with a match:
/// a directory lists its children, files only, dotfiles skipped; a file
/// entry matches by its own name.
fn candidates(prefix: &str, entries: &[PathBuf]) -> Vec<(String, PathBuf)> {
    for entry in entries {
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        if entry.is_dir() {
            let Ok(children) = std::fs::read_dir(entry) else {
                continue;
            };
            let matching = children.flatten().filter(|child| {
                let name = child.file_name();
                let name = name.to_string_lossy();
                !name.starts_with('.') && name.starts_with(prefix)
            });
            for child in matching.take(SCAN_LIMIT) {
                let name = child.file_name().to_string_lossy().into_owned();
                let path = child.path();
                if path.is_file() {
                    found.push((name, path));
                }
            }
        } else if entry.is_file()
            && let Some(name) = entry.file_name().and_then(|name| name.to_str())
            && name.starts_with(prefix)
        {
            found.push((name.to_owned(), entry.clone()));
        }
        if found.is_empty() {
            continue;
        }
        found.sort();
        found.truncate(LIST_LIMIT);
        return found;
    }
    Vec::new()
}

/// The file's text, or what `run` gets it to print when it `runs` and is
/// executable, trailing newlines dropped; empty would take the word with
/// it, so it fails.
pub fn text(
    path: &Path,
    room: usize,
    runs: bool,
    run: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<String> {
    let bytes = match runs && file::executable(path) {
        true => run()?,
        false => file::read(path, room)?.into_bytes(),
    };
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
            snippets: vec![dir.to_path_buf()],
            cwd: dir.to_path_buf(),
            home: Some(dir.to_path_buf()),
            ..Host::default()
        }
    }
    /// What Tab on `rest` inserts; an executable prints "ran".
    fn inserted(rest: &str, room: usize, host: &Host) -> Result<String> {
        match complete(rest, host)? {
            Some(Found::One { path, runs }) => text(&path, room, runs, || Ok(b"ran\n".to_vec())),
            _ => panic!("expected one file"),
        }
    }
    /// The names Tab on `rest` lists.
    fn listed(rest: &str, host: &Host) -> Vec<String> {
        assert!(matches!(complete(rest, host), Ok(Some(Found::Many))));
        let found = candidates(rest, &host.snippets);
        found.into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn a_word_ends_at_the_cursor_and_starts_at_its_dollar() {
        assert_eq!(word("see $no", 7), Some((4, "no")));
        assert_eq!(word("a\t$b", 4), Some((2, "b")));
        assert_eq!(word("$", 1), Some((0, "")));
        assert_eq!(word("no dollar", 9), None, "no `$` starts the word");
        assert_eq!(word("a$b", 3), None, "a `$` inside the word is not one");
        assert_eq!(word("", 0), None);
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
        // An executable gives what it prints, not its text.
        assert_eq!(inserted("to", 100, &meta).unwrap(), "ran");
        assert_eq!(listed("review", &meta), ["review.md", "review.txt"]);
        // The empty word lists every name; a dotfile is not one.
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
        // A directory, a missing file, and an unset HOME name their error.
        let error = |rest: &str| inserted(rest, 100, &meta).unwrap_err().name();
        assert_eq!(error("~/"), "NotRegularFile");
        assert_eq!(error("./"), "NotRegularFile");
        assert_eq!(error("./gone"), "FileNotFound");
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
        // A directory full of matches stays within its scan and list bounds.
        for n in 0..300 {
            std::fs::write(tmp.path().join(format!("c{n:03}")), "x").unwrap();
        }
        assert_eq!(listed("c", &meta).len(), LIST_LIMIT);
        // Names that do not match never use up the scan.
        std::fs::write(tmp.path().join("zz"), "last").unwrap();
        assert_eq!(inserted("zz", 100, &meta).unwrap(), "last");
    }

    #[test]
    fn an_entry_may_be_one_file_and_an_earlier_entry_wins() {
        let tmp = tempdir();
        std::fs::write(tmp.path().join("stand.md"), "stand").unwrap();
        let other = tempdir();
        std::fs::write(other.path().join("stand.md"), "second").unwrap();
        let meta = Host {
            snippets: vec![other.path().to_path_buf(), tmp.path().join("stand.md")],
            ..meta(tmp.path())
        };
        // `other`, listed first, wins the name; the plain file entry has
        // the same name, so it only answers when no earlier entry matches.
        assert_eq!(inserted("sta", 100, &meta).unwrap(), "second");
        let only_file = Host {
            snippets: vec![tmp.path().join("stand.md")],
            ..meta
        };
        assert_eq!(inserted("stand.md", 100, &only_file).unwrap(), "stand");
    }
}
