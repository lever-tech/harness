//! What became of this run's prompt, and where in the log it is.
//!
//! A connection lost and made again leaves a run with a prompt the owner may
//! or may not have taken: the queue and the log say which, the catchup and
//! the pages of the log say how the turn ended, and every message the owner
//! sends is weighed here rather than in the loop that waits for it.
use super::{Invocation, Link, archived, exit_code, finish, printed, uncertain};
use lh_core::{
    conversation::Role,
    error::{Error, Fact, Result},
};
use lh_host::clock::Clock;
use lh_session::{
    machine::Live,
    protocol::{Down, Event, Glance, PAGE_RECORDS, Runtime, Up},
    record::{Record, Seq},
};
use std::{
    io::Write,
    time::{Duration, Instant},
};

/// The tag of the first prompt or continue submitted by this run. Every
/// request it sends after that takes `SUBMIT` and above, by `Mine::ask`.
pub(super) const SUBMIT: u64 = 3;

/// This client's number for its one prompt.
pub(super) const KEY: u64 = 1;

/// How often a signal is looked for while nothing comes.
const LOOK: Duration = Duration::from_millis(100);

/// The most pages of the log read back to find a turn's end.
pub(super) const TAIL_PAGES: usize = 8;

/// The class `--timeout` ends a run with.
const TIMEOUT: &str = "Timeout";

/// What became of this client's prompt so far, and where in the log it is.
#[derive(Default)]
pub(super) struct Mine {
    /// The session's number for it, once the session has it.
    pub(super) id: Option<u64>,
    /// A turn took it: that turn's end is this run's.
    pub(super) taken: bool,
    /// No prompt was sent: the turn that begins is the one asked to go on.
    pub(super) going: bool,
    /// The reply so far: what the model said since it last called a tool.
    pub(super) answer: String,
    /// The person at the keyboard asked to end it, and the session was told.
    pub(super) stopping: bool,
    /// The prompt's text and the files it sends along: what a resend sends.
    pub(super) text: Option<String>,
    pub(super) load: Vec<String>,
    /// The tag of this run's next request, and of the prompt it resends.
    pub(super) asks: u64,
    pub(super) submit_tag: u64,
    /// The connections that have carried this run, and the one its prompt
    /// was last sent on: a resend belongs to a connection of its own.
    pub(super) generation: u64,
    pub(super) sent_in: u64,
    /// The first record of the log this run has not seen, and the first one
    /// a catchup too long to send left unknown before it.
    pub(super) head: Option<Seq>,
    pub(super) missing: Option<Seq>,
    /// What the last subscription asked for: nothing, on the connection this
    /// run began with.
    pub(super) asked: Option<Seq>,
    /// Where the log ended when the prompt that begins this run went in.
    pub(super) sent_at: Option<Seq>,
    /// The `done` record of the turn this run follows, once it is known.
    pub(super) tail: Option<Seq>,
    /// How many pages were read back for it, and the tag of the one in flight.
    pub(super) tail_pages: usize,
    pub(super) reading: Option<u64>,
    /// How many attempts the way back has made, and how long it has waited.
    pub(super) tries: usize,
    pub(super) waited: Duration,
    /// When `--timeout` runs out, and the seconds it named.
    pub(super) seconds: Option<u64>,
    pub(super) deadline: Option<Instant>,
}

/// What a message from the owner calls for next.
#[derive(Debug)]
pub(super) enum Step {
    /// Nothing: the next message is the one to wait for.
    Wait,
    /// Send this request, then wait for what it brings.
    Send(Up),
    /// This run is over, with this exit code.
    Done(u8),
}

impl Mine {
    /// What a subscription asks the log for: nothing on the connection this
    /// run began with, else every record from the first one it has not seen.
    pub(super) fn wanted(&self) -> Option<Seq> {
        (self.generation > 1).then(|| self.missing.or(self.head).unwrap_or(0))
    }

    /// How long to wait for the next message: a look, or less when
    /// `--timeout` runs out first.
    pub(super) fn wait(&self, clock: &Clock) -> Duration {
        match self.deadline {
            Some(deadline) => deadline.saturating_duration_since(clock.now()).min(LOOK),
            None => LOOK,
        }
    }

    /// Whether `--timeout` ran out while the turn goes on.
    pub(super) fn overdue(&self, clock: &Clock) -> bool {
        !self.stopping
            && self
                .deadline
                .is_some_and(|deadline| clock.now() >= deadline)
    }

    /// The tag of this run's next request: above the three tags its setup
    /// used, and only growing, across a lost connection too, so an answer is
    /// never taken for another request's.
    fn ask(&mut self) -> u64 {
        self.asks += 1;

        SUBMIT + self.asks
    }

    /// The prompt, or the ask to go on: the one place either is built, so a
    /// resend repeats the request exactly, under a tag of its own.
    pub(super) fn submit(&mut self, session: &str) -> Step {
        let tag = self.ask();
        self.submit_tag = tag;
        self.sent_in = self.generation;

        Step::Send(match &self.text {
            Some(text) => Up::Prompt {
                tag,
                session: session.to_owned(),
                key: KEY,
                text: text.clone(),
                load: self.load.clone(),
                files: Vec::new(),
            },
            None => Up::Continue {
                tag,
                session: session.to_owned(),
            },
        })
    }

