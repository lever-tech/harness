//! `$` snippets for the prompt: the word before the cursor, replaced on Tab
//! by a file's text. A path starts with `/`, `~/`, or `./`; a name reads the
//! first match under the config's `snippets` entries.
use super::state::Meta;
use crate::{
    error::{Error, Result},
    file, text,
};
use std::path::{Path, PathBuf};

/// Children examined per directory entry, and names listed when several
/// match; both bound one Tab.
const SCAN_LIMIT: usize = 256;
const LIST_LIMIT: usize = 64;

/// What Tab does with the `$` word.
pub enum Completion {
    /// Replace the word with this text: one snippet file's.
    Insert(String),
    /// Replace the word with `$` and `common`, and list `names`.
    Names { common: String, names: Vec<String> },
}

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

/// What Tab on the word `rest` does, with `room` left in the prompt. `None`
/// when no snippet matches; a file that cannot be read names its error.
pub fn complete(rest: &str, room: usize, meta: &Meta) -> Result<Option<Completion>> {
    if let Some(path) = path(rest, meta)? {
        return read(&path, room).map(|text| Some(Completion::Insert(text)));
    }
    let found = candidates(rest, &meta.snippets);
    match found.len() {
        0 => Ok(None),
        1 => read(&found[0].1, room).map(|text| Some(Completion::Insert(text))),
        _ => {
            let common = text::common(found.iter().map(|(name, _)| name.as_str()));
            let names = found.into_iter().map(|(name, _)| name).collect();
            Ok(Some(Completion::Names { common, names }))
        }
    }
}

/// A path form: `/`, `~/`, or `./`, folded; `None` when `rest` is a name.
/// Shared with `:cd`, which accepts exactly these forms.
pub(super) fn path(rest: &str, meta: &Meta) -> Result<Option<PathBuf>> {
    if rest.starts_with('/') {
        return file::resolve(Path::new("/"), Path::new(rest)).map(Some);
    }
    if rest == "~" || rest.starts_with("~/") {
        let home = meta.home.as_deref().ok_or(Error::new("InvalidPath"))?;
        let tail = rest.strip_prefix("~/").unwrap_or("");
        if tail.is_empty() {
            return Ok(Some(home.to_path_buf()));
        }
        return file::resolve(home, Path::new(tail)).map(Some);
    }
    if let Some(tail) = rest.strip_prefix("./") {
        let tail = if tail.is_empty() { "." } else { tail };
        return file::resolve(&meta.cwd, Path::new(tail)).map(Some);
    }
    Ok(None)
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
            for child in children.flatten().take(SCAN_LIMIT) {
                let name = child.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') || !name.starts_with(prefix) {
                    continue;
                }
                let path = child.path();
                if path.is_file() {
                    found.push((name.into_owned(), path));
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

/// The file's text, trailing newlines dropped; empty would take the word
/// with it, so it fails.
fn read(path: &Path, room: usize) -> Result<String> {
    let bytes = file::read(path, room)?;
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
    use crate::test_support::tempdir;

    fn meta(dir: &Path) -> Meta {
        Meta {
            snippets: vec![dir.to_path_buf()],
            cwd: dir.to_path_buf(),
            home: Some(dir.to_path_buf()),
            ..Meta::default()
        }
    }
    fn inserted(result: Result<Option<Completion>>) -> String {
        match result.unwrap() {
            Some(Completion::Insert(text)) => text,
            _ => panic!("expected one file"),
        }
    }
    fn listed(result: Result<Option<Completion>>) -> (String, Vec<String>) {
        match result.unwrap() {
            Some(Completion::Names { common, names }) => (common, names),
            _ => panic!("expected several names"),
        }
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
        ] {
            std::fs::write(tmp.path().join(name), body).unwrap();
        }
        let meta = meta(tmp.path());
        assert_eq!(inserted(complete("notes", 100, &meta)), "notes");
        let (common, deep) = listed(complete("review", 100, &meta));
        assert_eq!(common, "review.");
        assert_eq!(deep, ["review.md", "review.txt"]);
        // The empty word lists every name; a dotfile is not one.
        let (_, deep) = listed(complete("", 100, &meta));
        assert_eq!(deep, ["notes", "review.md", "review.txt"]);
        assert!(complete("gone", 100, &meta).unwrap().is_none());
    }

    #[test]
    fn a_path_form_reads_the_file_as_named() {
        let tmp = tempdir();
        std::fs::write(tmp.path().join("draft.md"), "draft").unwrap();
        let meta = meta(tmp.path());
        assert_eq!(inserted(complete("./draft.md", 100, &meta)), "draft");
        assert_eq!(inserted(complete("~/draft.md", 100, &meta)), "draft");
        let absolute = tmp.path().join("draft.md");
        let rest = absolute.to_str().unwrap();
        assert_eq!(inserted(complete(rest, 100, &meta)), "draft");
        // A directory, a missing file, and an unset HOME name their error.
        let error = |rest: &str| complete(rest, 100, &meta).err().unwrap().name();
        assert_eq!(error("~/"), "NotRegularFile");
        assert_eq!(error("./"), "NotRegularFile");
        assert_eq!(error("./gone"), "FileNotFound");
        let home_less = Meta { home: None, ..meta };
        assert_eq!(
            complete("~/x", 100, &home_less).err().unwrap().name(),
            "InvalidPath"
        );
    }

    #[test]
    fn a_snippet_past_its_bounds_fails() {
        let tmp = tempdir();
        std::fs::write(tmp.path().join("empty"), "").unwrap();
        std::fs::write(tmp.path().join("big"), "123456").unwrap();
        let meta = meta(tmp.path());
        assert_eq!(
            complete("empty", 100, &meta).err().unwrap().name(),
            "EmptySnippet"
        );
        assert_eq!(
            complete("big", 3, &meta).err().unwrap().name(),
            "InputLimit"
        );
        // A directory full of matches stays within its scan and list bounds.
        for n in 0..300 {
            std::fs::write(tmp.path().join(format!("c{n:03}")), "x").unwrap();
        }
        let (_, deep) = listed(complete("c", 100, &meta));
        assert_eq!(deep.len(), LIST_LIMIT);
    }

    #[test]
    fn an_entry_may_be_one_file_and_an_earlier_entry_wins() {
        let tmp = tempdir();
        std::fs::write(tmp.path().join("stand.md"), "stand").unwrap();
        let other = tempdir();
        std::fs::write(other.path().join("stand.md"), "second").unwrap();
        let meta = Meta {
            snippets: vec![other.path().to_path_buf(), tmp.path().join("stand.md")],
            ..meta(tmp.path())
        };
        // `other`, listed first, wins the name; the plain file entry has
        // the same name, so it only answers when no earlier entry matches.
        assert_eq!(inserted(complete("sta", 100, &meta)), "second");
        let only_file = Meta {
            snippets: vec![tmp.path().join("stand.md")],
            ..meta
        };
        assert_eq!(inserted(complete("stand.md", 100, &only_file)), "stand");
    }
}
