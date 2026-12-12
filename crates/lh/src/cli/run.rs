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
mod resume;

use super::{
    Invocation, exit_code, invalid, prompt,
    resolve::{self, Wanted},
};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection};
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    output,
};
use lh_session::{
    protocol::{Down, Loadable, Up, WireError},
    record::{Done, Outcome},
};
use resume::{Halt, Mine, Step};
use std::{
    io::Write,
    sync::{atomic::Ordering, mpsc::RecvTimeoutError},
    time::Duration,
};

/// The tag of the request for the profile's loadable mount files.
const LOADABLE: u64 = 1;

/// The tag of the request to put a finished session away.
const ARCHIVE: u64 = 2;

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

/// The most seconds `--timeout` may name: a day.
const TIMEOUT_LIMIT: u64 = 86_400;

/// How a turn the owner cut short says so, in the log's `done`.
const CUT: &str = "Interrupted";

/// This run's connection to the owner, and the way back to it: the same
/// client name, a new subscription from where the log left off.
struct Link {
    /// The name this run sends as. The owner drops a key it already took,
    /// which is what makes a prompt sent twice safe.
    client: String,
    clock: Clock,
    connection: Connection,
}

/// The command line of a run, read and checked before anything is asked of
/// anyone: a run that cannot be what it says is no run at all.
struct Flags<'a> {
    /// The session to reach, or `new`.
    named: &'a str,
    /// Every message of the daemon as NDJSON, rather than the reply.
    json: bool,
    /// The whole seconds this run may take, where it may take no more.
    seconds: Option<u64>,
}

impl<'a> Flags<'a> {
    fn read(invocation: &'a Invocation<'_>, going: bool) -> Result<Self> {
        let named = invocation.get("session").expect("required by grammar");

        if named == "new" && going {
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

        Ok(Self {
            named,
            json: invocation.has("json"),
            seconds: timeout(invocation)?,
        })
    }
}

/// What a run has once it is in its session: the state it follows its prompt
/// with, the connection it follows it on, and the session's id.
struct Started {
    mine: Mine,
    link: Link,
    session: String,
}

/// What one turn of the loop calls for.
enum Keep {
    /// Go on waiting for the next message.
    On,
    /// This run is over, with this exit code.
    End(u8),
}

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    // Read before anything is asked of anyone: a prompt that cannot be read
    // changes nothing.
    let text = prompt(invocation)?;
    let flags = Flags::read(invocation, text.is_none())?;
    let wanted = Wanted::read(invocation)?;

    let _signals = Signals::install()?;
    let mut running = start(invocation, &flags, wanted, text, out)?;

    follow(invocation, &mut running, &flags, out)
}

/// Reaches the session and puts the request on the way, subscribing first so
/// that the head answering it says where the request goes in.
fn start(
    invocation: &Invocation<'_>,
    flags: &Flags<'_>,
    wanted: Wanted,
    text: Option<String>,
    out: &mut dyn Write,
) -> Result<Started> {
    let clock = Clock::from_env();
    let mut connection = super::connect(invocation, false, None)?;
    // One name for this run's whole life: a prompt the owner already took is
    // this run's own to follow, over whatever connection.
    let client = connection.identity().to_owned();

    let (session, profile) = reach(invocation, flags, wanted, &mut connection, out)?;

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
        seconds: flags.seconds,
        deadline: flags
            .seconds
            .map(|seconds| clock.now() + Duration::from_secs(seconds)),
        ..Mine::default()
    };

    // Nothing is caught up on this first subscription: this run was not here
    // before it.
    connection.send(&Up::Subscribe {
        session: session.clone(),
        after: None,
    })?;
    if let Step::Send(up) = mine.submit(&session) {
        connection.send(&up)?;
    }

    let link = Link {
        client,
        clock,
        connection,
    };

    Ok(Started {
        mine,
        link,
        session,
    })
}

/// The session this run follows, made or found, with what it was asked to be
/// settled on it before the prompt goes: nothing is sent to a session that
/// would not take it.
fn reach(
    invocation: &Invocation<'_>,
    flags: &Flags<'_>,
    wanted: Wanted,
    connection: &mut Connection,
    out: &mut dyn Write,
) -> Result<(String, String)> {
    let mut seen = |down: &Down| match flags.json {
        true => line(&mut *out, down).map_err(Error::from),
        false => Ok(()),
    };

    let (session, made, profile) = match flags.named {
        "new" => {
            let session = resolve::create(connection, invocation, &mut seen)?;
            let profile = invocation.get("profile").unwrap_or_default().to_owned();
            (session, true, profile)
        }
        id => {
            let brief = resolve::brief(connection, id)?;
            let profile = invocation
                .get("profile")
                .map_or(brief.profile, str::to_owned);
            (brief.id, false, profile)
        }
    };

    // The prompt goes to the session that was asked for, or not at all.
    if let Err(error) = wanted.settle(connection, &session, made, &mut seen) {
        if made {
            let _ = resolve::delete(connection, &session);
        }
        return Err(error);
    }

    if made && !flags.json {
        writeln!(std::io::stderr(), "session {session}")?;
    }

    Ok((session, profile))
}

