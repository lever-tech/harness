//! The records of a session log: one JSON object per line, appended and never
//! rewritten. A record's place in the log is its address, and every other
//! fact about a session is derived from the records before it.
use lh_core::time::Wall;
use lh_core::{
    argv::Shell,
    conversation::{Message, child_named, store_named},
    error::Error,
    grant::Grant,
    media::Media,
    record::{
        Attempt, DETAIL_LIMIT, Dispatch, Failure, Frame, InputOrigin, PolicyRecord, Settings,
    },
    status::Timing,
    text,
    value::Ref,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt, path::PathBuf};

/// The log format. A change bumps it; there are no converters.
pub const VERSION: u32 = 37;

/// The most of a child answer a completion digest previews.
pub const PREVIEW_LIMIT: usize = 512;
/// The most of a completion header or storage problem a record carries.
pub const COMPLETION_TEXT_LIMIT: usize = 512;

/// A record's ordinal in its log. The `session` record is 0.
pub type Seq = u64;

/// Where a message of the context came from: the record that brought it into
/// the log and, for a message an edit authored, its place among that edit's
/// entries from 1. Stable for the log's life, whatever later records do to
/// the context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(from = "SourceForm", into = "SourceForm")]
pub struct Source {
    pub seq: Seq,
    pub entry: u32,
}

impl Source {
    /// The message a `message` record carries.
    pub fn record(seq: Seq) -> Self {
        Self { seq, entry: 0 }
    }
}

/// A plain record's source is its number; an authored message's is a pair.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum SourceForm {
    Record(Seq),
    Authored(Seq, u32),
}

impl From<SourceForm> for Source {
    fn from(form: SourceForm) -> Self {
        match form {
            SourceForm::Record(seq) => Self { seq, entry: 0 },
            SourceForm::Authored(seq, entry) => Self { seq, entry },
        }
    }
}

