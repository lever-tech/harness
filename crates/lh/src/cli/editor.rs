//! The draft in the person's own editor: the one program lh starts for
//! them on their terminal.
use lh_core::error::{Error, Fact, Result};
use lh_host::{executor, file};
use lh_terminal::Terminal;
use std::{path::Path, process::Command};

/// The most an edited draft is read to. What a draft may hold is the
/// view's to say.
const LIMIT: usize = 16 * 1024 * 1024;

/// Gives `draft` to the editor and returns what it left. The editor is
/// `$VISUAL`, else `$EDITOR`, else `vi`: a command line, so it may carry
/// options. It edits a private file that is gone again after.
pub(super) fn edit(terminal: &mut Terminal, draft: &str) -> Result<String> {
    let editor = command_line();

    // Markdown is what a prompt is read as.
    let name = format!("lh-draft-{}.md", &file::random()?[..12]);
    let path = std::env::temp_dir().join(name);
    file::create_file(&path, draft.as_bytes())?;

    let edited = terminal
        .lend(|| run(&editor, &path))
        .and_then(|ran| ran)
        .and_then(|()| file::read(&path, LIMIT));
    let _ = std::fs::remove_file(&path);

    edited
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

/// Runs the editor on `path` until it leaves.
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
    Err(Error::new("EditorFailed").with(Fact::Reason(how)))
}
