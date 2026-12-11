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
//!
//! The text is kept as it was typed, and not as an encoding of it: a text of
//! newlines or of control characters takes the bytes it is made of, so what a
//! draft of the limit weighs is the limit and a line more, and the most that
//! can be written is the most that reads back.
use lh_core::error::{Error, Fact, Result};
use lh_host::file::{self, Directory, Open};
use lh_session::protocol::DRAFT_LIMIT;

/// The draft's name in its session's directory.
pub const NAME: &str = "draft";

/// What a draft file begins with: its format, on a line of its own.
const MAGIC: &[u8] = b"lh-draft 1\n";

/// The most the second line can take: a revision and a caret are numbers, and
/// nothing more is said of them.
const HEADER: usize = 64;

/// What is read of one: the text, and the little that holds it.
const LIMIT: usize = MAGIC.len() + HEADER + DRAFT_LIMIT;

/// What one session's draft holds: the text as the person left it, a caret in
/// bytes from its beginning, and the draft's revision, which the owner counts
/// and a save is written from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    let rest = bytes.strip_prefix(MAGIC)?;
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let (line, text) = (&rest[..end], &rest[end + 1..]);
    let (revision, at) = std::str::from_utf8(line).ok()?.split_once(' ')?;
    let draft = Draft {
        text: std::str::from_utf8(text).ok()?.to_owned(),
        caret: at.parse().ok()?,
        revision: revision.parse().ok()?,
    };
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
    // A text no draft holds is refused where it is written rather than kept
    // where it could never be read back.
    if draft.text.len() > DRAFT_LIMIT {
        return Err(Error::new("InvalidDraft").with(Fact::Reason(format!(
            "a draft is more than {} KiB",
            DRAFT_LIMIT / 1024
        ))));
    }

    if draft.is_empty() {
        // Gone, or never there: either way no file says this session has one.
        if file::missing(dir.remove(NAME))?.is_none() {
            return Ok(());
        }

        return dir.sync();
    }

    // Written as it is read, and with nothing after the text: a line the
    // person did not type is not theirs to find at the end of their draft.
    let mut kept = Vec::with_capacity(LIMIT);
    kept.extend_from_slice(MAGIC);
    kept.extend_from_slice(format!("{} {}\n", draft.revision, draft.caret).as_bytes());

    file::replace_with(dir, NAME, &[&kept, draft.text.as_bytes()])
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
    fn the_whole_of_a_draft_of_the_limit_reads_back_however_it_is_written() {
        // What a text is made of is the text's business: a draft of nothing
        // but newlines, and one of the control characters a serializer would
        // escape, are the size of their text and no more.
        for text in [
            "\n".repeat(DRAFT_LIMIT),
            "\u{1}".repeat(DRAFT_LIMIT),
            "é".repeat(DRAFT_LIMIT / 2),
        ] {
            let (_temp, dir) = dir();
            let draft = Draft {
                text: text.clone(),
                caret: text.len() - 1,
                revision: 3,
            };

            write(&dir, &draft).unwrap();
            let back = read(&dir).expect("a draft of the limit reads back");
            assert_eq!(
                (back.text == text, back.caret, back.revision),
                (true, caret(&text, text.len() - 1), 3),
                "{} bytes",
                text.len()
            );
        }

        // What a draft cannot hold is refused where it is written, and not
        // written to be unreadable.
        let (_temp, dir) = dir();
        let over = Draft {
            text: "x".repeat(DRAFT_LIMIT + 1),
            caret: 0,
            revision: 1,
        };

        assert!(write(&dir, &over).is_err());
        assert_eq!(read(&dir), None);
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
