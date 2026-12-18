//! Where a parent's `agent` calls meet its children.
//!
//! The parent's worker brings a call here as an [`Ask`], with what only it
//! knows already settled: the profile is one the parent may start, the
//! prompt holds what it loads. The answer is the text of the call's result.
use super::{Birth, Host, Registry, Stopping};
use crate::actor::{Mail, Sink, Taken};
use lh_core::{
    conversation::PROMPT_LIMIT,
    grant::Grant,
    model::Effort,
    record::{Dispatch, InputOrigin},
    text,
};
use lh_session::{
    machine::Input,
    record::{Completion, Outcome, Seq, COMPLETION_TEXT_LIMIT, PREVIEW_LIMIT},
    roster::Brief,
};
use std::{
    path::PathBuf,
    sync::Arc,
};

/// An `agent` call, as far as its parent's worker could take it alone.
pub enum Ask {
    /// Boxed: a send is ten times a stop, and both travel in one post.
    Send(Box<Sent>),
    Stop {
        name: String,
    },
}

/// Start the child `name`, or send it its next message. A new child's
/// shells are its own profile's, resolved in `directory`, where its
/// parent's were; it runs under `grant`. `model` and `effort` are what
/// its parent's `agents` entry names, when that entry names them.
pub struct Sent {
    pub name: String,
    pub profile: String,
    pub model: Option<String>,
    pub effort: Option<Vec<Effort>>,
    pub prompt: String,
    pub directory: PathBuf,
    pub dispatch: Dispatch,
    pub grant: Arc<Grant>,
    pub attachment: Option<(String, Vec<u8>)>,
}

/// Takes a call's result: what the call did, or why it could not.
pub type Reply = Box<dyn FnOnce(std::result::Result<String, String>) + Send>;

/// The reply of a send, given once: by the child, or for it when the
/// message is dropped with nobody to take it.
struct Heard {
    name: String,
    reply: Option<Reply>,
}

impl Heard {
    fn say(&mut self, taken: std::result::Result<String, String>) {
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
    /// Takes the `agent` call of the session `parent`.
    pub(super) fn agent(&mut self, parent: String, ask: Ask, reply: Reply) {
        match ask {
            Ask::Send(sent) => {
                let Sent {
                    name,
                    profile,
                    model,
                    effort,
                    prompt,
                    directory,
                    dispatch,
                    grant,
                    attachment,
                } = *sent;

                if let Err(why) = self.sendable(&parent, &name, &prompt, &grant) {
                    reply(Err(why));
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
                    client: lh_session::protocol::PARENT_CLIENT.into(),
                    key: dispatch.parent_bytes,
                    text: prompt,
                    origin: InputOrigin::Parent { dispatch },
                    grant: Some(Box::new(grant.as_ref().clone())),
                };
                self.send(&parent, &name, birth, input, attachment, reply);
            }

            Ask::Stop { name } => {
                let answer = self.stop(&parent, &name);
                reply(Ok(answer));
            }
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

        // Sending to one already in a turn queues behind it; it starts no new
        // turn, so it is under no cap. Only a send that would start an idle
        // child's turn must find room under the tree's cap.
        if !self.busy(&id) {
            let root = parent.split('/').next().expect("a session has an id");
            let prefix = format!("{root}/");
            let running = self
                .live
                .keys()
                .filter(|id| id.starts_with(&prefix) && self.busy(id))
                .count();
            if running >= grant.tree.running as usize {
                return Err(format!(
                    "{running} agents already running under {root}, the most its profile allows"
                ));
            }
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
                    .map(|()| on_it.clone())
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

    /// Marks the completion of child turn `seq` as told to its parent.
    pub(super) fn mark_told(&mut self, child: &str, seq: Seq) {
        if let Some(known) = self.known.get_mut(child)
            && known.told < Some(seq)
        {
            known.told = Some(seq);
        }
    }
}

/// Keeps a completion text one bounded, safe line: controls escaped, no NUL.
pub(super) fn completion_text(text: &str, limit: usize, fallback: &str) -> String {
    let escaped = text::escape(text, &[]);
    let cut = text::prefix(&escaped, limit);

    match text::valid(cut, limit) {
        true => cut.to_owned(),
        false => fallback.to_owned(),
    }
}

/// The one line a completion shows of its child and how the turn ended.
pub(super) fn completion_header(name: &str, brief: &Brief) -> String {
    let state = match (&brief.ended, &brief.fault) {
        (_, Some(fault)) => format!("failed: {fault}"),
        (Some(ended), _) => match (ended.outcome, &ended.error) {
            (Outcome::Completed, _) => "done".into(),
            (Outcome::ApprovalRequired, _) => "needs approval".into(),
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
    let header = format!("{name} ({}): {state} · {turns}", brief.profile);

    completion_text(&header, COMPLETION_TEXT_LIMIT, "child finished")
}

/// The name a completion's full answer is bound to in its parent.
pub(super) fn completion_load(name: &str, seq: Seq) -> String {
    let prefix = "agent-";
    let suffix = format!("-{seq}");
    let mut load = format!("{prefix}{name}{suffix}");
    if load.len() > 64 {
        let room = 64_usize.saturating_sub(prefix.len() + suffix.len());
        let name = text::prefix(name, room);
        load = format!("{prefix}{name}{suffix}");
    }
    debug_assert!(lh_core::conversation::store_named(&load));

    load
}

/// A bounded, escaped start of the child's answer for the digest.
pub(super) fn completion_preview(answer: &str) -> String {
    let preview = completion_text(answer, PREVIEW_LIMIT, "(no answer)");
    match preview.is_empty() {
        true => "(no answer)".into(),
        false => preview,
    }
}

/// Builds a completion before its full answer is stored.
pub(super) fn completion(
    name: &str,
    seq: Seq,
    brief: &Brief,
    answer: &str,
) -> Completion {
    Completion {
        child: name.to_owned(),
        header: completion_header(name, brief),
        load: completion_load(name, seq),
        bytes: answer.len() as u64,
        preview: completion_preview(answer),
        value: None,
        problem: None,
    }
}
