//! The seam between the engine and every effect: the journal, the views,
//! the clock, the session's files, the provider and the credential. The
//! engine calls a host; a host never calls back into the engine.
use crate::model::{Exchange, ModelRequest};
use lh_core::{
    error::{Error, Result},
    event::Event,
    history::History,
    media::{Kind, Urls},
    record::Record,
    time::Moment,
};

/// Where a run may stop: between steps, or in a cancellable wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    /// Never blocks: fails `Cancelled` once the run was stopped.
    Step,
    /// Waits until the moment, and fails `Cancelled` as soon as the run is
    /// stopped.
    Until(Moment),
}

/// What running the credential source again gave (TRN02).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    /// A new credential, which the host attaches from now on.
    Renewed,
    /// The credential the provider just refused, again.
    Same,
}

pub trait Host {
    /// The session's history, folded from every record appended so far.
    fn history(&self) -> &History;
    /// Appends a record to the journal and folds it into the history. A
    /// failed write faults the journal.
    fn append(&mut self, record: Record) -> Result<()>;
    /// Whether the journal faulted: it takes no more records.
    fn failed(&self) -> bool;
    /// Reports an event to the live file and the views.
    fn observe(&mut self, event: Event) -> Result<()>;
    fn now(&self) -> Moment;
    fn pause(&mut self, at: Boundary) -> Result<()>;
    /// The conversation's files as data URLs, each read back and checked:
    /// still there, unchanged, and of a type in `taken`.
    fn media(&mut self, taken: &[Kind]) -> Result<Urls>;
    /// One attempt: the host attaches the credential and the backend's
    /// headers, sends the body, and decodes the reply as it streams.
    fn post(&mut self, request: ModelRequest<'_>) -> Exchange;
    /// Runs the credential source again, after the provider refused it.
    fn renew_credential(&mut self) -> Result<Renewal>;
    /// `error`, a refused credential, with how to fix it.
    fn credential_failure(&self, error: Error) -> Error;
}
