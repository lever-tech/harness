//! What became of this run's prompt, and where in the log it is.
//!
//! A connection lost and made again leaves a run with a prompt the owner may
//! or may not have taken: the queue and the log say which, the catchup and
//! the pages of the log say how the turn ended, and every message the owner
//! sends is weighed here rather than in the loop that waits for it.
//!
//! The log does not say whose a turn is: another client's turn may end in the
//! same session while this run is away, and its end is the session's last end
//! whichever client asked for the turn. So a turn's end is this run's only
//! when the log also holds the record that took this run's prompt, in the
//! order the log keeps them.
use super::{
    Invocation, Link, Problem, events::Event as Told, exit_code, finish, printed, uncertain,
};
use lh_client::{
    protocol::{Delta, Down, Event, Glance, Live, PAGE_RECORDS, Runtime, Up, WireError},
    record::{Record, Seq},
};
use lh_core::{
    conversation::Role,
    error::{Error, Fact, Result},
};
use lh_host::{cancel, clock::Clock};
use std::{
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};

/// The tag of the first prompt or continue submitted by this run. Every
/// request it sends after that takes `SUBMIT` and above, by `Mine::ask`.
pub(super) const SUBMIT: u64 = 3;

/// This client's number for its one prompt.
pub(super) const KEY: u64 = 1;

/// How often a signal is looked for while nothing comes.
pub(super) const LOOK: Duration = Duration::from_millis(100);

/// The least a wait may be: a deadline already passed is found by the check
/// that follows the wait, and a wait of nothing would run the loop on the spot.
pub(super) const SLICE: Duration = Duration::from_millis(1);

/// The most pages of the log read back to find what became of one prompt.
pub(super) const TAIL_PAGES: usize = 8;

/// How long this run keeps to a turn it was told to stop: past it the turn is
/// the session's to finish, and this run says what it did and leaves.
pub(super) const STOP_LIMIT: Duration = Duration::from_secs(10);

/// The class `--timeout` ends a run with.
const TIMEOUT: &str = "Timeout";

/// What a run over its time says it did: which of the two clocks it was, and
/// whether the session's stop went in -- a stop that did not go in is not
/// said to have gone in, and neither is a withdraw said to be a stop.
pub(super) fn over_said(session: &str, seconds: u64, timed_out: bool, stopped: bool) -> String {
    match (timed_out, stopped) {
        (true, true) => {
            format!("{session} is over its {seconds} s: the turn was asked to stop")
        }
        (true, false) => format!("{session} is over its {seconds} s: no stop went in"),
        (false, true) => format!(
            "{session} was asked to stop {} s ago and its turn has not ended",
            STOP_LIMIT.as_secs()
        ),
        (false, false) => format!(
            "{session} was to be stopped {} s ago: no stop went in",
            STOP_LIMIT.as_secs()
        ),
    }
}

