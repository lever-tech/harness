//! What of a session's settings a person is changing: the rest stays.
//!
//! A client works out what was asked and hands it here; the line the owner
//! is asked with, and whether taking it can wait for the session's next
//! request, are the same answer in the terminal and on the page.

use lh_core::{argv::Shell, model::Effort, record::Switch};
use lh_session::protocol::{Launch, Up};

/// What a client says of a session whose profile offers no shell to move.
pub const NO_SHELL: &str = "the session has no shell";

/// One change of a session's settings, each part absent where it stays.
#[derive(Default)]
pub struct Change {
    pub name: Option<String>,
    pub effort: Option<Effort>,
    pub profile: Option<String>,
    /// One of the session's shells, and the words it runs with from now on.
    pub shell: Option<Launch>,
    pub switch: Option<Switch>,
}

impl Change {
    /// Whether taking it waits for the session's next request. A name is the
    /// person's and applies at once; what the model runs on cannot change
    /// under a request or a call already in flight.
    pub fn deferred(&self) -> bool {
        self.effort.is_some()
            || self.profile.is_some()
            || self.shell.is_some()
            || self.switch.is_some()
    }

    /// The line the owner is asked with, under `tag`.
    pub fn into_up(self, session: String, tag: u64) -> Up {
        Up::Set {
            tag,
            session,
            name: self.name,
            effort: self.effort,
            profile: self.profile,
            shell: self.shell,
            switch: self.switch,
        }
    }
}

/// The shell the words of a `shell` command name, and what it is to run its
/// commands with from now on: `[NAME] WHERE`, the name left out where there is
/// one shell to name or the person meant the first. `None` where the session
/// has no shell at all.
///
/// The where goes whole, spaces and all: a directory named `my work` is one
/// directory, and the owner reads it as one word. Nothing is a where when
/// nothing was said after the shell's name, or nothing was said at all.
pub fn launch(shells: &[Shell], text: &str) -> Option<Launch> {
    let said = text.trim();
    let (first, rest) = said.split_once(char::is_whitespace).unwrap_or((said, ""));
    let named = (shells.iter()).find(|shell| shell.name == first);
    let shell = match (named, shells.first()) {
        (Some(shell), _) => shell,
        (None, Some(only)) => only,
        (None, None) => return None,
    };
    // A word that named no shell is the whole of the where, so that a shell
    // named `shell` is no exception to being run somewhere else.
    let words = match named {
        Some(_) => rest.trim(),
        None => said,
    };

    // Nothing after what was typed is no words at all, rather than the whole
    // of it read back as a directory.
    let words = (!words.is_empty()).then(|| words.to_owned());

    Some(Launch {
        name: shell.name.clone(),
        words: words.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::launch;
    use lh_core::argv::{Argv, InputMode, Shell};
    use std::collections::BTreeMap;

    fn shell(name: &str) -> Shell {
        Shell {
            name: name.into(),
            launcher: Argv::read("/bin/sh\n-c").expect("a shell reads its argument"),
            cwd: None,
            input: InputMode::Arg,
            env: BTreeMap::new(),
        }
    }

    /// The shell named and the words it runs with, as the command read them.
    fn read(shells: &[Shell], text: &str) -> (String, Vec<String>) {
        let launch = launch(shells, text).expect("a shell to move");

        (launch.name, launch.words)
    }

    #[test]
    fn a_word_that_names_a_shell_moves_that_shell() {
        let shells = [shell("shell"), shell("db")];

        assert_eq!(
            read(&shells, "db /var/lib"),
            ("db".into(), vec!["/var/lib".into()])
        );
        // A shell whose own name is `shell` is named like any other, and a
        // word that names no shell is the first one's where.
        assert_eq!(
            read(&shells, "shell /srv"),
            ("shell".into(), vec!["/srv".into()])
        );
        assert_eq!(read(&shells, "/srv"), ("shell".into(), vec!["/srv".into()]));
    }

    #[test]
    fn the_where_goes_whole_and_no_word_goes_without_one() {
        let shells = [shell("shell")];

        // A directory with a space in its name is one directory.
        assert_eq!(
            read(&shells, "  /srv/my work  "),
            ("shell".into(), vec!["/srv/my work".into()])
        );
        assert_eq!(read(&shells, "db"), ("shell".into(), vec!["db".into()]));
        assert_eq!(read(&shells, "shell"), ("shell".into(), Vec::new()));
        assert_eq!(read(&shells, "   "), ("shell".into(), Vec::new()));
    }

    #[test]
    fn a_session_without_a_shell_has_none_to_move() {
        assert_eq!(launch(&[], "here"), None);
    }
}
