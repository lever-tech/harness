//! Where a parent's `agent` calls meet its children.
//!
//! The parent's worker brings a call here as an [`Ask`], with what only it
//! knows already settled: the profile is one the parent may start, the
//! prompt holds what it loads. The answer is the text of the call's result.
use super::{Birth, CHILDREN, Host, PARENT, Registry};
use crate::actor::{Mail, Report, Sink, Taken};
use lh_core::{
    conversation::PROMPT_LIMIT,
    error::Error,
    grant::Grant,
    record::{Dispatch, InputOrigin},
    text,
    time::Moment,
};
use lh_session::{machine::Input, record::Outcome};
use std::{path::PathBuf, sync::Arc};

/// An `agent` call, as far as its parent's worker could take it alone.
pub enum Ask {
    /// Start the child `name`, or send it its next message. A new child's
    /// shells are its own profile's, resolved in `directory`, where its
    /// parent's were; it runs under `grant`.
    Send {
        name: String,
        profile: String,
        prompt: String,
        directory: PathBuf,
        dispatch: Dispatch,
        grant: Arc<Grant>,
    },
    /// Say how the children stand once one of those that run is idle, or
    /// after `timeout_s`. With 0, at once.
    Wait {
        names: Vec<String>,
        timeout_s: Option<u32>,
    },
    Stop {
        name: String,
    },
}

/// Takes the text of a call's result: `Err` when the call did nothing.
pub type Reply = Box<dyn FnOnce(std::result::Result<Answer, String>) + Send>;

/// One child's standing in a `wait` answer: its status header line and optional body.
#[derive(Debug)]
pub struct Section {
    pub name: String,
    pub header: String,
    pub body: Option<Body>,
}

impl Section {
    fn plain(name: &str, header: String) -> Self {
        Self {
            name: name.into(),
            header,
            body: None,
        }
    }
}

/// The body under a child's status header line in a `wait` answer.
#[derive(Debug)]
pub enum Body {
    /// Exact answer from an idle child (always for a single-child wait; newly given for multi-child).
    Answer(Arc<str>),
    /// Registry note when a multi-child wait suppresses an already-given answer.
    Note(String),
}

/// What the registry answers for an `agent` call: plain wording (`Send`/`Stop`),
/// or a `Wait` with child status headers separated from child answer bodies.
#[derive(Debug)]
pub enum Answer {
    Plain(String),
    Wait {
        preface: Option<String>,
        sections: Vec<Section>,
    },
}

impl Answer {
    /// Full registry text without truncation or `store` redaction.
    pub fn text(&self) -> String {
        match self {
            Self::Plain(text) => text.clone(),
            Self::Wait { preface, sections } => {
                let mut text = String::new();
                if let Some(preface) = preface {
                    text.push_str(preface);
                }
                for (index, section) in sections.iter().enumerate() {
                    if index > 0 || preface.is_some() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&section.header);
                    match &section.body {
                        None => {}
                        Some(Body::Answer(answer)) => {
                            text.push('\n');
                            text.push_str(answer);
                        }
                        Some(Body::Note(note)) => {
                            text.push('\n');
                            text.push_str(note);
                        }
                    }
                }
                text.push('\n');
                text
            }
        }
    }

    /// Exact answer of an explicit single-child idle wait, if present.
    pub fn value(&self) -> Option<&str> {
        let Self::Wait { sections, .. } = self else {
            return None;
        };
        let [section] = sections.as_slice() else {
            return None;
        };
        match &section.body {
            Some(Body::Answer(answer)) => Some(answer),
            _ => None,
        }
    }

    /// Newly-given idle child answers of a multi-child wait.
    pub fn parts(&self) -> Vec<(&str, &str)> {
        let Self::Wait { sections, .. } = self else {
            return Vec::new();
        };
        if sections.len() <= 1 {
            return Vec::new();
        }
        sections
            .iter()
            .filter_map(|section| match &section.body {
                Some(Body::Answer(answer)) => Some((section.name.as_str(), answer.as_ref())),
                _ => None,
            })
            .collect()
    }
}

pub(super) struct Wait {
    parent: String,
    call: String,
    names: Vec<String>,
    /// The children that ran when the wait began: one of them ends it.
    running: Vec<String>,
    pub(super) until: Option<Moment>,
    reply: Reply,
}