    /// Takes one message from the owner, and says what follows from it.
    pub(super) fn take(&mut self, down: Down, session: &str, client: &str) -> Result<Step> {
        match down {
            Down::Event { session: of, event } if of == session => {
                self.event(event, session, client)
            }

            Down::Page {
                tag, from, records, ..
            } if Some(tag) == self.reading => self.page(from, &records, session, client),

            // The prompt itself was refused: nothing of it will ever run.
            Down::Failed { tag, error } if tag == self.submit_tag => {
                writeln!(std::io::stderr(), "lh: {}", error.display_detail())?;

                Ok(Step::Done(exit_code(&error.code).max(1)))
            }

            // A page that will not come: the turn is past reading back.
            Down::Failed { tag, .. } if Some(tag) == self.reading => {
                self.reading = None;

                Err(uncertain(session))
            }

            // The owner has the prompt. A prompt sent again says so here and
            // nowhere else when the log before it could not be replayed: a
            // turn will take it, and this run follows that turn's end.
            Down::Done { tag }
                if tag == self.submit_tag && self.id.is_none() && self.sent_in > 1 =>
            {
                self.taken = true;

                Ok(Step::Wait)
            }

            _ => Ok(Step::Wait),
        }
    }

    /// One event of the stream.
    fn event(&mut self, event: Event, session: &str, client: &str) -> Result<Step> {
        match event {
            Event::Head {
                next,
                glance,
                runtime,
                catchup,
                ..
            } => self.join(next, *glance, runtime, &catchup, session, client),

            Event::Record { seq, record } => self.live(seq, &record, client, session),

            // A tree a person attends waits for them, and they are not here.
            Event::Live(Live::Asked { .. }) if self.taken => {
                self.answer.clear();
                writeln!(
                    std::io::stderr(),
                    "lh: a call waits for approval: answer it with `lh --session {session}`"
                )?;

                Ok(Step::Done(4))
            }

            Event::Fault(error) => {
                writeln!(std::io::stderr(), "lh: {}", error.display_detail())?;

                Ok(Step::Done(1))
            }

            _ => Ok(Step::Wait),
        }
    }

    /// One record the live stream carried: its number says whether this run
    /// has seen it already, and whether one it never got came before it.
    fn live(&mut self, seq: Seq, record: &Record, client: &str, session: &str) -> Result<Step> {
        match self.head {
            // A new subscription replays the events of a moment ago.
            Some(head) if seq < head => return Ok(Step::Wait),

            Some(head) if seq > head => {
                return Err(Error::new("RuntimeProtocol")
                    .with(Fact::Detail("record", seq.to_string()))
                    .with(Fact::Detail("next", head.to_string()))
                    .with(Fact::Detail("session", session.to_owned())));
            }

            _ => {}
        }
        self.head = Some(seq + 1);

        self.record(seq, record, client, session)
    }

    /// What one record of the log says about this run's prompt.
    fn record(&mut self, seq: Seq, record: &Record, client: &str, session: &str) -> Result<Step> {
        match record {
            Record::Input(input) if input.client == client && input.key == KEY => {
                self.id = Some(input.id);
            }

            // The turn that begins is the one a `--continue` asked to go on:
            // no prompt of its own carries an input id.
            Record::Started { .. } if self.going && !self.early(seq) => {
                self.taken = true;
            }

            // Somebody took it back before a turn had it.
            Record::Withdrawn { inputs } if !self.taken => {
                if self.id.is_some_and(|id| inputs.contains(&id)) {
                    return Ok(Step::Done(130));
                }
            }

            Record::Message { message, input } => {
                self.taken |= input.is_some() && input == &self.id;

                if !self.taken {
                    return Ok(Step::Wait);
                }

                if message.role == Role::Assistant && message.tool_calls.is_empty() {
                    self.answer
                        .push_str(message.content.as_deref().unwrap_or_default());
                } else {
                    self.answer.clear();
                }
            }

            Record::Done(done) if self.owns(seq) => return finish(done, session).map(Step::Done),

            _ => {}
        }

        Ok(Step::Wait)
    }