impl From<Source> for SourceForm {
    fn from(source: Source) -> Self {
        match source.entry {
            0 => Self::Record(source.seq),
            entry => Self::Authored(source.seq, entry),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    /// The first record, and only the first.
    Session(Header),
    /// Where requests go and what they carry besides the messages.
    Frame(Frame),
    /// The name, profile, effort and shell later turns run with.
    Settings(Settings),
    /// What the session may do from here on, whole: every later decision
    /// was made under it, until the next one.
    Grant(Box<Grant>),
    /// A prompt taken from a client or a parent. It is durable before its
    /// sender hears of it, and waits in the queue for a turn.
    Input(Accepted),
    /// Queued prompts given back unused: their senders hold the text again.
    Withdrawn { inputs: Vec<u64> },
    /// A turn begins.
    Started { turn: u64, at_ms: Wall },
    /// A message enters the context. `input` names the queued prompt a user
    /// message consumes; `completions` names the completion records a digest
    /// message delivers.
    Message {
        message: Box<Message>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        completions: Vec<Seq>,
    },
    /// One exchange with the model, as facts: never content or a credential.
    /// A warm request writes one in no turn: it changed nothing.
    Attempt(Attempt),
    /// Files the request before this carried and a provider refused, and what
    /// it said: no request carries them again, and one that would says that
    /// instead. The attempt that answers the retry without them is what says
    /// whether they were the cause.
    Withheld(Withheld),
    /// The decision for one call, written before the call has any effect.
    Policy(PolicyRecord),
    /// A new context made of kept and authored messages. The history keeps
    /// every message it leaves out.
    Edit(Edit),
    /// The context is again what it was after record `to`. Nothing is undone
    /// and nothing is replayed: the span between stays in the history.
    Rewind { to: Seq },
    /// An `agent` call addressed the child `name`.
    Child {
        name: String,
        profile: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch: Option<Dispatch>,
    },
    /// A child of this session ended a turn. Its full answer is stored as a
    /// value under `load` (or could not be, as `problem` says); the parent is
    /// told in one bounded digest at its next boundary, or woken if idle.
    Completion(Completion),
    /// A turn ended.
    Done(Done),
    /// The person had the session go on by itself at `at_ms`, when the limit
    /// its last turn ended on resets, or took that back. The next turn ends
    /// the wait, whoever begins it.
    Resume {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<Wall>,
    },
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match serde_json::to_string(self) {
            Ok(line) => f.write_str(&line),
            Err(_) => f.write_str("<unprintable record>"),
        }
    }
}

/// What a child's finished turn tells its parent, bounded: the full answer
/// lives in the parent's object store, when it could be stored.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    /// The child's name under its parent.
    pub child: String,
    /// One line saying which child and how its turn ended.
    pub header: String,
    /// The stored name the full answer is bound to, when `value` is present.
    pub load: String,
    /// Bytes of the full answer.
    pub bytes: u64,
    /// A bounded, escaped start of the answer.
    pub preview: String,
    /// The stored answer in the parent's objects/ directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Ref>,
    /// Why the full answer could not be stored, instead of `value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}
impl Completion {
    pub fn valid(&self) -> bool {
        let stored = match (&self.value, &self.problem) {
            (Some(value), None) => {
                value.valid()
                    && value.bytes == self.bytes
                    && self.bytes <= lh_core::value::VALUE_LIMIT
            }
            (None, Some(problem)) => text::valid(problem, COMPLETION_TEXT_LIMIT),
            _ => false,
        };

        stored
            && child_named(&self.child)
            && text::valid(&self.header, COMPLETION_TEXT_LIMIT)
            && store_named(&self.load)
            && text::valid(&self.preview, PREVIEW_LIMIT)
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub version: u32,
    /// The shells, in the profile's order, until a `settings` record
    /// names others.
    pub shells: Vec<Shell>,
    /// Where on the owner's machine the session's shells ran when it began:
    /// what a shell set anew, or one of an agent the session starts, reads
    /// `$PWD` and its relative directories from.
    pub directory: PathBuf,
    pub created_ms: Wall,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Accepted {
    /// The session's own number for it, from 1.
    pub id: u64,
    /// Who sent it and their number for it. A sender's numbers only grow, so
    /// a prompt sent twice over a bad connection is taken once.
    pub client: String,
    pub key: u64,
    pub text: String,
    /// The bytes of `text` the sender wrote, when files sent along follow
    /// them: what comes back to a sender who takes the prompt back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<usize>,
    /// Media files attached to the prompt, stored in `objects/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Media>,
    pub at_ms: Wall,
    #[serde(default, skip_serializing_if = "InputOrigin::is_view")]
    pub origin: InputOrigin,
}

/// Files one refusal took out of the requests after it, until one without
/// them says whether they were why it was refused.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Withheld {
    /// The files, as the messages that carried them name them, each once.
    pub files: Vec<Media>,
    /// What the provider said of the request that carried them, bounded as a
    /// failure's.
    pub detail: String,
}

/// What the attempt that answered a withholding proves about its files: the
/// retry that followed left them out, so what became of it says whether they
/// were the reason the request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// No attempt answered the retry yet, or none the log kept: nothing
    /// proves the files were the cause, and nothing proves they were not.
    Out,
    /// The retry without them was accepted: the refusal was theirs.
    Accepted,
    /// The retry failed otherwise: what the provider refused was the request
    /// that carried them, and this failure is something else.
    Past,
    /// The retry without them was refused the same way: they were not the
    /// cause, so they go again.
    Refused,
    /// The retry without them was never answered: the turn ended first, so
    /// nothing says what the provider would have made of it. The files go
    /// again, as they do after a refusal that was not theirs.
    Unanswered,
}

impl Standing {
    /// Whether the provider took a request it answered with `status` and
    /// `error`: one notion of accepted, which both a file a request proves
    /// and a withholding an attempt confirms are read by. A 2xx whose answer
    /// then failed is no proof that the body was read.
    pub fn took(error: Option<&str>, status: u16) -> bool {
        error.is_none() && (200..300).contains(&status)
    }

