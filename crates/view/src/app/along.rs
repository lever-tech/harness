//! Files a person sends along with a prompt.
//!
//! A draft names a file of a mount as `@MOUNT/PATH`. The name stays in the
//! prompt, and the owner ends the prompt with what the file holds when it
//! is sent: a piece of text written once goes with any prompt, and a skill
//! the model is not shown is still the person's to hand it.
//!
//! Which files there are is the owner's to say, for the profile of the
//! session shown. Only a name it listed is a mention: any other word that
//! begins so is text, as it is where no mount gives a file.
use super::{
    App, Intent,
    menus::{self, Choice, Stage},
};
use crate::{command::Action, menu::Menu};
use lh_session::protocol::{Loadable, Up};

/// What a mention begins with.
pub(super) const SIGIL: char = '@';

/// The files of one profile, as the owner last listed them.
#[derive(Default)]
pub(super) struct Along {
    /// The profile they were asked for: none before the first asking.
    profile: Option<String>,
    files: Vec<Loadable>,
    /// The tag of an asking not answered yet.
    asked: Option<u64>,
    /// The draft is a prompt of the way in, sent once the files are known.
    pub(super) waits: bool,
}

impl Along {
    /// The connection went: what was asked will not be answered.
    pub(super) fn lose(&mut self) {
        self.asked = None;
        self.profile = None;
    }
}

impl App {
    /// Asks the owner for the files of the shown session's profile, when
    /// they are not known, or `again` to have them as they are now.
    pub(super) fn files(&mut self, again: bool, intents: &mut Vec<Intent>) {
        if self.lost.is_some() || !self.view.follows() || self.along.asked.is_some() {
            return;
        }

        let profile = &self.view.mirror.glance.profile;
        let known = self.along.profile.as_ref() == Some(profile);

        if known && !again {
            return;
        }
        if !known {
            self.along.files.clear();
            self.along.profile = Some(profile.clone());
        }

        self.tag += 1;
        self.along.asked = Some(self.tag);

        intents.push(Intent::Send(Up::Loadable {
            tag: self.tag,
            profile: profile.clone(),
        }));
    }

    /// The owner answered the asking of `tag`, with the files or with
    /// none it could list. False when the tag was for something else.
    pub(super) fn listed(
        &mut self,
        tag: u64,
        files: Vec<Loadable>,
        intents: &mut Vec<Intent>,
    ) -> bool {
        if self.along.asked != Some(tag) {
            return false;
        }
        self.along.asked = None;

        // A name with a space in it ends where the space is: it cannot
        // be mentioned.
        let spelled = |file: &Loadable| !file.name.contains(char::is_whitespace);
        self.along.files = files.into_iter().filter(spelled).collect();

        let asks = |stage: &&mut Stage| stage.text == Some(Action::Load);

        if let Some(stage) = self.menus.iter_mut().find(asks) {
            stage.menu.relist(
                items(&self.along.files),
                |a, b| matches!((a, b), (Choice::File(a), Choice::File(b)) if a == b),
            );
        }

        if std::mem::take(&mut self.along.waits) {
            self.act(Action::Send, intents);
        }
        true
    }

    /// The sigil was typed in the draft. Where it begins a word and there
    /// are files, it asks for one, and says so.
    pub(super) fn mention(&mut self, intents: &mut Vec<Intent>) -> bool {
        let begins = self.view.composer.begins_word();

        if !begins || self.along.files.is_empty() {
            return false;
        }

        self.load(intents);
        true
    }

    /// Lists the files, to put the one chosen in the draft.
    pub(super) fn load(&mut self, intents: &mut Vec<Intent>) {
        if self.along.files.is_empty() {
            return self.tell("no mount of the profile holds a file to send along".into());
        }

        self.menus.push(Stage {
            menu: Menu::new("send along · a file of a mount", items(&self.along.files)),
            text: Some(Action::Load),
            held: None,
            sessions: false,
            search: None,
        });

        // What is listed is what there was: the next look is at what
        // there is.
        self.files(true, intents);
    }

    /// Puts `text` in the draft where the caret is.
    pub(super) fn write(&mut self, text: &str) {
        if self.view.composer.paste(text).is_err() {
            self.tell("the draft is at its size limit".into());
        }
    }

    /// The files `draft` mentions, each once, in its order.
    pub(super) fn mentioned(&self, draft: &str) -> Vec<String> {
        let listed = |name: &&str| self.along.files.iter().any(|file| file.name == **name);
        let mut names: Vec<String> = Vec::new();

        for word in draft.split_whitespace() {
            let Some(name) = word.strip_prefix(SIGIL) else {
                continue;
            };

            // A sentence may end at a mention.
            let bare = name.trim_end_matches(|ch: char| ch.is_ascii_punctuation());

            if let Some(name) = [name, bare].into_iter().find(listed)
                && !names.iter().any(|known| known == name)
            {
                names.push(name.into());
            }
        }
        names
    }
}

fn items(files: &[Loadable]) -> Vec<crate::menu::Item<Choice>> {
    let item = |file: &Loadable| {
        let choice = Choice::File(file.name.clone());

        menus::item(&file.name, &file.about, String::new(), choice)
    };

    files.iter().map(item).collect()
}