    /// A fresh look at the session: what the log holds since this run last
    /// saw it, what became of the prompt meanwhile, and where it goes on.
    fn join(
        &mut self,
        next: Seq,
        glance: Glance,
        runtime: Runtime,
        catchup: &[std::sync::Arc<Record>],
        session: &str,
        client: &str,
    ) -> Result<Step> {
        // Where the subscription that brought this head began, and where what
        // it carried ends: records between the two were never sent, and the
        // run knows they are missing.
        let asked = self.asked;
        self.head = Some(next);
        if let Some(from) = asked {
            let carried = from + catchup.len() as Seq;
            if carried != next {
                self.missing = Some(carried);
            }
            if let Some(step) = self.replay(from, catchup, session, client)? {
                return Ok(step);
            }
        }

        // The queue says whether the prompt still waits for a turn.
        let found = glance
            .queue
            .iter()
            .find(|held| held.client == client && held.key == KEY);
        let queued = found.is_some();
        if let Some(held) = found {
            self.id = self.id.or(Some(held.id));
        }

        // The first head of a run that was never away: the prompt went in
        // after it, so the log from here on is this run's to weigh.
        if asked.is_none() {
            self.sent_at = Some(next);
        }

        if queued {
            return Ok(Step::Wait);
        }

        // Accepted, and waiting no longer: a turn has it.
        if self.id.is_some() {
            self.taken = true;
        }

        // A turn ended, and its `done` is not older than the prompt: the log
        // holds the end this run would otherwise wait for forever.
        if let Some(ended) = runtime.ended
            && self.tail.is_none()
            && (self.taken || !queued)
            && !self.early(ended.seq)
        {
            self.tail = Some(ended.seq);

            return self.read(ended.seq + 1, session);
        }

        // Nothing says the prompt arrived at all: send it again, once for the
        // connection it came back on. The owner drops a key it already took.
        if self.sent_in < self.generation && (self.going || self.id.is_none()) {
            return Ok(self.submit(session));
        }

        Ok(Step::Wait)
    }

    /// A page of the log: followed as if it had just come over the stream,
    /// and read one page further back while it holds neither the turn's end
    /// nor the record its prompt went in at.
    fn page(
        &mut self,
        from: Seq,
        records: &[std::sync::Arc<Record>],
        session: &str,
        client: &str,
    ) -> Result<Step> {
        self.reading = None;
        if records.is_empty() {
            return Err(uncertain(session));
        }
        if let Some(step) = self.replay(from, records, session, client)? {
            return Ok(step);
        }
        // The turn began before this page: one more, while the pages last.
        if self.sent_at.is_some_and(|at| from > at) {
            return self.read(from, session);
        }

        Err(uncertain(session))
    }

    /// Asks for the page that ends at `before`: the turn's end, and the
    /// answer in front of it, as the log holds them.
    fn read(&mut self, before: Seq, session: &str) -> Result<Step> {
        if self.tail_pages >= TAIL_PAGES {
            return Err(uncertain(session));
        }
        self.tail_pages += 1;
        let tag = self.ask();
        self.reading = Some(tag);

        Ok(Step::Send(Up::Read {
            tag,
            session: session.to_owned(),
            before,
            limit: PAGE_RECORDS,
        }))
    }

    /// Follows records the log holds as if each had just come over the
    /// stream, from the record at `from`: the one that ends this run says so.
    fn replay(
        &mut self,
        from: Seq,
        records: &[std::sync::Arc<Record>],
        session: &str,
        client: &str,
    ) -> Result<Option<Step>> {
        for (index, record) in records.iter().enumerate() {
            let seq = from + index as Seq;
            match self.record(seq, record, client, session)? {
                Step::Wait => {}
                step => return Ok(Some(step)),
            }
        }

        Ok(None)
    }

    /// Whether a record at `seq` was written before this run's prompt went
    /// in, where this run knows where its prompt went in.
    fn early(&self, seq: Seq) -> bool {
        self.sent_at.is_some_and(|at| seq < at)
    }

    /// Whether the turn that ended at `seq` is the one this run follows: the
    /// `done` the owner pointed at, or, before that is known, the end of the
    /// turn that took its prompt, which cannot come before the prompt did.
    fn owns(&self, seq: Seq) -> bool {
        match self.tail {
            Some(tail) => seq == tail,
            None => self.taken && !self.early(seq),
        }
    }

    /// The end of a run whose turn has ended: the reply, and the code.
    pub(super) fn settle(
        &mut self,
        code: u8,
        out: &mut dyn Write,
        json: bool,
        invocation: &Invocation<'_>,
        link: &mut Link,
        session: &str,
    ) -> Result<u8> {
        if !json && !self.stopping && !self.answer.is_empty() {
            printed(writeln!(out, "{}", self.answer))?;
        }
        if !self.stopping {
            printed(out.flush())?;
        }
        if code != 0 || self.stopping || !invocation.has("archive") {
            return Ok(code);
        }

        archived(&mut link.connection, session)
    }

    /// Ends the turn when `--timeout` ran out: the session is told to stop,
    /// as a signal tells it, and this run says why it did.
    pub(super) fn over(
        &mut self,
        invocation: &Invocation<'_>,
        link: &mut Link,
        session: &str,
    ) -> Result<u8> {
        let seconds = self.seconds.unwrap_or_default();
        self.stopping = true;
        // The request goes where there is still a way to send it: the run is
        // over either way, and says so.
        let _ = link.halt(invocation, self, session);

        writeln!(
            std::io::stderr(),
            "lh: {session} is over its {seconds} s: the turn was asked to stop"
        )?;

        Ok(exit_code(TIMEOUT))
    }
}