/// The reply of a send, given once: by the child, or for it when the
/// message is dropped with nobody to take it.
struct Heard {
    name: String,
    reply: Option<Reply>,
}

impl Heard {
    fn say(&mut self, taken: std::result::Result<Answer, String>) {
        let Some(reply) = self.reply.take() else {
            return;
        };
        let name = &self.name;

        reply(taken.map_err(|why| format!("{name} did not take the message: {why}")));
    }
}

impl Drop for Heard {
    fn drop(&mut self) {
        self.say(Err("SessionGone".into()));
    }
}

fn child(parent: &str, name: &str) -> String {
    format!("{parent}/{name}")
}

impl<H: Host> Registry<H> {
    /// Takes the `agent` call `call` of the session `parent`.
    pub(super) fn agent(
        &mut self,
        parent: String,
        call: String,
        ask: Ask,
        reply: Reply,
        now: Moment,
    ) {
        match ask {
            Ask::Send {
                name,
                profile,
                prompt,
                directory,
                dispatch,
                grant,
            } => {
                if let Err(why) = self.sendable(&parent, &name, &prompt, &grant) {
                    return reply(Err(why));
                }

                let birth = Birth {
                    tree: None,
                    directory: Some(directory),
                    profile,
                    grant: Some(grant.clone()),
                    // A child starts from its own profile, where the profile says.
                    shells: Vec::new(),
                };

                // The key is the parent's record of this send, so a send
                // repeated after a crash is taken once.
                let input = Input::Prompt {
                    own: None,
                    attended: false,
                    client: PARENT.into(),
                    key: dispatch.parent_bytes,
                    text: prompt,
                    origin: InputOrigin::Parent { dispatch },
                    grant: Some(Box::new(grant.as_ref().clone())),
                };
                self.send(&parent, &name, birth, input, reply);
            }

            Ask::Wait { names, timeout_s } => {
                let runs = |name: &&String| self.busy(&child(&parent, name));
                let running: Vec<_> = names.iter().filter(runs).cloned().collect();

                // One that ended before the wait came, and that its parent
                // has not heard of, is what the wait is for.
                let news = |name: &&String| self.news(&child(&parent, name));
                let finished = names.iter().find(news).cloned();

                if running.is_empty() || finished.is_some() || timeout_s == Some(0) {
                    reply(Ok(self.standing(&parent, &names, finished.as_deref())));
                    return;
                }

                self.waits.push(Wait {
                    parent,
                    call,
                    names,
                    running,
                    until: timeout_s.map(|s| now.after(u64::from(s) * 1000)),
                    reply,
                });
            }

            Ask::Stop { name } => reply(Ok(Answer::Plain(self.stop(&parent, &name)))),
        }
    }

    /// The parent no longer waits in `call`: it is answered now.
    pub(super) fn kill(&mut self, parent: &str, call: &str) {
        let asked = |wait: &Wait| wait.parent == parent && wait.call == call;

        if let Some(index) = self.waits.iter().position(asked) {
            let wait = self.waits.swap_remove(index);
            let text = self.standing(&wait.parent, &wait.names, None);
            (wait.reply)(Ok(text));
        }
    }

    /// Why the child `name` of `parent` cannot be sent `prompt` now, as
    /// far as can be said without asking it.
    fn sendable(
        &self,
        parent: &str,
        name: &str,
        prompt: &str,
        grant: &Grant,
    ) -> std::result::Result<(), String> {
        let id = child(parent, name);

        if let Some((id, _)) = self.live.iter().find(|(id, entry)| {
            entry.stopping && (parent == id.as_str() || parent.starts_with(&format!("{id}/")))
        }) {
            return Err(format!(
                "{id} is stopping: no agent starts under it until it is idle"
            ));
        }

        // A session refuses such a prompt, and has no view to tell.
        if !text::valid(prompt, PROMPT_LIMIT) {
            return Err(format!(
                "the message for {name}, with what it loads, must be text of at most {} KiB",
                PROMPT_LIMIT / 1024
            ));
        }

        if self.busy(&id) {
            return Err(format!(
                "{name} is still on its last message: wait for it, or stop it"
            ));
        }

        let root = parent.split('/').next().expect("a session has an id");
        let prefix = format!("{root}/");
        let running = self
            .live
            .keys()
            .filter(|id| id.starts_with(&prefix) && self.busy(id))
            .count();
        if running >= grant.tree.running as usize {
            return Err(format!(
                "{running} agents already running under {root}, the most its profile allows: wait for one first"
            ));
        }

        Ok(())
    }

