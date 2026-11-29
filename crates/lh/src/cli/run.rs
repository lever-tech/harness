//! One prompt to a session the daemon holds, and its reply printed.
//!
//! A client like the terminal, with nobody at it. It follows its own prompt:
//! the turn that takes it, and that turn's end. A question in a tree a
//! person attends is left for them, and this leaves saying so.
//!
//! A connection may be lost and made again. This run keeps its client name,
//! so the owner still knows the prompt it took; the log then says what was
//! missed, and the turn is followed to its end from there. A turn that ended
//! while no connection carried this run is read back page by page. Every
//! retry and every wait is bounded below.
use super::{
    Invocation, exit_code, invalid, prompt,
    resolve::{self, Wanted},
};
use lh_core::{
    conversation::Role,
    error::{Error, Fact, Result},
};
use lh_daemon::client::{self, Connection};
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    output,
};
use lh_session::{
    machine::Live,
    protocol::{Down, Event, Glance, Loadable, PAGE_RECORDS, Runtime, Up},
    record::{Done, Outcome, Record, Seq},
};
use std::{
    io::Write,
    sync::{atomic::Ordering, mpsc::RecvTimeoutError},
    time::{Duration, Instant},
};

/// The tag of the request for the profile's loadable mount files.
const LOADABLE: u64 = 1;

/// The tag of the request to put a finished session away.
const ARCHIVE: u64 = 2;

/// The tag of the first prompt or continue submitted by this run. Every
/// request it sends after that takes `SUBMIT` and above, by `Mine::ask`.
const SUBMIT: u64 = 3;

/// This client's number for its one prompt.
const KEY: u64 = 1;

/// How often a signal is looked for while nothing comes.
const LOOK: Duration = Duration::from_millis(100);

/// How many times one run makes its connection again.
const RESUME_ATTEMPTS: usize = 8;

/// How long the waits between those attempts may take all together.
const RESUME_BUDGET: Duration = Duration::from_secs(10);

/// The wait before each attempt, the last repeated: a moment's loss is not a
/// lost turn, and about six seconds of it is not a lost day.
const RESUME_STEPS: [Duration; RESUME_ATTEMPTS] = [
    Duration::ZERO,
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1_000),
    Duration::from_millis(2_000),
    Duration::from_millis(2_000),
];

/// The most pages of the log read back to find a turn's end.
const TAIL_PAGES: usize = 8;

/// The most seconds `--timeout` may name: a day.
const TIMEOUT_LIMIT: u64 = 86_400;

/// How a turn the owner cut short says so, in the log's `done`.
const CUT: &str = "Interrupted";

/// The class `--timeout` ends a run with.
const TIMEOUT: &str = "Timeout";

/// What became of this client's prompt so far, and where in the log it is.
#[derive(Default)]
struct Mine {
    /// The session's number for it, once the session has it.
    id: Option<u64>,
    /// A turn took it: that turn's end is this run's.
    taken: bool,
    /// No prompt was sent: the turn that begins is the one asked to go on.
    going: bool,
    /// The reply so far: what the model said since it last called a tool.
    answer: String,
    /// The person at the keyboard asked to end it, and the session was told.
    stopping: bool,
    /// The prompt's text and the files it sends along: what a resend sends.
    text: Option<String>,
    load: Vec<String>,
    /// The tag of this run's next request, and of the prompt it resends.
    asks: u64,
    submit_tag: u64,
    /// The connections that have carried this run, and the one its prompt
    /// was last sent on: a resend belongs to a connection of its own.
    generation: u64,
    sent_in: u64,
    /// The first record of the log this run has not seen, and the first one
    /// a catchup too long to send left unknown before it.
    head: Option<Seq>,
    missing: Option<Seq>,
    /// What the last subscription asked for: nothing, on the connection this
    /// run began with.
    asked: Option<Seq>,
    /// Where the log ended when the prompt that begins this run went in.
    sent_at: Option<Seq>,
    /// The `done` record of the turn this run follows, once it is known.
    tail: Option<Seq>,
    /// How many pages were read back for it, and the tag of the one in flight.
    tail_pages: usize,
    reading: Option<u64>,
    /// How many attempts the way back has made, and how long it has waited.
    tries: usize,
    waited: Duration,
    /// When `--timeout` runs out, and the seconds it named.
    seconds: Option<u64>,
    deadline: Option<Instant>,
}