/// What became of this client's prompt so far, and where in the log it is.
#[derive(Default)]
pub(super) struct Mine {
    /// The session's number for it, once the session has it.
    pub(super) id: Option<u64>,
    /// The record of the log that holds it, and the record that took it: a
    /// turn has it only where the log says the prompt entered its context.
    pub(super) recorded: Option<Seq>,
    pub(super) consumed: Option<Seq>,
    /// No prompt was sent: the turn that begins is the one asked to go on, and
    /// the record that begins that turn is the record that took the request.
    pub(super) going: bool,
    /// The session's word that it took what this run sent, for a run that only
    /// goes on with it: the turn that began is this run's to stop, before any
    /// record of the log says it began.
    pub(super) begun: bool,
    /// The reply so far: what the model said since it last called a tool.
    pub(super) answer: String,
    /// What the last message brought for the reader of `--json`, and whether
    /// it was told the beginning of a reply no record holds yet.
    pub(super) events: Vec<Told>,
    pub(super) partial: bool,
    /// Why this run failed, once it has.
    pub(super) problem: Option<Problem>,
    /// The person at the keyboard asked to end it, and when: nothing new goes
    /// in once asked, and a stop nothing answers is bounded by `STOP_LIMIT`.
    pub(super) stopping: bool,
    pub(super) stopped_at: Option<Instant>,
    /// The connection whose session was told to end what this run sent, and
    /// with which request: each class goes in once on a connection, and the
    /// one made after it is told again.
    pub(super) told: Option<(u64, Class)>,
    /// The session's word that the prompt went back before a turn took it:
    /// the record that names it is the only thing that says so.
    pub(super) taken_back: bool,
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
    /// The first record of the log this run has not seen, and the first record
    /// of the span it holds whole: records below it are the pages' to bring.
    pub(super) head: Option<Seq>,
    pub(super) low: Option<Seq>,
    /// The first record of the log this run has not folded: the catchup that
    /// brings the log back and the pages that reach further into it may carry
    /// the same record, and what it says is this run's once.
    pub(super) seen: Seq,
    /// What the last subscription asked for: nothing, on the connection this
    /// run began with.
    pub(super) asked: Option<Seq>,
    /// Where the log ended when the request that begins this run went in.
    pub(super) sent_at: Option<Seq>,
    /// Whether a read-back is gathering pages, the pages it has gathered so
    /// far — each with the record it begins at, newest first — and how many it
    /// has asked for: none of them is read before the rest of the hole is.
    pub(super) looking: bool,
    pub(super) gathered: Vec<(Seq, Vec<Arc<Record>>)>,
    pub(super) pages: usize,
    pub(super) reading: Option<u64>,
    /// How many attempts the way back has made, and how long it has waited.
    pub(super) tries: usize,
    pub(super) waited: Duration,
    /// When `--timeout` runs out, and the seconds it named.
    pub(super) seconds: Option<u64>,
    pub(super) deadline: Option<Instant>,
}

/// What a request that ends this run's work is: a prompt taken back, or the
/// session's turn stopped. Which one was told is part of being told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Class {
    Withdraw,
    Stop,
}

/// What ending this run's own work takes: a prompt no turn has taken is
/// taken back by its id, and only the turn that took it is stopped.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Halt {
    /// Nothing of this run's is there to end.
    Nothing,
    /// A prompt sent and not named by the session yet: still this run's, and
    /// no request end it by until the session says which prompt it is.
    Waiting,
    /// A prompt waiting for a turn, by the id the session names it with.
    Withdraw(u64),
    /// A turn that has the prompt: the session's stop ends it.
    Stop,
}

impl Halt {
    /// The request this halt takes, where there is one to send: a prompt the
    /// session has not named yet has nothing to end it by.
    pub(super) fn class(&self) -> Option<Class> {
        match self {
            Halt::Nothing | Halt::Waiting => None,
            Halt::Withdraw(..) => Some(Class::Withdraw),
            Halt::Stop => Some(Class::Stop),
        }
    }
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
    /// Whether a turn has this run's prompt: only the log says so, by holding
    /// the record that took it.
    pub(super) fn taken(&self) -> bool {
        self.consumed.is_some()
    }

    /// What a subscription asks the log for: nothing on the connection this
    /// run began with, else every record from the first one it has not seen.
    pub(super) fn wanted(&self) -> Option<Seq> {
        (self.generation > 1).then(|| self.head.unwrap_or(0))
    }

    /// How long to wait for the next message: a look, or less when
    /// `--timeout` runs out first, and never nothing at all.
    pub(super) fn wait(&self, clock: &Clock) -> Duration {
        // A run with something still to tell before it goes waits for a
        // message: a deadline it is already over would have it look every
        // millisecond and find nothing the message does not bring.
        if self.stopping && !self.released(clock) {
            return LOOK;
        }

        match self.deadline {
            Some(deadline) => deadline
                .saturating_duration_since(clock.now())
                .clamp(SLICE, LOOK),
            None => LOOK,
        }
    }

    /// Whether this run has to end now: its own `--timeout` runs out whether
    /// or not it is stopping, and a stop no turn answered is bounded too.
    pub(super) fn overdue(&self, clock: &Clock) -> bool {
        self.timed_out(clock) || self.kept_waiting(clock)
    }

    /// Records that the person at the keyboard asked for the turn to end, and
    /// when: the bound on waiting for it starts there.
    pub(super) fn stop_requested(&mut self, clock: &Clock) {
        self.stopping = true;
        self.stopped_at.get_or_insert_with(|| clock.now());
    }