    /// Sends the child its message. The call is answered once the child
    /// has taken it, or with why it did not: only the child can say
    /// whether it may be started so, and has room.
    fn send(&mut self, parent: &str, name: &str, birth: Birth, input: Input, reply: Reply) {
        let id = child(parent, name);

        let on_it = format!(
            "{name} ({}) is on it; {{\"wait\": [\"{name}\"]}} waits for its answer\n",
            birth.profile
        );
        let mut heard = Heard {
            name: name.to_owned(),
            reply: Some(reply),
        };
        let taken = Sink::new(move |taken: Taken| {
            heard.say(taken.map(|()| Answer::Plain(on_it.clone())));
            false
        });

        let mail = Mail::Submit {
            input,
            load: Vec::new(),
            taken,
        };

        // A child that cannot be opened says so through `taken`.
        let _ = self.forward(&id, mail, Some(&birth));
    }

    fn stop(&mut self, parent: &str, name: &str) -> String {
        let id = child(parent, name);

        let prefix = format!("{id}/");
        let descendants = self
            .live
            .keys()
            .any(|child| child.starts_with(&prefix) && self.busy(child));
        if !self.busy(&id) && !descendants {
            return format!("{name} is idle: nothing to stop\n");
        }
        let _ = self.forward(&id, Mail::Input(Input::Stop), None);

        format!("{name} is stopping: {{\"wait\": [\"{name}\"]}} waits until it has\n")
    }

    /// Answers the waits that are over: a child that ran is idle, or the
    /// time is up.
    pub(super) fn settle(&mut self, now: Moment) {
        let mut index = 0;

        while index < self.waits.len() {
            let wait = &self.waits[index];

            let idle = |name: &&String| !self.busy(&child(&wait.parent, name));
            let finished = wait.running.iter().find(idle).cloned();
            let late = wait.until.is_some_and(|until| until <= now);

            if finished.is_none() && !late {
                index += 1;
                continue;
            }

            let wait = self.waits.swap_remove(index);
            let text = self.standing(&wait.parent, &wait.names, finished.as_deref());
            (wait.reply)(Ok(text));
        }

        self.rest();
    }

    /// Answers the parents whose turns rest for their agents. One that
    /// ended a turn its parent was not told of is named to it, in the
    /// owner's words only: what an agent said is a call's result, never a
    /// prompt. When none is left running, the parent's turn may end.
    fn rest(&mut self) {
        let resting: Vec<_> = self
            .rests
            .iter()
            .map(|(id, key)| (id.clone(), *key))
            .collect();

        for (parent, key) in resting {
            // Its turn ended some other way.
            if !self.busy(&parent) {
                self.rests.remove(&parent);
                continue;
            }

            let prefix = format!("{parent}/");
            let name = |id: &String| {
                let name = id.strip_prefix(&prefix)?;
                (!name.contains('/')).then(|| name.to_owned())
            };
            let mut names: Vec<_> = self.known.keys().filter_map(name).collect();
            names.extend(self.live.keys().filter_map(name));
            names.sort();
            names.dedup();

            let news: Vec<_> = (names.iter())
                .filter(|name| self.news(&child(&parent, name)))
                .cloned()
                .collect();
            let runs = names.iter().any(|name| self.busy(&child(&parent, name)));

            let input = match news.is_empty() {
                true if runs => continue,
                true => Input::Rested { key },
                false => Input::Prompt {
                    own: None,
                    attended: false,
                    client: CHILDREN.into(),
                    key,
                    text: self.notice(&parent, &news),
                    origin: InputOrigin::Children,
                    grant: None,
                },
            };

            self.rests.remove(&parent);
            let _ = self.forward_one(&parent, Mail::Input(input), None);
        }
    }

    /// Whether `id` ended a turn by itself that its parent was not told of.
    fn news(&self, id: &str) -> bool {
        let Some(known) = self.known.get(id).filter(|_| !self.busy(id)) else {
            return false;
        };
        let ended = known.brief.ended.as_ref();

        ended.is_some_and(|ended| {
            // Whoever stopped it knows.
            ended.outcome != Outcome::Cancelled && known.told < Some(ended.seq)
        })
    }