    /// How an attempt ended in `error` with `status`: whether it got past the
    /// refusal a withholding answers.
    pub fn of(error: Option<&str>, status: u16) -> Self {
        match error {
            Some(Error::PROVIDER_REJECTED) if status == 400 => Self::Refused,
            _ if Self::took(error, status) => Self::Accepted,
            _ => Self::Past,
        }
    }
}

impl Withheld {
    pub fn valid(&self) -> bool {
        let digests: BTreeSet<&str> = self.files.iter().map(Media::sha256).collect();

        !self.files.is_empty()
            && digests.len() == self.files.len()
            && text::valid(&self.detail, DETAIL_LIMIT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    /// The harness refreshed the context: it begins again from notes of
    /// what the log holds.
    Compaction,
    /// The user rewrote it.
    Manual,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub kind: EditKind,
    pub entries: Vec<Entry>,
    /// The frame that goes with the new context, when the edit changes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Frame>,
}

/// One message of an edited context: one the log already holds, named by its
/// source, or a new one.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Entry {
    Keep(Source),
    New(Box<Message>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    /// A call needs an approval nobody was there to give.
    ApprovalRequired,
    /// The user stopped it.
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Done {
    pub turn: u64,
    pub outcome: Outcome,
    /// What failed, for `failed` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    /// When the limit it failed on resets, where the provider said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_ms: Option<Wall>,
    /// Every millisecond of the turn, in exactly one phase.
    pub timing: Timing,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn written(record: &Record) -> Value {
        serde_json::to_value(record).unwrap()
    }

    #[test]
    fn a_source_is_a_number_or_a_pair() {
        let plain = json!({"type": "rewind", "to": 7});
        let record: Record = serde_json::from_value(plain.clone()).unwrap();
        assert_eq!(written(&record), plain);

        let edit = json!({
            "type": "edit",
            "kind": "compaction",
            "entries": [3, [5, 2], {"role": "user", "content": "summary"}],
        });
        let record: Record = serde_json::from_value(edit.clone()).unwrap();
        assert_eq!(written(&record), edit);

        let Record::Edit(edit) = record else {
            panic!("an edit");
        };
        assert_eq!(edit.entries[0], Entry::Keep(Source::record(3)));
        assert_eq!(edit.entries[1], Entry::Keep(Source { seq: 5, entry: 2 }));
    }

    #[test]
    fn a_request_is_taken_by_an_answer_with_no_error_and_a_2xx_alone() {
        assert!(Standing::took(None, 200) && Standing::took(None, 299));
        assert!(!Standing::took(None, 400) && !Standing::took(None, 199));
        // A reply that broke off after a 2xx was no answer the provider took.
        assert!(!Standing::took(Some(Error::INCOMPLETE_RESPONSE), 200));
        assert!(!Standing::took(Some(Error::CANCELLED), 200));

        // The one notion, read the same way by what a file is proven by and
        // by what a withholding is confirmed by.
        assert_eq!(Standing::of(None, 200), Standing::Accepted);
        assert_eq!(
            Standing::of(Some(Error::INCOMPLETE_RESPONSE), 200),
            Standing::Past
        );
        assert_eq!(
            Standing::of(Some(Error::PROVIDER_REJECTED), 400),
            Standing::Refused
        );
        assert_eq!(Standing::of(None, 400), Standing::Past);
    }

    #[test]
    fn an_unknown_field_or_type_is_refused() {
        let extra = json!({"type": "started", "turn": 1, "at_ms": 2, "more": true});
        assert!(serde_json::from_value::<Record>(extra).is_err());

        let unknown = json!({"type": "resumed"});
        assert!(serde_json::from_value::<Record>(unknown).is_err());
    }
}