/// Follows the turn this run's request began, to its end: every message from
/// the owner is weighed here, and every wait is bounded.
fn follow(
    invocation: &Invocation<'_>,
    running: &mut Started,
    flags: &Flags<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let mut printing = true;

    loop {
        let keep = match running
            .link
            .connection
            .events
            .recv_timeout(running.mine.wait(&running.link.clock))
        {
            Ok(down) => message(invocation, running, flags, out, &mut printing, down)?,
            Err(RecvTimeoutError::Timeout) => idle(invocation, running)?,
            Err(RecvTimeoutError::Disconnected) => away(invocation, running)?,
        };

        match keep {
            Keep::On => {}
            Keep::End(code) => return Ok(code),
        }

        // A turn whose time is up ends here, with what came in before this
        // check printed as any other turn's reply is.
        if running.mine.overdue(&running.link.clock) {
            let Started {
                mine,
                link,
                session,
            } = running;

            // A time that ran out with the session yet to say which prompt
            // is this run's goes on for the same bound: the turn this run
            // began is ended by the stop that name makes possible.
            if let Some(code) = mine.over(invocation, link, session)? {
                return Ok(code);
            }
        }
    }
}

/// A look that brought nothing: the signals, and the bounds this run is under.
fn idle(invocation: &Invocation<'_>, running: &mut Started) -> Result<Keep> {
    let Started {
        mine,
        link,
        session,
    } = running;

    if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
        return Ok(Keep::End(130));
    }
    // Every signal this run acts on is the one it already acted on: a second
    // INT or TERM asks for nothing the first did not, and a stop no turn
    // answers is left to the bound it has.
    if mine.untold()
        && (cancel::requested() || mine.stopping)
        && !ask_stop(invocation, mine, link, session)?
        && cancel::requested()
    {
        return Ok(Keep::End(130));
    }

    Ok(Keep::On)
}

/// The owner, or the way to it, went: the same client comes back, and the log
/// says what this run missed in the meantime.
fn away(invocation: &Invocation<'_>, running: &mut Started) -> Result<Keep> {
    let Started {
        mine,
        link,
        session,
    } = running;

    if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
        return Ok(Keep::End(130));
    }
    match link.renew(invocation, mine, session) {
        Ok(()) => {}
        // A signal ends the run as it ends any other wait.
        Err(error) if error.name() == Error::CANCELLED => return Ok(Keep::End(130)),
        Err(error) => return Err(error),
    }
    // A stop asked for goes in again on the connection that came back: what
    // the one before it was told is that connection's, not this one's.
    if mine.untold()
        && (cancel::requested() || mine.stopping)
        && !link.halt(invocation, mine, session)?
        && cancel::requested()
    {
        return Ok(Keep::End(130));
    }

    Ok(Keep::On)
}

/// One message from the owner: the signals, the stream's own output, and what
/// the message says to do next.
fn message(
    invocation: &Invocation<'_>,
    running: &mut Started,
    flags: &Flags<'_>,
    out: &mut dyn Write,
    printing: &mut bool,
    down: Down,
) -> Result<Keep> {
    let Started {
        mine,
        link,
        session,
    } = running;

    // A busy stream must not starve signals. Hangup only detaches; an
    // explicit cancellation must still withdraw/stop our work.
    if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
        return Ok(Keep::End(130));
    }
    if mine.untold() && (cancel::requested() || mine.stopping) {
        if cancel::requested() {
            *printing = false;
        }
        if !ask_stop(invocation, mine, link, session)? && cancel::requested() {
            return Ok(Keep::End(130));
        }
    }

    if flags.json && *printing {
        match line(out, &down) {
            Ok(()) => {}

            // A reader that left is no failure: nothing of this run's is
            // lost, and the turn this run began is the session's to finish.
            Err(error) => match unwritten(&error, cancel::requested()) {
                Unwritten::Left => return Ok(Keep::End(130)),

                Unwritten::Stopping => {
                    *printing = false;
                    if !ask_stop(invocation, mine, link, session)? {
                        return Ok(Keep::End(130));
                    }
                }

                Unwritten::Failed => return Err(Error::from(error)),
            },
        }
    }

    match mine.take(down, session, &link.client)? {
        Step::Wait => Ok(Keep::On),

        Step::Send(up) => match link.send(invocation, mine, session, &up) {
            Ok(()) => Ok(Keep::On),
            Err(error) if error.name() == Error::CANCELLED => Ok(Keep::End(130)),
            Err(error) => Err(error),
        },

        Step::Done(code) => mine
            .settle(code, out, flags.json, invocation, link, session)
            .map(Keep::End),
    }
}

