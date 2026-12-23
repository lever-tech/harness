//! What of a session's settings a person is changing: the rest stays.
//!
//! A client works out what was asked and hands it here; the line the owner
//! is asked with, and whether taking it can wait for the session's next
//! request, are the same answer in the terminal and on the page.

use lh_client::{
    mirror::Mirror,
    protocol::{Launch, Up},
};
use lh_core::{model::Effort, record::Switch};
use std::collections::BTreeMap;

/// What a client says of a session whose profile offers no shell to move.
pub const NO_SHELL: &str = "the session has no shell";

/// The effort the session will run at: the one staged for its next request
/// where one waits, else the one in force. Choosing it is no change, and
/// choosing the one in force over a staged change takes the change back.
pub fn effort_next(mirror: &Mirror) -> Effort {
    let staged = mirror
        .runtime
        .pending
        .effort
        .map(|effort| effort.unwrap_or(Effort::Default));

    staged.unwrap_or_else(|| mirror.glance.effort.unwrap_or(Effort::Default))
}

/// One change of a session's settings, each part absent where it stays.
#[derive(Clone, Default)]
pub struct Change {
    pub name: Option<String>,
    pub effort: Option<Effort>,
    pub profile: Option<String>,
    /// A model of the owner's configuration by name, or the empty string for
    /// the profile's own.
    pub model: Option<String>,
    /// The sub-agents' model override, by name; empty for the profile's own.
    pub agent_model: Option<String>,
    /// The sub-agents' effort override; `Some(None)` clears it.
    pub agent_effort: Option<Option<Effort>>,
    /// The sub-agents' running cap override; `Some(None)` clears it.
    pub agent_max: Option<Option<u32>>,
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
            || self.model.is_some()
            || self.agent_model.is_some()
            || self.agent_effort.is_some()
            || self.agent_max.is_some()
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
            switch: self.switch.map(Box::new),
            model: self.model,
            agent_model: self.agent_model,
            agent_effort: self.agent_effort,
            agent_max: self.agent_max,
        }
    }
}

/// What the person last chose a session to run on, in this client: what the
/// next session it makes begins with, each part the owner's default until one
/// is chosen. It lives as long as the client does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picks {
    pub profile: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    /// The changes sent and not answered, by tag: one the owner refuses was
    /// no choice.
    asked: BTreeMap<u64, Picked>,
}

/// The part of a change that is a choice of what to run on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Picked {
    profile: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
}

/// The most changes kept waiting for their answer. The owner answers each, so
/// more than a few is an owner that went, and the oldest are let go.
const ASKED_MOST: usize = 16;

impl Picks {
    /// What the client was started with, as if it were chosen there.
    pub fn new(profile: Option<String>, model: Option<String>, effort: Option<Effort>) -> Self {
        Self {
            profile,
            model,
            effort,
            asked: BTreeMap::new(),
        }
    }

    /// `change` was sent for `session` under `tag`. A child's settings are no
    /// choice for a session of the person's own.
    pub fn ask(&mut self, tag: u64, session: &str, change: &Change) {
        let picked = Picked {
            profile: change.profile.clone(),
            model: change.model.clone(),
            effort: change.effort,
        };
        let empty = picked.profile.is_none() && picked.model.is_none() && picked.effort.is_none();

        if empty || session.contains('/') {
            return;
        }

        self.asked.insert(tag, picked);
        while self.asked.len() > ASKED_MOST {
            self.asked.pop_first();
        }
    }

    /// The owner answered `tag`: a change it took is what the person chose.
    pub fn answered(&mut self, tag: u64, taken: bool) {
        let Some(picked) = self.asked.remove(&tag).filter(|_| taken) else {
            return;
        };

        // As the owner has it: another profile keeps the model chosen, and
        // another of either brings its own effort where none came with it.
        if picked.profile.is_some() || picked.model.is_some() {
            self.effort = None;
        }
        if let Some(profile) = picked.profile {
            self.profile = Some(profile).filter(|name| !name.is_empty());
        }
        if let Some(model) = picked.model {
            self.model = Some(model).filter(|name| !name.is_empty());
        }
        if let Some(effort) = picked.effort {
            self.effort = Some(effort);
        }
    }

    /// Asks for a session on these, running its shells where `shells` says.
    /// An empty `directory` is the owner's to fill.
    pub fn create(
        &self,
        tag: u64,
        directory: String,
        shells: Vec<(Option<String>, String)>,
        auto: bool,
    ) -> Up {
        Up::Create {
            tag,
            profile: self.profile.clone().unwrap_or_default(),
            directory,
            shells,
            auto,
            model: self.model.clone(),
            effort: self.effort,
            archived: false,
        }
    }

    /// The connection went: what was asked on it is not answered.
    pub fn lose(&mut self) {
        self.asked.clear();
    }

    /// The owner refused to make a session of these. The next one is of the
    /// defaults, so a profile since taken out of the file stops nobody twice.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

/// The shell the words of a `shell` command name, and what it is to run its
/// commands with from now on: `[NAME] WHERE`, the name left out where there is
/// one shell to name or the person meant the first. `names` is all there is to
/// name: the shells of the session shown, or those the profile of a session
/// not made yet lists. `None` where there is no shell at all.
///
/// The where goes whole, spaces and all: a directory named `my work` is one
/// directory, and the owner reads it as one word. Nothing is a where when
/// nothing was said after the shell's name, or nothing was said at all.
pub fn launch<'a>(names: impl Iterator<Item = &'a str>, text: &str) -> Option<Launch> {
    let names: Vec<&str> = names.collect();
    let said = text.trim();
    let (first, rest) = said.split_once(char::is_whitespace).unwrap_or((said, ""));
    let named = (names.iter()).position(|name| *name == first);
    let name = match named {
        Some(at) => names[at],
        None => *names.first()?,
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
        name: name.to_owned(),
        words: words.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::launch;
    use std::iter;

    /// The shell named and the words it runs with, as the command read them.
    fn read(names: &[&str], text: &str) -> (String, Vec<String>) {
        let launch = launch(names.iter().copied(), text).expect("a shell to move");

        (launch.name, launch.words)
    }

    #[test]
    fn a_word_that_names_a_shell_moves_that_shell() {
        let shells = ["shell", "db"];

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
        let shells = ["shell"];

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
        assert_eq!(launch(iter::empty(), "here"), None);
    }
}