    /// What ending this run's own work takes now. A prompt the session has
    /// not named is not sent a stop for: the stop would be for whatever runs
    /// instead, and the turn this run began would go on without it.
    pub(super) fn halt(&self) -> Halt {
        // The prompt went back before a turn took it: nothing of this run's
        // is left to end, whatever the session does now.
        if self.taken_back {
            return Halt::Nothing;
        }

        // A turn that took the prompt is ended by the session's stop, whether
        // or not the prompt was ever named: a run that only goes on with a
        // session sent none of its own, and only a withdraw needs an id. The
        // session's word that it took the request says the same of a turn the
        // log has not shown this run yet.
        if self.taken() || self.begun {
            return Halt::Stop;
        }

        match self.id {
            Some(id) => Halt::Withdraw(id),
            // What this run sent is with the session and unanswered: only the
            // session can say which turn is this run's, and a stop now would
            // be for whatever runs instead.
            None if self.going || self.text.is_some() => Halt::Waiting,
            None => Halt::Nothing,
        }
    }

    /// Whether there is nothing of this run's left to tell before it may go:
    /// nothing to end, a withdraw the session said it took back, a stop told
    /// on the connection that carries this run now, or the bound a stop no
    /// turn answers has passed.
    pub(super) fn released(&self, clock: &Clock) -> bool {
        if self.kept_waiting(clock) {
            return true;
        }

        match self.halt() {
            Halt::Nothing => true,
            Halt::Waiting => false,
            // Sending a withdraw is not taking the prompt back: the turn may
            // have taken it between the log this run read and the session's
            // word. Only the record says the prompt went back.
            Halt::Withdraw(..) => self.taken_back,
            // A stop has no record of its own: it went in, and the turn it
            // ends is the session's to write.
            Halt::Stop => !self.untold(),
        }
    }

    /// Whether the request this run's halt takes now has yet to be sent on the
    /// connection that carries it: the session hears each class once, so a
    /// withdraw that went in does not stand for the stop that follows it.
    pub(super) fn untold(&self) -> bool {
        match self.halt().class() {
            // Nothing to send: nothing was told, and nothing is owed.
            None => true,
            Some(class) => self.told != Some((self.generation, class)),
        }
    }

    /// Whether the session's stop is what went in for this run, on the
    /// connection that carries it now: the only thing said of a run's end.
    pub(super) fn stopped(&self) -> bool {
        self.halt() == Halt::Stop && !self.untold()
    }

    /// Whether `--timeout` ran out, whatever else is going on.
    fn timed_out(&self, clock: &Clock) -> bool {
        self.deadline
            .is_some_and(|deadline| clock.now() >= deadline)
    }

    /// Whether a turn this run stopped is taking longer than `STOP_LIMIT` to
    /// end: a session that does not answer its stop is not waited on forever.
    fn kept_waiting(&self, clock: &Clock) -> bool {
        self.stopped_at
            .is_some_and(|at| clock.now().saturating_duration_since(at) >= STOP_LIMIT)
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

            // The session took what this run sent. A continue's word is that
            // the turn it asked for has begun -- a prompt's is only that the
            // session took it, which may be a place in the queue behind a
            // turn -- so only the first names a turn of this run's to stop.
            Down::Done { tag } if tag == self.submit_tag => {
                if self.going {
                    self.begun = true;
                }

                Ok(Step::Wait)
            }

            // The prompt itself was refused: nothing of it will ever run.
            Down::Failed { tag, error } if tag == self.submit_tag => {
                self.failed(&error)?;

                Ok(Step::Done(exit_code(&error.code).max(1)))
            }

            // A page that will not come: what became of the prompt is past
            // reading back.
            Down::Failed { tag, .. } if Some(tag) == self.reading => {
                self.reading = None;

                Err(uncertain(session))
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
            Event::Live(Live::Asked { call, why, .. }) if self.taken() => {
                self.answer.clear();
                self.events.push(Told::Approval { id: call, why });
                writeln!(
                    std::io::stderr(),
                    "lh: a call waits for approval: answer it with `lh --session {session}`"
                )?;

                Ok(Step::Done(4))
            }

            Event::Live(live) => {
                self.arriving(live);

                Ok(Step::Wait)
            }

            Event::Fault(error) => {
                self.failed(&error)?;

                Ok(Step::Done(1))
            }

            _ => Ok(Step::Wait),
        }
    }

