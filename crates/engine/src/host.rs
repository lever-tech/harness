//! The seam between the engine and every effect: the journal, the views,
//! the clock, the session's files, the provider and the credential. The
//! engine calls a host; a host calls back only into
//! [`crate::admission::service`], while an effect waits.
use crate::model::ModelRequest;
use lh_core::{
    error::{Error, Result},
    event::Event,
    history::History,
    media::{Kind, Urls},
    record::Record,
    time::Moment,
};

/// Opaque registration identity. Hosts fence stale boundaries against the
/// registration they returned; the engine never inspects its native sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildWatch(u64);
impl ChildWatch {
    pub const fn new(identity: u64) -> Self {
        Self(identity)
    }
}

/// Where a run may stop: between steps, or in a cancellable wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    /// Admission transaction after Done; the host may close an idle worker.
    Idle { due: Option<Moment> },
    /// Never blocks: returns the current input and stop/force intent.
    Step,
    /// Cancellable backoff: waits until the moment or a stop/force intent.
    Until(Moment),
    /// Child changes, admissions or control, with only the caller's deadline.
    /// A `stopped` run waits for its children: only another stop of them,
    /// a close or a force ends this wait, never the stop it already had.
    Child {
        watch: ChildWatch,
        until: Option<Moment>,
        stopped: bool,
    },
}

/// What running the credential source again gave (TRN02).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    /// A new credential, which the host attaches from now on.
    Renewed,
    /// The credential the provider just refused, again.
    Same,
}

pub struct Ruling {
    pub action: lh_core::policy::Action,
    pub why: Option<String>,
}
#[derive(Default)]
pub struct Inbox {
    pub inputs: Vec<u64>,
    pub intent: crate::input::Intent,
    pub settings: Option<crate::settings::EngineSettings>,
    pub close: bool,
}
pub trait Host {
    fn diagnose(&mut self, error: Error) -> Error;
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error;
    /// One bounded read-only owner projection, serviced on this same stack.
    fn service_reads(&mut self);
    fn acknowledgements(&mut self) -> Vec<crate::admission::Acknowledgement>;
    fn acknowledged(&mut self, route: u64, result: Result<()>);
    fn sync_acknowledgements(&mut self) -> Result<()>;
    fn admissions(&mut self) -> Vec<crate::admission::Command>;
    fn admission_guard(&self, route: u64) -> Result<()>;
    fn append_accept(&mut self, record: Record, defer: bool) -> Result<()>;
    /// Nonblocking route completion, after the journal's required sync.
    fn receipt(&mut self, route: u64, result: Result<u64>, fresh: bool);
    fn next(&mut self, at: Boundary) -> Inbox;
    fn begin_run(
        &mut self,
        task: &lh_core::event::Task,
        initial: Option<&crate::input::Accepted>,
    ) -> Result<()>;
    /// Atomically check cancellation and fence this identity's actual
    /// insertion. Receiving it at an arbitrary Step never takes this fence.
    fn delivering(&mut self, id: &crate::input::Id) -> Result<()>;
    fn consumed(&mut self, id: &crate::input::Id);
    /// Register every name before capturing any chunk of the activity snapshot.
    fn watch_children(&mut self, names: &[String]) -> Result<ChildWatch>;
    fn unwatch_children(&mut self, watch: ChildWatch);
    /// Existence only, never a claim of original issuance.
    fn saved_output(&self, number: usize) -> Option<String>;
    /// Signal only. Completion/deadline decisions belong to the engine.
    fn stop_child(&mut self, name: &str);
    fn children_waiting(&mut self, waiting: bool);
    /// Signal reporting handles only; child owners retain real cleanup.
    fn release_children(&mut self);
    /// Attach native repair locations without changing the engine's outcome.
    fn failure(&self, error: Error) -> Error;
    fn stamp_done(&self, done: &mut Record);
    fn end_run(&mut self, end: &crate::input::Completion);
    fn transition(
        &mut self,
        end: &crate::input::Completion,
        next: Option<&crate::input::Accepted>,
        forced: bool,
    ) -> Result<bool>;