    /// How the agents `names` stand, a line each, and how to hear them.
    fn notice(&mut self, parent: &str, names: &[String]) -> String {
        let mut text = String::from("Agents you started ended a turn you did not wait for:\n\n");

        for name in names {
            text.push_str(&self.line(parent, name));
            text.push('\n');
        }

        let quoted: Vec<_> = names.iter().map(|name| format!("\"{name}\"")).collect();
        text.push_str(&format!(
            "\n{{\"wait\": [{}]}} gives what they said\n",
            quoted.join(", ")
        ));
        text
    }

    /// How the children `names` stand: a section each. A wait that ended on
    /// one child first says how to wait for the rest.
    fn standing(&mut self, parent: &str, names: &[String], finished: Option<&str>) -> Answer {
        let preface = finished.and_then(|name| {
            let runs = |other: &&String| self.busy(&child(parent, other));
            let others: Vec<_> = names
                .iter()
                .filter(runs)
                .map(|other| format!("\"{other}\""))
                .collect();

            (!others.is_empty()).then(|| {
                format!(
                    "{name} is done; the others still run: {{\"wait\": [{}]}} waits for them",
                    others.join(", ")
                )
            })
        });

        let alone = names.len() == 1;
        let sections = names
            .iter()
            .map(|name| self.section(parent, name, alone))
            .collect();

        Answer::Wait { preface, sections }
    }

    /// How one child stands, in a header line; then its last answer when it is
    /// idle. Among others, an answer its parent was given already is not
    /// said again: a wait for that child `alone` says it.
    fn section(&mut self, parent: &str, name: &str, alone: bool) -> Section {
        let header = self.line(parent, name);
        let id = child(parent, name);

        if self.busy(&id) {
            return Section::plain(name, header);
        }
        let Some(known) = self.known.get_mut(&id) else {
            return Section::plain(name, header);
        };
        let Some(answer) = known.answer.clone() else {
            return Section::plain(name, header);
        };

        let ended = known.brief.ended.as_ref().map(|ended| ended.seq);
        let given = known.given.is_some() && known.given >= ended;

        let body = if given && !alone {
            Body::Note(format!(
                "answer given before; {{\"wait\": [\"{name}\"]}} repeats it"
            ))
        } else {
            known.given = ended;
            Body::Answer(answer)
        };

        Section {
            name: name.into(),
            header,
            body: Some(body),
        }
    }

    /// How one child stands, in a line. Its parent is told by it how the
    /// child's last turn ended.
    fn line(&mut self, parent: &str, name: &str) -> String {
        let id = child(parent, name);

        // A child this process has not run is read from its log.
        if !self.known.contains_key(&id) && !self.live.contains_key(&id) {
            let dir = self.directory(&id, false);

            match dir.and_then(|dir| Report::read(&dir)) {
                Ok(report) => self.learn(&id, report),
                Err(error) => {
                    let missing = [Error::UNKNOWN_SESSION, Error::FILE_NOT_FOUND];

                    return match missing.contains(&error.name()) {
                        true => format!("{name}: not started"),
                        false => format!("{name}: unreadable: {}", error.report(false)),
                    };
                }
            }
        }

        let busy = self.busy(&id);
        let Some(known) = self.known.get_mut(&id) else {
            return format!("{name}: running");
        };
        if !busy {
            known.told = known.brief.ended.as_ref().map(|ended| ended.seq);
        }
        let brief = &known.brief;

        let state = match (&brief.ended, &brief.fault) {
            _ if busy => match brief.phase {
                Some(phase) => format!("running · {}", phase.label()),
                None => "running".into(),
            },
            (_, Some(fault)) => format!("failed: {fault}"),
            (Some(ended), _) => match (ended.outcome, &ended.error) {
                (Outcome::Completed, _) => "done".into(),
                (Outcome::ApprovalRequired, _) => {
                    format!("needs approval: the user can give it in `lh --session {id}`")
                }
                (Outcome::Cancelled, _) => "stopped".into(),
                (Outcome::Failed, Some(error)) => format!("failed: {error}"),
                (Outcome::Failed, None) => "failed".into(),
            },
            (None, None) if brief.turns > 0 => "interrupted".into(),
            (None, None) => "not started".into(),
        };

        let turns = match brief.turns {
            1 => "1 turn".into(),
            turns => format!("{turns} turns"),
        };

        let mut parts = vec![state, turns];
        parts.extend(brief.usage.cost());

        format!("{name} ({}): {}", brief.profile, parts.join(" · "))
    }
}
