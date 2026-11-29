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
    protocol::{Down, Loadable, Up},
    record::{Done, Outcome},
};
use resume::{Mine, Step};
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
mod tests;