/// Asks the session to end what this run started, and says whether anything
/// of this run's is left to wait for.
fn ask_stop(
    invocation: &Invocation<'_>,
    mine: &mut Mine,
    link: &mut Link,
    session: &str,
) -> Result<bool> {
    mine.stop_requested(&link.clock);

    link.halt(invocation, mine, session)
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
/// taken back, and only the turn that took it is stopped, with the agents it
/// began. Whether anything is left to wait for.
fn stop(connection: &mut Connection, session: &str, mine: &mut Mine) -> Result<bool> {
    let halt = mine.halt();
    let Some(class) = halt.class() else {
        // A prompt the session has not named yet is still this run's: the
        // stop goes in when the name does, and a run that sent no prompt has
        // nothing of its own to end.
        return Ok(matches!(halt, Halt::Waiting));
    };

    // What this connection was told goes in once: a withdraw waits for the
    // session's word that the prompt went back, and a stop for the turn's
    // end, and neither is asked for again while it is the same request.
    if mine.untold() {
        let session = session.to_owned();
        let up = match halt {
            Halt::Withdraw(id) => Up::Withdraw {
                session,
                inputs: vec![id],
            },
            _ => Up::Stop {
                session,
                children: true,
            },
        };
        connection.send(&up)?;
        mine.told = Some((mine.generation, class));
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

/// Puts `session` away once its turn has completed cleanly, and answers with
/// the owner's own refusal when it will not: `None` is away, `Some` is the
/// error the owner gave, whose name is what the exit code is read from.
fn archive(connection: &mut Connection, session: &str) -> Result<Option<WireError>> {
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
            Down::Done { tag: ARCHIVE } => Some(Ok(None)),

            Down::Failed {
                tag: ARCHIVE,
                error,
            } => Some(Ok(Some(error))),

            _ => None,
        },
    )
}

/// Puts the session away once its turn completed, and says when the owner
/// would not: the turn is what this run came for, and what became of the
/// archive is the code.
fn archived(connection: &mut Connection, session: &str) -> Result<u8> {
    let Some(error) = archive(connection, session)? else {
        return Ok(0);
    };
    let (saying, code) = refused(session, &error);
    writeln!(std::io::stderr(), "{saying}")?;

    Ok(code)
}

/// What a run says when the owner would not put a completed session away, and
/// the code it ends with: the reply was this run's, and the archive is a
/// separate answer, in the class of the error the owner gave. The owner's
/// error names itself at the head of its detail, so the code is not repeated.
fn refused(session: &str, error: &WireError) -> (String, u8) {
    (
        format!(
            "lh: {session} completed; not archived: {}",
            error.display_detail()
        ),
        exit_code(&error.code),
    )
}

/// With `--json`, every message as it came, one a line: the protocol is the schema.
fn line(out: &mut dyn Write, down: &Down) -> std::io::Result<()> {
    serde_json::to_writer(&mut *out, down).map_err(std::io::Error::from)?;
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
        Err(error) if reader_left(&error) => Ok(()),
        written => written.map_err(Error::from),
    }
}

/// What a failed write on the NDJSON stream leaves this run to do.
enum Unwritten {
    /// The reader left: the run goes, and the turn it began is the session's.
    Left,
    /// A signal asked for the turn to end: the stop goes in, and the turn is
    /// followed to its end as any other stop's is.
    Stopping,
    /// The failure it is: a full disk, a closed descriptor, a stream gone
    /// wrong — a reader that left is the one thing a lost write is read as.
    Failed,
}

/// Whether the write that failed was one nobody was reading, and what is left
/// to do about it: only a reader of this run's own stdout that left turns a
/// lost write into a departure.
fn unwritten(error: &std::io::Error, asked: bool) -> Unwritten {
    match (reader_left(error), asked) {
        (true, _) => Unwritten::Left,
        // The stop was asked for before the write failed: it goes in, and
        // the write's failure is not the run's to report.
        (false, true) => Unwritten::Stopping,
        (false, false) => Unwritten::Failed,
    }
}

/// Whether a write found nobody reading: the reader of a run's answer closed
/// it, and there is no one left to tell.
fn reader_left(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::BrokenPipe && output::Stdout::closed()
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
mod tests;