/// What a message from the owner calls for next.
#[derive(Debug)]
enum Step {
    /// Nothing: the next message is the one to wait for.
    Wait,
    /// Send this request, then wait for what it brings.
    Send(Up),
    /// This run is over, with this exit code.
    Done(u8),
}

/// This run's connection to the owner, and the way back to it: the same
/// client name, a new subscription from where the log left off.
struct Link {
    /// The name this run sends as. The owner drops a key it already took,
    /// which is what makes a prompt sent twice safe.
    client: String,
    clock: Clock,
    connection: Connection,
}

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    // Read before anything is asked of anyone: a prompt that cannot be read
    // changes nothing.
    let text = prompt(invocation)?;
    let named = invocation.get("session").expect("required by grammar");
    let json = invocation.has("json");
    let seconds = timeout(invocation)?;

    if named == "new" && text.is_none() {
        return Err(invalid("--continue needs a session to go on with", None));
    }

    if named != "new" && invocation.has("auto") {
        // It is what a session is made with, and this one is made.
        return Err(invalid("--auto needs --session new", None));
    }
    if named != "new" && invocation.all("shell").len() > 1 {
        return Err(invalid(
            "at most one --shell may be given for an existing session",
            None,
        ));
    }
    if invocation.has("archive") && named.contains('/') {
        return Err(invalid("--archive needs a root session", None));
    }
    let wanted = Wanted::read(invocation)?;

    let _signals = Signals::install()?;
    let clock = Clock::from_env();
    let mut connection = super::connect(invocation, false, None)?;
    // One name for this run's whole life: a prompt the owner already took is
    // this run's own to follow, over whatever connection.
    let client = connection.identity().to_owned();

    let mut seen = |down: &Down| match json {
        true => line(&mut *out, down),
        false => Ok(()),
    };

    let (session, made, profile) = match named {
        "new" => {
            let session = resolve::create(&mut connection, invocation, &mut seen)?;
            let profile = invocation.get("profile").unwrap_or_default().to_owned();
            (session, true, profile)
        }
        id => {
            let brief = resolve::brief(&mut connection, id)?;
            let profile = invocation
                .get("profile")
                .map_or(brief.profile, str::to_owned);
            (brief.id, false, profile)
        }
    };

    // The prompt goes to the session that was asked for, or not at all.
    if let Err(error) = wanted.settle(&mut connection, &session, made, &mut seen) {
        if made {
            let _ = resolve::delete(&mut connection, &session);
        }
        return Err(error);
    }

    if made && !json {
        writeln!(std::io::stderr(), "session {session}")?;
    }

    let load = match text.as_deref() {
        Some(text) if text.contains(Loadable::SIGIL) => {
            let files = loadable(&mut connection, &profile)?;
            Loadable::mentioned(text, &files)
        }
        _ => Vec::new(),
    };

    let mut mine = Mine {
        going: text.is_none(),
        text,
        load,
        generation: 1,
        seconds,
        deadline: seconds.map(|seconds| clock.now() + Duration::from_secs(seconds)),
        ..Mine::default()
    };

    // Nothing is caught up on this first subscription: this run was not here
    // before it. The head that answers it says where its prompt goes in.
    connection.send(&Up::Subscribe {
        session: session.clone(),
        after: None,
    })?;
    if let Step::Send(up) = mine.submit(&session) {
        connection.send(&up)?;
    }

    let mut link = Link {
        client,
        clock,
        connection,
    };
    let mut printing = true;

    loop {
        let down = match link.connection.events.recv_timeout(mine.wait(&link.clock)) {
            Ok(down) => down,

            Err(RecvTimeoutError::Timeout) => {
                if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
                    return Ok(130);
                }
                if !mine.stopping && cancel::requested() {
                    mine.stopping = true;
                    if !link.halt(invocation, &mut mine, &session)? {
                        return Ok(130);
                    }
                }
                // A turn with `--timeout` on it is over when its time is.
                if mine.overdue(&link.clock) {
                    return mine.over(invocation, &mut link, &session);
                }
                continue;
            }

            // The owner, or the way to it, went: the same client comes back,
            // and the log says what this run missed in the meantime.
            Err(RecvTimeoutError::Disconnected) => {
                if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
                    return Ok(130);
                }
                match link.renew(invocation, &mut mine, &session) {
                    Ok(()) => {}
                    // A signal ends the run as it ends any other wait.
                    Err(error) if error.name() == Error::CANCELLED => return Ok(130),
                    Err(error) => return Err(error),
                }
                // A stop asked for before the loss goes again: the turn that
                // took the prompt is still the session's.
                if mine.stopping && !link.halt(invocation, &mut mine, &session)? {
                    return Ok(130);
                }
                continue;
            }
        };

        // A busy stream must not starve signals. Hangup only detaches; an
        // explicit cancellation must still withdraw/stop our work.
        if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
            return Ok(130);
        }
        if !mine.stopping && cancel::requested() {
            printing = false;
            mine.stopping = true;
            if !link.halt(invocation, &mut mine, &session)? {
                return Ok(130);
            }
        }

        if json
            && printing
            && let Err(error) = line(out, &down)
        {
            if !cancel::CANCELLED.load(Ordering::Acquire) {
                return Err(error);
            }
            if !cancel::requested() {
                return Ok(130);
            }
            printing = false;
            mine.stopping = true;
            if !link.halt(invocation, &mut mine, &session)? {
                return Ok(130);
            }
        }

        match mine.take(down, &session, &link.client)? {
            Step::Wait => {}

            Step::Send(up) => match link.send(invocation, &mut mine, &session, &up) {
                Ok(()) => {}
                Err(error) if error.name() == Error::CANCELLED => return Ok(130),
                Err(error) => return Err(error),
            },

            Step::Done(code) => {
                return mine.settle(code, out, json, invocation, &mut link, &session);
            }
        }

        // A turn whose time is up ends here, with what came in before this
        // message printed as any other turn's reply is.
        if mine.overdue(&link.clock) {
            return mine.over(invocation, &mut link, &session);
        }
    }
}