    fn shell(&self) -> &lh_core::argv::Argv;
    fn sync_decisions(&mut self) -> Result<()>;
    fn sync_inputs(&mut self) -> Result<()>;

    /// The session's history, folded from every record appended so far.
    fn history(&self) -> &History;
    /// Appends a record to the journal and folds it into the history. A
    /// failed write faults the journal.
    fn append(&mut self, record: Record) -> Result<()>;
    /// Whether the journal faulted: it takes no more records.
    fn failed(&self) -> bool;
    fn phase(&mut self, phase: lh_core::status::Phase, call: Option<&str>) -> Result<()>;
    /// Reports an event to the live lines and the views.
    fn observe(&mut self, event: Event) -> Result<()>;
    fn now(&self) -> Moment;
    /// The conversation's files as data URLs, each read back and checked:
    /// still there, unchanged, and of a type in `taken`.
    fn media(&mut self, taken: &[Kind]) -> Result<Urls>;
    /// One model attempt, started promptly: its response head. One effect
    /// runs at a time, and its native worker owns only bounded execution
    /// data, never History, a journal, the decoder or an engine callback.
    /// Every effect method services [`crate::admission::service`] while it
    /// waits; a mailbox/control wake is not EOF or Interrupted.
    fn post(&mut self, request: ModelRequest<'_>) -> Result<Head>;
    /// The attempt's next bytes, or None at its end and after it.
    fn read(&mut self) -> Result<Option<Vec<u8>>>;
    /// Abandon the attempt's unread transport bytes, wake its bounded
    /// producer and wait until it ended. Without an attempt, nothing.
    fn close(&mut self);
    /// The credential, or with `renew` the source run again after the
    /// provider refused it.
    fn credential(&mut self, renew: bool) -> Result<Renewal>;
    /// Asks a policy program for its ruling on `input`.
    fn consult(
        &mut self,
        program: &lh_core::argv::Argv,
        input: &serde_json::Value,
    ) -> Result<Ruling>;
    /// The user's answer to `request`, or None when nobody can answer.
    fn ask(
        &mut self,
        request: &crate::tools::Request,
        why: &str,
    ) -> Result<Option<lh_core::policy::Approval>>;
    /// One approved call: a shell effect with its saved input opened at this
    /// boundary, an already-approved MCP server/tool, or an admitted/captured
    /// child action (waiting decisions stay in the engine; `finished` names
    /// the child a wait ended on while others still run).
    fn tool(&mut self, request: &crate::tools::Request, finished: Option<&str>) -> Result<Ran>;
    /// Which of `names` run and which `dispatches` reached their child.
    fn probe(
        &mut self,
        names: &[String],
        dispatches: &[(String, lh_core::record::Dispatch)],
    ) -> Result<crate::ChildActivity>;
    /// Cancel/join native warming, appending its billing.
    fn drain(&mut self) -> Result<()>;
    /// Only terminal, completely framed accounting may arm warming.
    fn metering(&mut self, usage: Option<lh_core::usage::Usage>);
    /// Rewrites `error`, a refused credential, to say how to fix it.
    fn credential_failure(&self, error: Error) -> Error;
}

/// HTTP metadata, with no credential or native connection.
#[derive(Clone, Default)]
pub struct Head {
    pub status: u16,
    pub event_stream: bool,
    pub retry_after: Option<u64>,
    pub request_id: Option<String>,
    pub affinity: Option<String>,
}
/// A call's message and the reason the batch stops, or the host's reason for
/// not starting it.
pub type Ran = std::result::Result<(lh_core::conversation::Message, Option<Error>), String>;
/// The engine-owned reader beneath the unchanged framing and decoder stack.
pub trait Reply: std::io::Read {
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error;
    fn head(&self) -> Head;
    fn bytes(&self) -> usize;
    fn now(&self) -> Moment;
    fn observe(&mut self, event: Event) -> Result<()>;
}
