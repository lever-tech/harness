//! A failure is a stable name plus the facts that locate its cause: the path,
//! the configuration field, the line, the system's error. The portable core
//! owns the type; this module names a `Path` as the place a report shows, with
//! the home directory as `~`, which only the host can do.
use lh_core::error::{Error, Fact};

use std::path::Path;

/// The place a report shows for `path`. The text stays unescaped here, because
/// `Fact::Path` escapes it.
fn place(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    match (home.as_deref()).and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Shows `path` with the home directory as `~`.
pub fn home(path: &Path) -> String {
    plain(&place(path))
}

/// `Error::path` for the host's places: `path` becomes a `Fact::Path` label, with
/// `$HOME` shown as `~`.
pub(crate) trait PathLabel {
    fn path(self, path: impl AsRef<Path>) -> Self;
}
impl PathLabel for Error {
    fn path(self, path: impl AsRef<Path>) -> Self {
        self.with(Fact::Path(place(path.as_ref())))
    }
}

fn plain(text: &str) -> String {
    lh_core::text::escape(text, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::error::Result;
    use std::path::PathBuf;

    #[test]
    fn the_question_mark_names_its_own_line() {
        fn open() -> Result<()> {
            std::fs::read("/nonexistent/lh")?;
            Ok(())
        }
        let line = line!() - 3;
        let error = open().unwrap_err();
        assert_eq!(
            (error.location().file(), error.location().line()),
            (file!(), line)
        );
        assert_eq!(error.name(), "FileNotFound");
        assert_eq!(error.facts(), [Fact::Os(libc::ENOENT)]);
    }

    #[test]
    fn a_report_names_the_cause_then_where_it_was_named() {
        let home = std::env::var("HOME").unwrap();
        let error = Error::from(std::io::Error::from_raw_os_error(libc::ENOENT))
            .path(Path::new("/etc/lh/ca.pem"))
            .field("ca_file")
            .path(Path::new(&home).join("lh/config.yaml"))
            .during("loading the configuration");
        assert_eq!(
            error.report(false),
            format!(
                "FileNotFound: {}\n  path: /etc/lh/ca.pem\n  in: field `ca_file` of ~/lh/config.yaml\n  while: loading the configuration",
                std::io::Error::from_raw_os_error(libc::ENOENT)
            )
        );
        assert!(error.to_string().ends_with(
            " · path /etc/lh/ca.pem · in field `ca_file` of ~/lh/config.yaml · while loading the configuration"
        ));
        assert!(
            error
                .report(true)
                .ends_with(&format!("\n  at: {}", error.location()))
        );
    }

    #[test]
    fn a_place_cannot_drive_the_terminal_and_is_named_once() {
        let error = Error::new("X")
            .path(Path::new("/a\u{1b}[2J"))
            .path(Path::new("/a\u{1b}[2J"));
        assert_eq!(error.report(false), "X\n  path: /a\\u{1b}[2J");
    }

    #[test]
    fn the_home_directory_shows_as_a_tilde() {
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        assert_eq!(super::home(&home), "~");
        assert_eq!(
            super::home(&home.join("lh/config.yaml")),
            "~/lh/config.yaml"
        );
        assert_eq!(super::home(Path::new("/elsewhere")), "/elsewhere");
        assert_eq!(place(&home.join("a\u{1b}b")), "~/a\u{1b}b");
    }
}
