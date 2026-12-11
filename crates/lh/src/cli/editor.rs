//! The draft in the person's own editor: the one program lh starts for
//! them on their terminal.
use lh_core::{
    conversation::Message,
    error::{Error, Fact, Result},
};
use lh_host::{executor, file};
use lh_session::record::{Entry, Source};
use lh_terminal::Terminal;
use std::{path::Path, process::Command};

/// The most an edited draft is read to. What a draft may hold is the
/// view's to say.
const LIMIT: usize = 16 * 1024 * 1024;

/// Bound on repeated parse-error reopens in one `$EDITOR` context edit session.
const MAX_EDIT_ATTEMPTS: usize = 32;

/// Outcome of editing a session's active context in `$EDITOR`.
#[derive(Debug, PartialEq)]
pub(super) enum ContextEditOutcome {
    Apply {
        entries: Vec<Entry>,
        summary: String,
    },
    Cancelled,
}

/// Gives `draft` to the editor and returns what it left. The editor is
/// `$VISUAL`, else `$EDITOR`, else `vi`: a command line, so it may carry
/// options. It edits a private file that is gone again after, unless the
/// editor did not end well: then the file holds what the person wrote there
/// and is kept, and the error says where it is.
pub(super) fn edit(terminal: &mut Terminal, draft: &str) -> Result<String> {
    edit_named(terminal, "lh-draft", draft)
}

fn edit_named(terminal: &mut Terminal, prefix: &str, text: &str) -> Result<String> {
    let editor = command_line();
    let ran = |path: &Path| terminal.lend(|| run(&editor, path)).and_then(|ran| ran);

    edit_with(&std::env::temp_dir(), prefix, text, ran)
}

/// The file's own rule, apart from the terminal it is lent one: what one run
/// of `run` over a private file of `text` in `dir` leaves.
fn edit_with(
    dir: &Path,
    prefix: &str,
    text: &str,
    run: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
    // Markdown is what a prompt or conversation is read as.
    let name = format!("{prefix}-{}.md", &file::random()?[..12]);
    let path = dir.join(name);
    file::create_file(&path, text.as_bytes())?;

    let edited = run(&path).and_then(|()| file::read(&path, LIMIT));
    if edited.is_ok() {
        let _ = std::fs::remove_file(&path);
    }

    edited
}

/// Renders `slots`, opens them in `$EDITOR` (lending `terminal`), and parses
/// the result. Reopens with an `# error:` preamble on parse error until fixed
/// or cancelled (saved empty or unchanged).
pub(super) fn edit_context(
    terminal: &mut Terminal,
    slots: &[(Source, Message)],
) -> Result<ContextEditOutcome> {
    edit_context_with(slots, |text| edit_named(terminal, "lh-context", text))
}

fn edit_context_with(
    slots: &[(Source, Message)],
    mut open: impl FnMut(&str) -> Result<String>,
) -> Result<ContextEditOutcome> {
    let initial = lh_session::edit::render(slots);
    let mut buffer = initial.clone();

    for _ in 0..MAX_EDIT_ATTEMPTS {
        let edited = open(&buffer)?;
        if edited.trim().is_empty() || edited == initial || edited == buffer {
            return Ok(ContextEditOutcome::Cancelled);
        }

        match lh_session::edit::parse(&edited, slots) {
            Ok(parsed) => {
                let summary = parsed.summary();
                return match parsed.entries {
                    Some(entries) => Ok(ContextEditOutcome::Apply { entries, summary }),
                    None => Ok(ContextEditOutcome::Cancelled),
                };
            }
            Err(err) => {
                let rest = lh_session::edit::body(&edited)
                    .unwrap_or_else(|| strip_leading_comments(&edited));
                buffer = format!(
                    "# error: {err}
# Fix the error and save, or leave unchanged / empty to cancel.

{rest}"
                );
            }
        }
    }

    Err(Error::new("EditorFailed").with(Fact::Reason("too many failed edit attempts".into())))
}

fn strip_leading_comments(text: &str) -> &str {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            offset += line.len();
        } else {
            break;
        }
    }
    &text[offset..]
}

/// Open the source file directly, under the same editor preference as a draft.
/// Creates missing parent directories so a fresh config file can be saved.
pub(super) fn edit_file(path: &Path) -> Result<()> {
    edit_file_with(&command_line(), path)
}

pub(super) fn edit_file_with(editor: &str, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        file::create_dir(parent)?;
    }
    run(editor, path)
}

fn command_line() -> String {
    ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| "vi".into())
}