impl Mine {
    /// What a subscription asks the log for: nothing on the connection this
    /// run began with, else every record from the first one it has not seen.
    fn wanted(&self) -> Option<Seq> {
        (self.generation > 1).then(|| self.missing.or(self.head).unwrap_or(0))
    }

    /// How long to wait for the next message: a look, or less when
    /// `--timeout` runs out first.
    fn wait(&self, clock: &Clock) -> Duration {
        match self.deadline {
            Some(deadline) => deadline.saturating_duration_since(clock.now()).min(LOOK),
            None => LOOK,
        }
    }

    /// Whether `--timeout` ran out while the turn goes on.
    fn overdue(&self, clock: &Clock) -> bool {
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
    fn submit(&mut self, session: &str) -> Step {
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
    fn take(&mut self, down: Down, session: &str, client: &str) -> Result<Step> {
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
    fn settle(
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
    fn over(&mut self, invocation: &Invocation<'_>, link: &mut Link, session: &str) -> Result<u8> {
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

impl Link {
    /// Sends one request, making the connection again first if it was lost:
    /// a resend, a page and a stop are each safe to send twice.
    fn send(
        &mut self,
        invocation: &Invocation<'_>,
        mine: &mut Mine,
        session: &str,
        up: &Up,
    ) -> Result<()> {
        if let Err(error) = self.connection.send(up) {
            if !client::lost(&error) {
                return Err(error);
            }
            self.renew(invocation, mine, session)?;
            self.connection.send(up)?;
        }

        Ok(())
    }

    /// Stops what this run started, on the connection as it is or the one
    /// made again after a loss. Whether anything of this run's is left to
    /// wait for.
    fn halt(
        &mut self,
        invocation: &Invocation<'_>,
        mine: &mut Mine,
        session: &str,
    ) -> Result<bool> {
        match stop(&mut self.connection, session, mine) {
            Err(error) if client::lost(&error) => {
                self.renew(invocation, mine, session)?;

                stop(&mut self.connection, session, mine)
            }
            other => other,
        }
    }

    /// Asks for the session from where this run last saw it: the log sends
    /// what was missed, and the live stream carries on from there.
    fn subscribe(&mut self, mine: &mut Mine, session: &str) -> Result<()> {
        mine.asked = mine.wanted();

        self.connection.send(&Up::Subscribe {
            session: session.to_owned(),
            after: mine.asked,
        })
    }

    /// Makes the connection again: `RESUME_ATTEMPTS` tries, the waits between
    /// them taken from the clock and bounded by `RESUME_BUDGET`.
    fn renew(&mut self, invocation: &Invocation<'_>, mine: &mut Mine, session: &str) -> Result<()> {
        let mut last = Error::new("DaemonClosed");

        while mine.tries < RESUME_ATTEMPTS {
            let step = RESUME_STEPS[mine.tries];
            mine.tries += 1;
            self.wait(mine, step)?;

            let how = super::setup::Target::read(invocation)?;
            match how.connect(false, Some(self.client.clone())) {
                Ok(connection) => {
                    self.connection = connection;
                    mine.generation += 1;

                    return self.subscribe(mine, session);
                }
                // The owner, or the way to it, is still away: try again.
                Err(error) if client::lost(&error) => last = error,
                // Anything else is not a loss, and waiting will not mend it.
                Err(error) => return Err(error),
            }
        }

        Err(Error::new("DaemonClosed")
            .with(Fact::Detail("attempts", RESUME_ATTEMPTS.to_string()))
            .with(Fact::Detail("session", session.to_owned()))
            .with(Fact::Told(last.report(false))))
    }

    /// Waits before an attempt, as much as the budget has left: a signal
    /// ends the wait, and the run with it.
    fn wait(&self, mine: &mut Mine, step: Duration) -> Result<()> {
        let left = RESUME_BUDGET.saturating_sub(mine.waited);
        let step = step.min(left);
        mine.waited += step;

        self.clock.sleep(&cancel::CANCELLED, step)
    }
}

/// Ends this run's own work, never another's: a prompt no turn has taken is
/// taken back, and only the turn that took it is stopped. Whether anything
/// is left to wait for.
fn stop(connection: &mut Connection, session: &str, mine: &Mine) -> Result<bool> {
    let session = session.to_owned();

    match (mine.taken, mine.id) {
        (true, _) => connection.send(&Up::Stop {
            session,
            children: true,
        })?,

        (false, Some(id)) => connection.send(&Up::Withdraw {
            session,
            inputs: vec![id],
        })?,

        // The session has not said it has the prompt, so there is nothing
        // of this run's to name.
        (false, None) => return Ok(false),
    }

    Ok(true)
}

/// The files a prompt may send along for `profile`, filtered to names that
/// can be spelled as `@MOUNT/PATH`.
fn loadable(connection: &mut Connection, profile: &str) -> Result<Vec<Loadable>> {
    let up = Up::Loadable {
        tag: LOADABLE,
        profile: profile.to_owned(),
    };

    resolve::ask(
        connection,
        &up,
        Some(client::WAIT),
        |_| Ok(()),
        |down| match down {
            Down::Loadable {
                tag: LOADABLE,
                files,
            } => Some(Ok(files.into_iter().filter(Loadable::spelled).collect())),

            Down::Failed {
                tag: LOADABLE,
                error,
            } => {
                Some(Err(Error::new("FilesNotListed")
                    .with(Fact::Told(error.display_detail().to_owned()))))
            }

            _ => None,
        },
    )
}

/// Puts `session` away once its turn has completed cleanly.
fn archive(connection: &mut Connection, session: &str) -> Result<()> {
    let up = Up::Archive {
        tag: ARCHIVE,
        session: session.to_owned(),
    };

    resolve::ask(
        connection,
        &up,
        Some(client::WAIT),
        |_| Ok(()),
        |down| match down {
            Down::Done { tag: ARCHIVE } => Some(Ok(())),

            Down::Failed {
                tag: ARCHIVE,
                error,
            } => Some(Err(Error::new("SessionNotArchived")
                .with(Fact::Told(error.display_detail().to_owned())))),

            _ => None,
        },
    )
}

/// Puts the session away once its turn completed, and says when the owner
/// would not: the turn is what this run came for, and what became of the
/// archive is the code.
fn archived(connection: &mut Connection, session: &str) -> Result<u8> {
    let Err(error) = archive(connection, session) else {
        return Ok(0);
    };
    let (saying, code) = refused(session, &error);
    writeln!(std::io::stderr(), "{saying}")?;

    Ok(code)
}

/// What a run says when the owner would not put a completed session away,
/// and the code it ends with: the reply was this run's, and the archive is
/// a separate answer.
fn refused(session: &str, error: &Error) -> (String, u8) {
    (
        format!(
            "lh: {session} completed; not archived: {}",
            error.report(false)
        ),
        exit_code(error.name()),
    )
}

/// With `--json`, every message as it came, one a line: the protocol is the schema.
fn line(out: &mut dyn Write, down: &Down) -> Result<()> {
    serde_json::to_writer(&mut *out, down)?;
    writeln!(out)?;

    Ok(())
}

/// The turn's end as an exit code: 0 done, 4 a call needs approval, 130 stopped.
fn finish(done: &Done, session: &str) -> Result<u8> {
    if let Some(failure) = &done.failure {
        // A turn the owner cut short is not this client's to take up again:
        // whether to go on is the decision of whoever asked for it.
        if failure.error.as_deref() == Some(CUT) {
            writeln!(
                std::io::stderr(),
                "lh: interrupted: {session} was cut off; \
                 `lh run --session {session} --continue` goes on with it"
            )?;

            return Ok(exit_code(CUT));
        }

        let cause = failure
            .detail
            .as_deref()
            .or(failure.error.as_deref())
            .unwrap_or("Failed");
        writeln!(std::io::stderr(), "lh: {cause}")?;

        return Ok(exit_code(failure.error.as_deref().unwrap_or("Failed")));
    }

    Ok(match done.outcome {
        Outcome::Completed => 0,
        Outcome::ApprovalRequired => 4,
        Outcome::Cancelled => 130,
        Outcome::Failed => 1,
    })
}

/// What this run says when it cannot tell how its turn ended: the log has it
/// further back than the pages this client reads, and a reply guessed at
/// would be worse than none.
fn uncertain(session: &str) -> Error {
    Error::new("RuntimeDisconnected")
        .with(Fact::Detail("session", session.to_owned()))
        .with(Fact::Reason(format!(
            "this run lost the turn before its end; `lh --session {session}` shows what the log has"
        )))
}

/// Writes, and takes a reader that left as nothing to write to: a turn that
/// ended is not a failure because nobody waits for its reply.
fn printed(written: std::io::Result<()>) -> Result<()> {
    match written {
        Err(error)
            if error.kind() == std::io::ErrorKind::BrokenPipe && output::Stdout::closed() =>
        {
            Ok(())
        }
        written => written.map_err(Error::from),
    }
}

/// The seconds `--timeout` names, where it names any: a whole number of
/// them, and no more than a day.
fn timeout(invocation: &Invocation<'_>) -> Result<Option<u64>> {
    let Some(text) = invocation.get("timeout") else {
        return Ok(None);
    };
    match text.parse::<u64>() {
        Ok(seconds) if (1..=TIMEOUT_LIMIT).contains(&seconds) => Ok(Some(seconds)),
        _ => Err(
            invalid("--timeout", Some(invocation.spec)).with(Fact::Reason(format!(
                "--timeout is a number of seconds from 1 to {TIMEOUT_LIMIT}"
            ))),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::{
        conversation::Message,
        record::{Failure, InputOrigin},
        status::Timing,
    };
    use lh_session::{record::Accepted, roster::Ended};
    use std::sync::Arc;

    const CLIENT: &str = "c1";
    const SESSION: &str = "s1";

    fn accepted(id: u64) -> Accepted {
        Accepted {
            id,
            client: CLIENT.into(),
            key: KEY,
            text: "go".into(),
            own: None,
            files: Vec::new(),
            at_ms: 0,
            origin: InputOrigin::View,
        }
    }

    fn ended(seq: Seq) -> Ended {
        Ended {
            seq,
            outcome: Outcome::Completed,
            error: None,
            said: Some("finished".into()),
        }
    }

    fn done(turn: u64, outcome: Outcome) -> Record {
        Record::Done(Done {
            turn,
            outcome,
            failure: None,
            timing: Timing::default(),
        })
    }

    fn message(role: Role, text: &str, input: Option<u64>) -> Record {
        Record::Message {
            message: Box::new(Message::text(role, text.into())),
            input,
        }
    }

    /// A look at the session, as the owner answers a subscription with it.
    fn look(next: Seq, catchup: Vec<Record>, held: Vec<Accepted>, ended: Option<Ended>) -> Down {
        Down::Event {
            session: SESSION.into(),
            event: Event::Head {
                next,
                glance: Box::new(Glance {
                    queue: held,
                    turns: 1,
                    ..Glance::default()
                }),
                status: None,
                runtime: Runtime {
                    ended,
                    ..Runtime::default()
                },
                catchup: catchup.into_iter().map(Arc::new).collect(),
            },
        }
    }

    /// One record of the live stream.
    fn at(seq: Seq, record: Record) -> Down {
        Down::Event {
            session: SESSION.into(),
            event: Event::Record {
                seq,
                record: Arc::new(record),
            },
        }
    }

    /// This run after the first head and the prompt it sent: the log ended at
    /// 4 then, so the prompt's own records begin there.
    fn begun(text: Option<&str>) -> Mine {
        let mut mine = Mine {
            going: text.is_none(),
            text: text.map(str::to_owned),
            generation: 1,
            ..Mine::default()
        };
        assert!(matches!(mine.submit(SESSION), Step::Send(_)));
        assert!(matches!(
            mine.take(look(4, Vec::new(), Vec::new(), None), SESSION, CLIENT),
            Ok(Step::Wait)
        ));
        assert_eq!(mine.sent_at, Some(4));

        mine
    }

    /// The run as a lost connection and its way back leave it: one connection
    /// more, asking for the log from the record it last saw.
    fn lost(mine: &mut Mine) {
        mine.generation += 1;
        mine.asked = mine.wanted();
    }

    #[test]
    fn the_catchup_that_holds_the_end_ends_the_run_with_its_code() {
        let mut mine = begun(Some("go"));
        for down in [
            at(4, Record::Input(accepted(1))),
            at(5, Record::Started { turn: 1, at_ms: 0 }),
            at(6, message(Role::Assistant, "finished", Some(1))),
        ] {
            assert!(matches!(mine.take(down, SESSION, CLIENT), Ok(Step::Wait)));
        }
        assert_eq!(mine.answer, "finished");

        // Away while the turn ended: the way back asks from record 7, and
        // what the log sends carries the end.
        lost(&mut mine);
        assert_eq!(mine.asked, Some(7));
        let step = mine.take(
            look(8, vec![done(1, Outcome::Completed)], Vec::new(), None),
            SESSION,
            CLIENT,
        );

        assert!(
            matches!(step, Ok(Step::Done(0))),
            "the catchup ends the turn"
        );
        assert_eq!(mine.answer, "finished", "the reply is the one it was");
    }

    #[test]
    fn a_head_too_long_to_catch_up_asks_for_the_page_that_ends_the_turn() {
        let mut mine = begun(Some("go"));
        assert!(matches!(
            mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
            Ok(Step::Wait)
        ));
        lost(&mut mine);

        // The log is longer than a catchup carries: the head says where the
        // turn ended, and a page brings back the end and the answer before it.
        let step = mine.take(
            look(40, Vec::new(), Vec::new(), Some(ended(40))),
            SESSION,
            CLIENT,
        );

        match step {
            Ok(Step::Send(Up::Read {
                tag,
                session,
                before,
                limit,
            })) => assert_eq!(
                (tag, session.as_str(), before, limit),
                (SUBMIT + 2, SESSION, 41, PAGE_RECORDS)
            ),
            _ => panic!("the page that ends the turn is asked for"),
        }
    }

    #[test]
    fn a_prompt_the_catchup_carries_is_not_sent_again() {
        let mut mine = begun(Some("go"));
        lost(&mut mine);

        let step = mine.take(
            look(5, vec![Record::Input(accepted(1))], Vec::new(), None),
            SESSION,
            CLIENT,
        );

        assert!(matches!(step, Ok(Step::Wait)), "the log holds the prompt");
        assert_eq!(mine.id, Some(1));
        assert_eq!(mine.sent_in, 1, "nothing was sent a second time");
    }

    #[test]
    fn a_prompt_nobody_has_is_sent_again_once_a_connection() {
        let mut mine = begun(Some("go"));
        lost(&mut mine);

        // Nothing in the log and nothing in the queue: it never arrived.
        match mine.take(look(4, Vec::new(), Vec::new(), None), SESSION, CLIENT) {
            Ok(Step::Send(Up::Prompt { tag, key, text, .. })) => {
                assert_eq!((tag, key, text.as_str()), (SUBMIT + 2, KEY, "go"));
            }
            _ => panic!("the prompt goes again"),
        }
        assert_eq!(mine.sent_in, 2);

        // Once for a connection: another head on this one sends nothing.
        let step = mine.take(look(4, Vec::new(), Vec::new(), None), SESSION, CLIENT);

        assert!(matches!(step, Ok(Step::Wait)), "a resend belongs to a loss");
    }

    #[test]
    fn a_done_from_before_the_prompt_is_not_this_runs() {
        let mut mine = begun(Some("go"));
        assert!(matches!(
            mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
            Ok(Step::Wait)
        ));
        mine.taken = true;
        mine.tail = Some(9);

        // A page that holds another turn's end, and none of this one's.
        mine.reading = Some(5);
        let page = Down::Page {
            tag: 5,
            session: SESSION.into(),
            from: 3,
            records: vec![Arc::new(done(0, Outcome::Completed))],
        };

        // That end is not this run's to take, and the run says it lost its
        // own rather than end on another's.
        let error = mine.take(page, SESSION, CLIENT).unwrap_err();
        assert_eq!(error.name(), "RuntimeDisconnected");
    }

    #[test]
    fn a_replayed_tail_prints_the_answer_once() {
        let mut mine = begun(Some("go"));
        assert!(matches!(
            mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
            Ok(Step::Wait)
        ));
        mine.taken = true;
        mine.tail = Some(8);

        // The page's records are followed as if they had just arrived: the
        // answer, then the end, in the order the log keeps them.
        mine.reading = Some(5);
        let page = Down::Page {
            tag: 5,
            session: SESSION.into(),
            from: 7,
            records: vec![
                Arc::new(message(Role::Assistant, "finished", None)),
                Arc::new(done(1, Outcome::Completed)),
            ],
        };

        assert!(matches!(
            mine.take(page, SESSION, CLIENT),
            Ok(Step::Done(0))
        ));
        assert_eq!(mine.answer, "finished");
    }

    #[test]
    fn reading_back_gives_up_after_the_pages_it_reads() {
        let mut mine = begun(Some("go"));
        mine.taken = true;
        let mut pages = 0;

        loop {
            // A page that neither ends the turn nor reaches the prompt: the
            // run asks for the one before it, while the pages last.
            mine.reading = Some(1);
            let page = Down::Page {
                tag: 1,
                session: SESSION.into(),
                from: 398,
                records: vec![Arc::new(message(Role::User, "more", None))],
            };
            match mine.take(page, SESSION, CLIENT) {
                Ok(Step::Send(Up::Read { .. })) => pages += 1,
                Ok(_) => panic!("a page asks for the one before it"),
                Err(error) => {
                    assert_eq!(pages, TAIL_PAGES, "the bound is the pages it reads");
                    assert_eq!(error.name(), "RuntimeDisconnected", "it says what it lost");

                    return;
                }
            }
        }
    }

    #[test]
    fn an_interrupted_turn_says_how_to_go_on() {
        let done = Done {
            turn: 1,
            outcome: Outcome::Failed,
            failure: Some(Failure::of::<()>(&Err(Error::new(CUT)))),
            timing: Timing::default(),
        };

        // Cut off is not a plain failure: the run names it, and leaves going
        // on to whoever asked.
        assert_eq!(finish(&done, SESSION).unwrap(), 1);

        let completed = Done {
            failure: None,
            outcome: Outcome::Completed,
            ..done
        };
        assert_eq!(finish(&completed, SESSION).unwrap(), 0);
    }

    #[test]
    fn a_completed_turn_the_owner_would_not_archive_says_so() {
        let error =
            Error::new("SessionRuns").with(Fact::Reason("ab is running; stop it first".into()));
        let (saying, code) = refused("ab", &error);

        assert!(
            saying.starts_with("lh: ab completed; not archived: SessionRuns: ab is running"),
            "{saying}"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn the_timeout_is_a_whole_number_of_seconds() {
        for (text, expected) in [
            ("30", Some(30)),
            ("86400", Some(86_400)),
            ("0", None),
            ("86401", None),
            ("soon", None),
        ] {
            let args = [
                "run".to_owned(),
                "--session".to_owned(),
                "s".to_owned(),
                "--prompt".to_owned(),
                "hi".to_owned(),
                "--timeout".to_owned(),
                text.to_owned(),
            ];
            let invocation = super::super::grammar::parse(&args).unwrap();

            assert_eq!(
                timeout(&invocation).unwrap_or(None),
                expected,
                "--timeout {text}"
            );
        }
    }
}