    /// What the session refused or stopped on, said to whoever reads this run.
    fn failed(&mut self, error: &WireError) -> Result<()> {
        self.problem = Some(Problem::new(&error.code, Some(error.display_detail())));
        writeln!(std::io::stderr(), "lh: {}", error.display_detail())?;

        Ok(())
    }

    /// A piece of the reply that is arriving: this run's to tell once a turn
    /// has its prompt, and nothing while the log is read back, since what it
    /// belongs to is not known yet.
    fn arriving(&mut self, live: Live) {
        if !self.taken() || self.looking {
            return;
        }

        let told = match live {
            Live::Delta(Delta::Reasoning(text)) => Told::ReasoningDelta { text },
            Live::Delta(Delta::Text(text)) => Told::TextDelta { text },
            Live::Dropped => return self.discard(),
            _ => return,
        };

        self.partial = true;
        self.events.push(told);
    }

    /// Takes back the deltas told since the last reply, where there are any.
    fn discard(&mut self) {
        if std::mem::take(&mut self.partial) {
            self.events.push(Told::Discarded);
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

        // While pages are gathered, a record of the stream waits for them: what
        // the log holds below it is older, and is read first.
        if self.looking {
            self.gathered.push((seq, vec![Arc::new(record.clone())]));

            return Ok(Step::Wait);
        }

        self.record(seq, record, client, session)
    }

    /// What one record of the log says about this run's prompt.
    fn record(&mut self, seq: Seq, record: &Record, client: &str, session: &str) -> Result<Step> {
        // A record folded once is folded, whether the live stream carried it,
        // a catchup replayed it, or a page read back past the catchup carries
        // it again: the reply it speaks is this run's to print once.
        if seq < self.seen {
            return Ok(Step::Wait);
        }
        self.seen = seq + 1;

        let waited = !self.taken();
        let step = self.fold(seq, record, client, session)?;

        if waited && self.taken() {
            self.events.push(Told::Started);
        }

        if self.taken()
            && let Some(told) = Told::of(record)
        {
            // A reply stands for the deltas that brought it.
            self.partial &= !matches!(told, Told::Reply { .. });
            self.events.push(told);
        }

        Ok(step)
    }

    /// What it says of the prompt, and of the turn that has it.
    fn fold(&mut self, seq: Seq, record: &Record, client: &str, session: &str) -> Result<Step> {
        match record {
            // The owner has the prompt: this is the record the log names it by.
            Record::Input(input) if input.client == client && input.key == KEY => {
                self.id = Some(input.id);
                self.recorded = Some(seq);
            }

            // The turn that begins is the one a `--continue` asked to go on:
            // no prompt of its own names that turn.
            Record::Started { .. } if self.going && !self.early(seq) => {
                self.consumed = Some(seq);
            }

            // Somebody took it back before a turn had it. The record names
            // the prompts it took, and this run's own going back with them is
            // the session's word that nothing of it is left to end.
            Record::Withdrawn { inputs } if !self.taken() => {
                if self.id.is_some_and(|id| inputs.contains(&id)) {
                    self.taken_back = true;

                    return Ok(Step::Done(130));
                }
            }

            Record::Message { message, input, .. } => {
                // The record that enters a queued prompt into the context names
                // it: no other record says a turn took it.
                if input.is_some() && input == &self.id {
                    self.consumed = Some(seq);
                }

                if !self.taken() {
                    return Ok(Step::Wait);
                }

                if message.role() == Role::Assistant && message.tool_calls().is_empty() {
                    self.answer.push_str(message.content().unwrap_or_default());
                } else {
                    self.answer.clear();
                }
            }

            // The first end of a turn after the record that took the prompt is
            // this run's: the records are read in the log's own order, so no
            // earlier end can come after this one.
            Record::Done(done) if self.ours(seq) => {
                self.problem = done.failure.as_ref().map(|failure| {
                    let name = failure.error.as_deref().unwrap_or("Failed");

                    Problem::new(name, failure.detail.as_deref())
                });

                return finish(done, session).map(Step::Done);
            }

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
        catchup: &[Arc<Record>],
        session: &str,
        client: &str,
    ) -> Result<Step> {
        // A read-back whose connection went before its pages were read keeps
        // them: they are the log's own records, and are folded here in its
        // order before the new head is weighed.
        if self.looking
            && let Some(step) = self.flush(session, client)?
        {
            return Ok(step);
        }

        // Where the subscription that brought this head began, and where what
        // it carried ends: a catchup too long to carry anything leaves a hole
        // this run knows it has, between the head and the last record it saw.
        let asked = self.asked;
        self.head = Some(next);
        // The new connection brings the reply that was arriving from its start.
        self.discard();
        if let Some(from) = asked {
            let carried = from + catchup.len() as Seq;
            // What this run holds whole begins where it already did, or where
            // this subscription began, whichever is lower. A catchup that
            // carried nothing leaves the head as the first record it knows,
            // even where it saw none before.
            self.low = Some(match carried == next {
                true => self.low.map_or(from, |low| low.min(from)),
                false => next,
            });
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

        // The first head of a run that was never away: nothing was missed, and
        // the request went in after the log it shows.
        if asked.is_none() {
            self.sent_at = Some(next);
            self.low = Some(next);
            self.seen = self.seen.max(next);

            return Ok(Step::Wait);
        }

        // A queue entry is the owner holding the prompt: a turn will take it,
        // and this run waits for that turn.
        if queued {
            return Ok(Step::Wait);
        }

        // Nothing is read back, and nothing is sent, for a run that has been
        // asked to stop: the turn it stopped is the session's to end.
        if self.stopping {
            return Ok(Step::Wait);
        }

        // A turn took the prompt. The session's last end says a turn ended
        // after that record, and the pages then say which end is this run's;
        // with no such end, the turn that took the prompt is still running.
        if let Some(at) = self.consumed {
            return match runtime.ended.is_some_and(|ended| ended.seq > at) {
                true => self.walk(session),
                false => Ok(Step::Wait),
            };
        }

        // No record took the prompt, and the pages say whether the log ever
        // held it: another client's turn ending says nothing either way.
        self.walk(session)
    }

    /// Reads the log back for what became of this run's prompt: the hole
    /// between the records this run folded and the span it holds whole is
    /// gathered page by page, and only then read, in the log's own order.
    fn walk(&mut self, session: &str) -> Result<Step> {
        self.looking = true;
        self.gathered.clear();
        self.pages = 0;

        self.decide(session)
    }

    /// Says whether a hole is left to gather, and what the records folded so
    /// far settle once there is none: another page while the hole is, and
    /// otherwise [`Mine::settled`].
    fn decide(&mut self, session: &str) -> Result<Step> {
        if self.low.is_some_and(|low| low > self.seen) {
            return self.gather(session);
        }

        self.looking = false;

        self.settled(session)
    }

    /// Says what the records this run has folded settle about its prompt: a
    /// turn that took it, with no end of its turn among them, is the session's
    /// running one; the owner holding it is the stream's to say more of; and a
    /// prompt no record of the log holds goes again — once for the connection
    /// it came back on, and never while stopping.
    fn settled(&mut self, session: &str) -> Result<Step> {
        if self.low.is_none() {
            return Err(uncertain(session));
        }
        if self.consumed.is_some() || self.recorded.is_some() {
            return Ok(Step::Wait);
        }

        Ok(match self.sent_in < self.generation && !self.stopping {
            true => self.submit(session),
            false => Step::Wait,
        })
    }

    /// Asks for the page below the records gathered so far, or below the span
    /// this run holds whole when none are: `TAIL_PAGES` of them is the bound on
    /// a read-back that does not reach the hole's other side.
    fn gather(&mut self, session: &str) -> Result<Step> {
        let before = match self.gathered.last() {
            Some((from, _)) => *from,
            None => self.low.ok_or_else(|| uncertain(session))?,
        };
        if self.pages >= TAIL_PAGES {
            return Err(uncertain(session));
        }
        self.pages += 1;
        let tag = self.ask();
        self.reading = Some(tag);

        Ok(Step::Send(Up::Read {
            tag,
            session: session.to_owned(),
            before,
            limit: PAGE_RECORDS,
        }))
    }

    /// A page of the log, kept until the gathered records reach the span this
    /// run folded or the log's beginning: only then is any of them read.
    fn page(
        &mut self,
        from: Seq,
        records: &[Arc<Record>],
        session: &str,
        client: &str,
    ) -> Result<Step> {
        self.reading = None;
        self.gathered.push((from, records.to_vec()));
        if records.is_empty() {
            // Nothing below the page: the log begins where it does, and no
            // page further back holds anything.
            self.seen = self.seen.max(from);
        }
        if records.is_empty() || from == 0 || from <= self.seen {
            return self.complete(session, client);
        }

        self.gather(session)
    }

    /// Reads what the pages gathered so far hold, and says what it settles.
    fn complete(&mut self, session: &str, client: &str) -> Result<Step> {
        if let Some(step) = self.flush(session, client)? {
            return Ok(step);
        }

        self.decide(session)
    }

    /// Folds the gathered records, whichever page or event carried them and
    /// however they came in, in the log's own order and once each.
    fn flush(&mut self, session: &str, client: &str) -> Result<Option<Step>> {
        self.looking = false;
        let mut gathered = std::mem::take(&mut self.gathered);
        if let Some((from, _)) = gathered.last() {
            self.low = Some(*from);
        }
        gathered.sort_by_key(|(from, _)| *from);

        for (from, records) in &gathered {
            for (index, record) in records.iter().enumerate() {
                match self.record(from + index as Seq, record, client, session)? {
                    Step::Wait => {}
                    step => return Ok(Some(step)),
                }
            }
        }

        Ok(None)
    }

    /// Follows records the log holds as if each had just come over the stream,
    /// from the record at `from`: the one that ends this run says so.
    fn replay(
        &mut self,
        from: Seq,
        records: &[Arc<Record>],
        session: &str,
        client: &str,
    ) -> Result<Option<Step>> {
        for (index, record) in records.iter().enumerate() {
            match self.record(from + index as Seq, record, client, session)? {
                Step::Wait => {}
                step => return Ok(Some(step)),
            }
        }

        Ok(None)
    }

    /// Whether a record at `seq` was written before the request that begins
    /// this run went in, where this run knows where that was.
    fn early(&self, seq: Seq) -> bool {
        self.sent_at.is_some_and(|at| seq < at)
    }

    /// Whether the end at `seq` can be this run's at all: it has to come after
    /// the record that took this run's prompt. Which end that is, where more
    /// than one comes after it, is `ended`'s to say.
    fn ours(&self, seq: Seq) -> bool {
        self.consumed.is_some_and(|at| seq > at)
    }

    /// The end of a run whose turn has ended: the reply, and the code.
    pub(super) fn settle(&mut self, code: u8, out: &mut dyn Write, json: bool) -> Result<u8> {
        if !json && !self.stopping && !self.answer.is_empty() {
            printed(writeln!(out, "{}", self.answer))?;
        }
        if !self.stopping {
            printed(out.flush())?;
        }
        Ok(code)
    }

    /// Ends the run when its time is up: the session is told to stop, as a
    /// signal tells it, and this run says which of the two clocks it was.
    ///
    /// `None`: the session has not said which prompt is this run's yet, and
    /// this run waits for it, within the bound a stop no turn answers has,
    /// rather than leave a turn it began running with no one left to end it.
    pub(super) fn over(
        &mut self,
        invocation: &Invocation<'_>,
        link: &mut Link,
        session: &str,
    ) -> Result<Option<u8>> {
        let seconds = self.seconds.unwrap_or_default();
        let timed_out = self.timed_out(&link.clock);
        self.stop_requested(&link.clock);
        // The request goes where there is still a way to send it: a
        // connection that went is no reason to say a stop went in, and what
        // is said below says what did.
        let _ = link.halt(invocation, self, session);

        if !self.released(&link.clock) {
            return Ok(None);
        }

        let said = over_said(session, seconds, timed_out, self.stopped());
        writeln!(std::io::stderr(), "lh: {said}")?;

        // A run the person's own signal ended, with the stop in the session's
        // hands, leaves as any other cancellation does: the turn is not this
        // run's to wait for any more, and its own time is not what ran out.
        let cancelled = !timed_out && cancel::requested() && self.stopped();

        if cancelled {
            return Ok(Some(exit_code(Error::CANCELLED)));
        }

        self.problem = Some(Problem::new(TIMEOUT, Some(&said)));

        Ok(Some(exit_code(TIMEOUT)))
    }
}