/// Runs the editor on `path` until it leaves. One that ends other than well
/// leaves the file where it is, and says so with its path: what a person
/// wrote there is never thrown away because their editor failed.
fn run(editor: &str, path: &Path) -> Result<()> {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!("{editor} \"$1\""));
    command.arg("lh").arg(path);

    let status = executor::spawn(&mut command)?.wait()?;
    if status.success() {
        return Ok(());
    }

    let how = match status.code() {
        Some(code) => format!("the editor left with status {code}"),
        None => "the editor was killed".into(),
    };
    let kept = format!("{how}, and {} is kept", path.display());

    Err(Error::new("EditorFailed").with(Fact::Reason(kept)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::Role;

    /// The one file `dir` holds, and what it says.
    fn kept(dir: &Path) -> (String, String) {
        let names: Vec<String> = (std::fs::read_dir(dir).unwrap())
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "one file is kept: {names:?}");

        let text = std::fs::read_to_string(dir.join(&names[0])).unwrap();

        (names.into_iter().next().unwrap(), text)
    }

    #[test]
    fn a_draft_an_editor_left_untouched_is_read_and_its_file_removed() {
        let dir = lh_testkit::tempdir();
        let edited = edit_with(dir.path(), "lh-draft", "as it was", |path| {
            run("true #", path)
        })
        .unwrap();

        assert_eq!(edited, "as it was");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_editor_that_fails_keeps_the_file_and_says_where_it_is() {
        for exit in ["exit 3", "kill -9 $$"] {
            let dir = lh_testkit::tempdir();
            let failed = edit_with(dir.path(), "lh-draft", "half a thought", |path| {
                // The path is appended to the editor's words as `$1`, and the
                // `#` keeps it out of what this shell runs.
                run(&format!("{exit} #"), path)
            });

            let error = failed.unwrap_err();
            let report = error.report(false);
            let (name, text) = kept(dir.path());

            assert_eq!(text, "half a thought");
            assert!(report.contains(&name), "{report}");
            assert!(
                report.contains("status 3") || report.contains("was killed"),
                "{report}"
            );
        }
    }

    fn sample_slots() -> Vec<(Source, Message)> {
        vec![
            (Source::record(1), Message::text(Role::User, "hello".into())),
            (
                Source::record(2),
                Message::text(Role::Assistant, "world".into()),
            ),
        ]
    }

    #[test]
    fn edit_context_applies_changed_buffer() {
        let slots = sample_slots();
        let outcome = edit_context_with(&slots, |buf| Ok(buf.replace("world", "updated")))
            .expect("edit succeeds");
        match outcome {
            ContextEditOutcome::Apply { entries, summary } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(summary, "1 changed");
            }
            ContextEditOutcome::Cancelled => panic!("expected Apply"),
        }
    }

    #[test]
    fn edit_context_cancels_when_unchanged_or_empty() {
        let slots = sample_slots();
        assert_eq!(
            edit_context_with(&slots, |buf| Ok(buf.to_owned())).unwrap(),
            ContextEditOutcome::Cancelled
        );
        assert_eq!(
            edit_context_with(&slots, |_| Ok("   \n".into())).unwrap(),
            ContextEditOutcome::Cancelled
        );
    }

    #[test]
    fn edit_context_reopens_with_error_preamble_and_recovers() {
        let slots = sample_slots();
        let mut attempts = 0;
        let outcome = edit_context_with(&slots, |buf| {
            attempts += 1;
            if attempts == 1 {
                Ok("::: bogus\nhello\n".into())
            } else {
                assert!(
                    buf.starts_with("# error:"),
                    "expected error preamble: {buf}"
                );
                Ok(lh_session::edit::render(&slots).replace("world", "fixed"))
            }
        })
        .expect("recovered");
        assert_eq!(attempts, 2);
        assert!(matches!(outcome, ContextEditOutcome::Apply { .. }));
    }

    #[test]
    fn edit_context_cancels_if_left_unchanged_after_error() {
        let slots = sample_slots();
        let mut attempts = 0;
        let outcome = edit_context_with(&slots, |buf| {
            attempts += 1;
            if attempts == 1 {
                Ok("::: bogus\nhello\n".into())
            } else {
                assert!(
                    buf.starts_with("# error:"),
                    "expected error preamble: {buf}"
                );
                Ok(buf.to_owned())
            }
        })
        .expect("cancelled");
        assert_eq!(attempts, 2);
        assert_eq!(outcome, ContextEditOutcome::Cancelled);
    }
}
