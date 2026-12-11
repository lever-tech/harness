//! The person's unsent text, kept beside the session's log.
//!
//! A draft is what somebody typed and no prompt took: a fact of the person,
//! not of the session, so no record holds it and the log is untouched by it.
//! It is one small file beside the log, replaced whole as it changes, so that
//! a client that goes, a daemon that is stopped and a machine that dies leave
//! what was typed where the next one finds it. What a session's directory
//! keeps travels with it: a draft is put away by the archive and gone with a
//! delete, as everything else of the session is.
//!
//! A file that does not read as a draft is left exactly as it is and the
//! session begins with none: nothing of a person's is removed because it
//! could not be read, and the first save replaces it.
use lh_core::error::Result;
use lh_host::file::{self, Directory, Open};
use lh_session::protocol::DRAFT_LIMIT;
use serde::{Deserialize, Serialize};

/// The draft's name in its session's directory.
pub const NAME: &str = "draft";

/// What is read of one: the bounds of the text, and the little that holds it.
const LIMIT: usize = DRAFT_LIMIT + 1024;

/// What one session's draft holds: the text as the person left it, a caret in
/// bytes from its beginning, and the count of the client whose save it was.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub text: String,
    pub caret: usize,
    pub revision: u64,
}

impl Draft {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// The draft `dir` holds. A caret inside a character, or past the end, is
/// the boundary before it: what is kept is always a place in the text.
pub fn read(dir: &Directory) -> Option<Draft> {
    let file = file::missing(dir.file(NAME, Open::Read)).ok()??;
    let bytes = file::read_all(file, LIMIT).ok()?;
    let draft: Draft = serde_json::from_slice(&bytes).ok()?;
    if draft.text.len() > DRAFT_LIMIT {
        return None;
    }

    Some(Draft {
        caret: caret(&draft.text, draft.caret),
        ..draft
    })
}

/// Replaces the draft in `dir` with `draft`, atomically: a crash leaves the
/// old one or the new one, never half of either. A draft with no text is
/// removed instead, so that a session nobody typed in keeps no file.
pub fn write(dir: &Directory, draft: &Draft) -> Result<()> {
    if draft.is_empty() {
        // Gone, or never there: either way no file says this session has one.
        if file::missing(dir.remove(NAME))?.is_none() {
            return Ok(());
        }

        return dir.sync();
    }

    let kept = serde_json::to_vec(draft).map_err(|error| {
        lh_core::error::Error::new("InvalidDraft")
            .with(lh_core::error::Fact::Reason(error.to_string()))
    })?;

    file::replace(dir, NAME, &kept)
}

/// `at` within `text`, on a character's boundary: the last boundary before a
/// caret that falls inside one, or at the end for one past it.
pub fn caret(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());

    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> (lh_testkit::TempDir, Directory) {
        let temp = lh_testkit::tempdir();
        let dir = Directory::create(&temp.path().join("s")).unwrap();

        (temp, dir)
    }

    #[test]
    fn a_draft_reads_back_as_it_was_written_and_an_empty_one_keeps_no_file() {
        let (_temp, dir) = dir();
        let draft = Draft {
            text: "half a thought".into(),
            caret: 4,
            revision: 7,
        };
        write(&dir, &draft).unwrap();
        assert_eq!(read(&dir), Some(draft.clone()));

        write(&dir, &Draft::default()).unwrap();
        assert_eq!(read(&dir), None);
        assert!(!dir.path().join(NAME).exists());
    }

    #[test]
    fn a_caret_inside_a_character_is_the_boundary_before_it() {
        let (_temp, dir) = dir();
        let draft = Draft {
            text: "héllo".into(),
            // Inside the two bytes of `é`.
            caret: 2,
            revision: 1,
        };
        write(&dir, &draft).unwrap();
        assert_eq!(read(&dir).map(|draft| draft.caret), Some(1));

        assert_eq!(caret("héllo", 99), 6);
        assert_eq!(caret("héllo", 0), 0);
    }

    #[test]
    fn a_file_that_is_no_draft_is_no_draft_and_stays_where_it_is() {
        let (_temp, dir) = dir();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"not a draft").unwrap();

        assert_eq!(read(&dir), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"not a draft");
    }
}
