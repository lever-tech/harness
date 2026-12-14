//! Where a parent's `agent` calls meet its children.
//!
//! The parent's worker brings a call here as an [`Ask`], with what only it
//! knows already settled: the profile is one the parent may start, the
//! prompt holds what it loads. The answer is the text of the call's result.
use super::{Birth, CHILDREN, Host, Post, Registry, Stopping};
use crate::actor::{Mail, Report, Sink, Taken};
use lh_core::{
    conversation::PROMPT_LIMIT,
    error::{Error, Result},
    grant::Grant,
    model::Effort,
    record::{Dispatch, InputOrigin},
    text,
    time::Moment,
};
use lh_host::{cancel, file::Directory, session::id};
use lh_session::{
    machine::Input,
    protocol::PARENT_CLIENT,
    record::{Outcome, Seq},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

/// An `agent` call, as far as its parent's worker could take it alone.
#[allow(clippy::large_enum_variant)]
pub enum Ask {
    /// Start the child `name`, or send it its next message. A new child's
    /// shells are its own profile's, resolved in `directory`, where its
    /// parent's were; it runs under `grant`. `model` and `effort` are what
    /// its parent's `agents` entry names, when that entry names them.
    Send {
        name: String,
        profile: String,
        model: Option<String>,
        effort: Option<Vec<Effort>>,
        prompt: String,
        directory: PathBuf,
        dispatch: Dispatch,
        grant: Arc<Grant>,
        attachment: Option<(String, Vec<u8>)>,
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

/// Delivers a wait result on the registry thread, reporting whether the caller accepted it.
pub(crate) type Deliver = Box<dyn FnOnce() -> bool + Send>;
type Commit = Box<dyn FnOnce(Vec<String>, Deliver) + Send>;

/// Delivers a persisted wait result to its parent on the registry thread and
/// commits `known.told` / `known.given` only when delivery succeeds.
pub struct Ack(Option<Commit>);

impl Ack {
    pub(crate) fn noop() -> Self {
        Self(None)
    }

    pub(crate) fn new(done: impl FnOnce(Vec<String>, Deliver) + Send + 'static) -> Self {
        Self(Some(Box::new(done)))
    }

    /// Runs `deliver` on the registry thread and commits marks only if it returns `true`.
    /// Child names in `undelivered` (e.g. oversized answers omitted past `PARTS_LIMIT`)
    /// are excluded from `known.given` so they are not falsely marked already given.
    pub fn deliver(
        mut self,
        undelivered: Vec<String>,
        deliver: impl FnOnce() -> bool + Send + 'static,
    ) {
        match self.0.take() {
            Some(done) => done(undelivered, Box::new(deliver)),
            None => {
                let _ = deliver();
            }
        }
    }

    /// Commits `known.told` and `known.given` directly (used by unit tests with
    /// synchronous delivery).
    pub fn confirm(self) {
        self.deliver(Vec::new(), || true);
    }
}

/// Formats multi-child `wait` sections into one bounded text block: groups
/// completed `AlreadyGiven` children into one trailing summary line, separates
/// consecutive header-only lines with `\n`, and separates answer bodies with `\n\n`.
pub fn format_wait<E>(
    sections: &[Section],
    mut body: impl FnMut(&Section, &str) -> std::result::Result<String, E>,
) -> std::result::Result<String, E> {
    let mut text = String::new();
    let mut already_given = Vec::new();
    let mut wrote_any = false;
    let mut prev_had_body = false;

    for section in sections {
        if matches!(section.body, Some(Body::AlreadyGiven)) {
            already_given.push(section.name.as_str());
            continue;
        }

        let has_body = matches!(section.body, Some(Body::Answer(_)));
        if wrote_any {
            if prev_had_body || has_body {
                text.push_str("\n\n");
            } else {
                text.push('\n');
            }
        }
        wrote_any = true;
        prev_had_body = has_body;
        text.push_str(&section.header);

        if let Some(Body::Answer(answer)) = &section.body {
            text.push('\n');
            text.push_str(&body(section, answer)?);
        }
    }

    if !already_given.is_empty() {
        if wrote_any {
            text.push_str("\n\n");
        }
        text.push_str("already given: ");
        text.push_str(&already_given.join(", "));
    }

    text.push('\n');
    Ok(text)
}

/// Takes a call's result: `Err` when the call did nothing, along with an [`Ack`]
/// to confirm once the result has been persisted and delivered to the parent.
pub type Reply = Box<dyn FnOnce(std::result::Result<Answer, String>, Ack) + Send>;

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
    /// Completed child whose answer was already given to the parent (grouped into one summary line).
    AlreadyGiven,
}

/// What the registry answers for an `agent` call: plain wording (`Send`/`Stop`),
/// or a `Wait` with child status headers separated from child answer bodies.
#[derive(Debug)]
pub enum Answer {
    Plain(String),
    Wait { sections: Vec<Section> },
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

        reply(
            taken.map_err(|why| format!("{name} did not take the message: {why}")),
            Ack::noop(),
        );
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
                model,
                effort,
                prompt,
                directory,
                dispatch,
                grant,
                attachment,
            } => {
                if let Err(why) = self.sendable(&parent, &name, &prompt, &grant) {
                    reply(Err(why), Ack::noop());
                    return;
                }

                let birth = Birth {
                    tree: None,
                    directory: Some(directory),
                    profile,
                    grant: Some(grant.clone()),
                    // A child starts from its own profile, where the profile says.
                    shells: Vec::new(),
                    // A child runs on its parent's entry's model when it names
                    // one; else on the model its own profile names, and at the
                    // effort its entry prefers, else its profile's.
                    model,
                    effort,
                };

                // The key is the parent's record of this send, so a send
                // repeated after a crash is taken once.
                let input = Input::Prompt {
                    own: None,
                    files: Vec::new(),
                    attended: false,
                    client: PARENT_CLIENT.into(),
                    key: dispatch.parent_bytes,
                    text: prompt,
                    origin: InputOrigin::Parent { dispatch },
                    grant: Some(Box::new(grant.as_ref().clone())),
                };
                self.send(&parent, &name, birth, input, attachment, reply);
            }

            Ask::Wait {
                mut names,
                timeout_s,
            } => {
                let mut seen = BTreeSet::new();
                names.retain(|name| seen.insert(name.clone()));

                let runs = |name: &&String| self.busy(&child(&parent, name));
                let running: Vec<_> = names.iter().filter(runs).cloned().collect();

                // One that ended before the wait came, and that its parent
                // has not heard of, is what the wait is for.
                let news = |name: &&String| self.news(&child(&parent, name));
                let finished = names.iter().find(news).cloned();

                if running.is_empty() || finished.is_some() || timeout_s == Some(0) {
                    self.answer_wait(&parent, &names, reply);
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

            Ask::Stop { name } => {
                let answer = self.stop(&parent, &name);
                reply(Ok(Answer::Plain(answer)), Ack::noop());
            }
        }
    }

    /// The parent no longer waits in `call`: it is answered now.
    pub(super) fn kill(&mut self, parent: &str, call: &str) {
        let asked = |wait: &Wait| wait.parent == parent && wait.call == call;

        if let Some(index) = self.waits.iter().position(asked) {
            let wait = self.waits.swap_remove(index);
            self.answer_wait(&wait.parent, &wait.names, wait.reply);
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

        if let Some((id, _)) = self.live.iter().find(|(id, entry)| match entry.stopping {
            None => false,
            Some((Stopping::SelfOnly, _)) => parent == id.as_str(),
            Some((Stopping::Tree, _)) => {
                parent == id.as_str() || parent.starts_with(&format!("{id}/"))
            }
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
    fn send(
        &mut self,
        parent: &str,
        name: &str,
        birth: Birth,
        input: Input,
        attachment: Option<(String, Vec<u8>)>,
        reply: Reply,
    ) {
        let id = child(parent, name);
        let on_it = format!("{name} ({}) is on it\n", birth.profile);
        let mut heard = Heard {
            name: name.to_owned(),
            reply: Some(reply),
        };
        let taken = Sink::new(move |taken: Taken| {
            heard.say(
                taken
                    .map(|()| Answer::Plain(on_it.clone()))
                    .map_err(|error| error.display_detail().to_owned()),
            );
            false
        });

        let mail = Mail::Submit {
            input,
            load: Vec::new(),
            attached: Vec::new(),
            uploads: attachment.into_iter().collect(),
            mark: 0,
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
        let busy = self.busy(&id);
        if !busy && !descendants {
            return format!("{name} is idle: nothing to stop\n");
        }

        let _ = self.stop_tree(&id, true);
        if busy && let Some(entry) = self.live.get_mut(&id) {
            entry.parent_stop_mark = Some(entry.mark);
        }

        format!("{name} is stopping\n")
    }

    /// Answers the waits that are over: a child that ran is idle, or the
    /// time is up.
    pub(super) fn settle(&mut self, now: Moment) {
        let mut index = 0;

        while index < self.waits.len() {
            let wait = &self.waits[index];

            let idle = |name: &String| !self.busy(&child(&wait.parent, name));
            let finished = wait.running.iter().any(idle);
            let late = wait.until.is_some_and(|until| until <= now);

            if !finished && !late {
                index += 1;
                continue;
            }

            let wait = self.waits.swap_remove(index);
            self.answer_wait(&wait.parent, &wait.names, wait.reply);
        }

        self.rest();
    }

    /// Commits `known.told` and `known.given` after confirmed parent delivery.
    pub(super) fn commit_delivered(&mut self, told: Vec<(String, Seq)>, given: Vec<(String, Seq)>) {
        for (id, seq) in told {
            if let Some(known) = self.known.get_mut(&id)
                && known.told < Some(seq)
            {
                known.told = Some(seq);
            }
        }
        for (id, seq) in given {
            if let Some(known) = self.known.get_mut(&id)
                && known.given < Some(seq)
            {
                known.given = Some(seq);
            }
        }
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

            let (input, told) = match news.is_empty() {
                true if runs => continue,
                true => (Input::Rested { key }, Vec::new()),
                false => {
                    let (text, told) = self.notice(&parent, &news);
                    let input = Input::Prompt {
                        own: None,
                        files: Vec::new(),
                        attended: false,
                        client: CHILDREN.into(),
                        key,
                        text,
                        origin: InputOrigin::Children,
                        grant: None,
                    };
                    (input, told)
                }
            };

            self.rests.remove(&parent);
            if self.forward_one(&parent, Mail::Input(input), None).is_ok() {
                self.commit_delivered(told, Vec::new());
            }
        }
    }

    /// Whether `id` ended a turn that its parent has not been told of.
    /// Turns the parent itself stopped via `Ask::Stop` already advance `told`.
    fn news(&self, id: &str) -> bool {
        let Some(known) = self.known.get(id).filter(|_| !self.busy(id)) else {
            return false;
        };

        known
            .brief
            .ended
            .as_ref()
            .is_some_and(|ended| known.told < Some(ended.seq))
    }

    /// How the agents `names` stand, a line each, after finishing unwaited.
    fn notice(&self, parent: &str, names: &[String]) -> (String, Vec<(String, Seq)>) {
        let mut text = String::from("Agents finished while unwaited (use `wait` to read):\n");
        let empty = BTreeMap::new();
        let mut told = Vec::new();

        for name in names {
            let (line, mark) = self.line(parent, name, &empty);
            text.push_str(&line);
            text.push('\n');
            if let Some(mark) = mark {
                told.push(mark);
            }
        }

        (text, told)
    }

    /// Answers a wait, offloading any cold child log reads off the registry
    /// thread and committing `known.told`/`known.given` only once delivery is confirmed.
    fn answer_wait(&mut self, parent: &str, names: &[String], reply: Reply) {
        let mut agents_dir = None;
        let mut cold = Vec::new();
        for name in names {
            let id = child(parent, name);
            if self.known.contains_key(&id) || self.live.contains_key(&id) || !id::valid_id(&id) {
                continue;
            }
            let dir = agents_dir.get_or_insert_with(|| {
                self.locate(parent)
                    .and_then(|parent_path| id::place(&parent_path, "agents"))
            });
            if let Some(dir) = dir.as_ref()
                && id::place(dir, name).is_some()
            {
                cold.push(id);
            }
        }

        if cold.is_empty() {
            let empty = BTreeMap::new();
            self.finish_wait(parent, names, &empty, reply);
            return;
        }

        let slot = match self.fs.reserve() {
            Ok(slot) => slot,
            Err(error) => {
                reply(Err(error.report(false)), Ack::noop());
                return;
            }
        };

        let root = self.root.clone();
        let parent = parent.to_owned();
        let names = names.to_vec();
        let inbox = self.inbox.clone();

        let _ = slot.send(Box::new(move |flag| {
            let mut loaded = Vec::with_capacity(cold.len());

            for id in cold {
                if cancel::check(flag).is_err() {
                    loaded.push((id, Err(Error::new(Error::CANCELLED))));
                    continue;
                }
                let report = id::find(&root, &id)
                    .ok_or_else(|| super::unknown(&id))
                    .and_then(|path| Directory::open(&path))
                    .and_then(|dir| Report::read(&dir));
                loaded.push((id, report));
            }

            let _ = inbox.send(Post::WaitLoaded {
                parent,
                names,
                loaded,
                reply,
            });
        }));
    }

    /// Incorporates cold child reports read off-thread and delivers the wait answer.
    pub(super) fn wait_loaded(
        &mut self,
        parent: &str,
        names: &[String],
        loaded: Vec<(String, Result<Report>)>,
        reply: Reply,
    ) {
        let mut errors = BTreeMap::new();

        for (id, result) in loaded {
            if let Err(error) = &result
                && error.name() == Error::CANCELLED
            {
                reply(Err(Error::new(Error::CANCELLED).report(false)), Ack::noop());
                return;
            }
            if self.known.contains_key(&id) || self.live.contains_key(&id) {
                continue;
            }
            match result {
                Ok(report) => self.learn(&id, report, false),
                Err(error) => {
                    errors.insert(id, error);
                }
            }
        }

        self.finish_wait(parent, names, &errors, reply);
    }

    fn finish_wait(
        &self,
        parent: &str,
        names: &[String],
        errors: &BTreeMap<String, Error>,
        reply: Reply,
    ) {
        let Standing {
            answer,
            told,
            given,
        } = self.standing(parent, names, errors);
        let ack = if told.is_empty() && given.is_empty() {
            Ack::noop()
        } else {
            let inbox = self.inbox.clone();
            let prefix = format!("{parent}/");
            Ack::new(move |undelivered, deliver| {
                let mut given = given;
                if !undelivered.is_empty() {
                    given.retain(|(id, _)| {
                        !id.strip_prefix(&prefix)
                            .is_some_and(|name| undelivered.iter().any(|u| u == name))
                    });
                }
                if let Err(std::sync::mpsc::SendError(Post::Delivered { deliver, .. })) = inbox
                    .send(Post::Delivered {
                        deliver,
                        told,
                        given,
                    })
                {
                    let _ = deliver();
                }
            })
        };

        reply(Ok(answer), ack);
    }

    /// How the children `names` stand: a section each.
    fn standing(
        &self,
        parent: &str,
        names: &[String],
        errors: &BTreeMap<String, Error>,
    ) -> Standing {
        let alone = names.len() == 1;
        let mut sections = Vec::with_capacity(names.len());
        let mut told = Vec::new();
        let mut given = Vec::new();
        for name in names {
            let part = self.section(parent, name, alone, errors);
            sections.push(part.section);
            if let Some(mark) = part.told {
                told.push(mark);
            }
            if let Some(mark) = part.given {
                given.push(mark);
            }
        }

        Standing {
            answer: Answer::Wait { sections },
            told,
            given,
        }
    }

    /// How one child stands, in a header line; then its last answer when it is
    /// idle. Among others, an answer its parent was given already is not
    /// said again: a wait for that child `alone` says it.
    fn section(
        &self,
        parent: &str,
        name: &str,
        alone: bool,
        errors: &BTreeMap<String, Error>,
    ) -> Sectioned {
        let (header, told) = self.line(parent, name, errors);
        let id = child(parent, name);

        if self.busy(&id) {
            return Sectioned {
                section: Section::plain(name, header),
                told,
                given: None,
            };
        }
        let Some(known) = self.known.get(&id) else {
            return Sectioned {
                section: Section::plain(name, header),
                told,
                given: None,
            };
        };
        let Some(answer) = known.answer.clone() else {
            return Sectioned {
                section: Section::plain(name, header),
                told,
                given: None,
            };
        };

        let ended = known.brief.ended.as_ref().map(|ended| ended.seq);
        let already = known.given.is_some() && known.given >= ended;

        let (header, body, given) = if already && !alone {
            let completed = known.brief.fault.is_none()
                && known
                    .brief
                    .ended
                    .as_ref()
                    .is_some_and(|ended| ended.outcome == Outcome::Completed);
            if completed {
                (header, Some(Body::AlreadyGiven), None)
            } else {
                (format!("{header} · already given"), None, None)
            }
        } else {
            (
                header,
                Some(Body::Answer(answer)),
                ended.map(|seq| (id, seq)),
            )
        };

        Sectioned {
            section: Section {
                name: name.into(),
                header,
                body,
            },
            told,
            given,
        }
    }

    /// How one child stands, in a line, and the `ended.seq` to commit to
    /// `known.told` once delivery to the parent is confirmed.
    fn line(
        &self,
        parent: &str,
        name: &str,
        errors: &BTreeMap<String, Error>,
    ) -> (String, Option<(String, Seq)>) {
        let id = child(parent, name);

        if let Some(error) = errors.get(&id) {
            let missing = [Error::UNKNOWN_SESSION, Error::FILE_NOT_FOUND];
            let line = match missing.contains(&error.name()) {
                true => format!("{name}: not started"),
                false => format!("{name}: unreadable: {}", error.report(false)),
            };
            return (line, None);
        }

        let busy = self.busy(&id);
        let Some(known) = self.known.get(&id) else {
            let line = if self.live.contains_key(&id) {
                format!("{name}: running")
            } else {
                format!("{name}: not started")
            };
            return (line, None);
        };

        let told_mark = (!busy)
            .then(|| {
                known
                    .brief
                    .ended
                    .as_ref()
                    .map(|ended| (id.clone(), ended.seq))
            })
            .flatten();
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

        (
            format!("{name} ({}): {state} · {turns}", brief.profile),
            told_mark,
        )
    }
}

/// One child's ended sequence to commit after delivery.
type Mark = (String, Seq);

/// Assembled wait reply together with the marks to commit once delivered.
struct Standing {
    answer: Answer,
    told: Vec<Mark>,
    given: Vec<Mark>,
}

/// One child's section together with the marks to commit once delivered.
struct Sectioned {
    section: Section,
    told: Option<Mark>,
    given: Option<Mark>,
}
