//! One prompt to a session the daemon holds, and its reply printed.
//!
//! A client like the terminal, with nobody at it. It follows its own prompt:
//! the turn that takes it, and that turn's end. A question in a tree a
//! person attends is left for them, and this leaves saying so.
use super::{Invocation, config_path, exit_code, invalid, prompt, resolve::Wanted};
use lh_core::{
    conversation::Role,
    error::{Error, Fact, Result},
};
use lh_daemon::client::{self, Connection};
use lh_host::cancel::{self, Signals};
use lh_session::{
    machine::Live,
    protocol::{Down, Event, Loadable, Up},
    record::{Done, Outcome, Record},
};
use std::{
    io::Write,
    sync::{atomic::Ordering, mpsc::RecvTimeoutError},
    time::Duration,
};

/// The tag of the request for a new session.
const CREATE: u64 = 0;

/// The tag of the request for the profile's loadable mount files.
const LOADABLE: u64 = 1;

/// The tag of the request to put a finished session away.
const ARCHIVE: u64 = 2;

/// This client's number for its one prompt.
const KEY: u64 = 1;

/// How often a signal is looked for while nothing comes.
const LOOK: Duration = Duration::from_millis(100);

/// What became of this client's prompt so far.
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
}

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    // Read before anything is asked of anyone: a prompt that cannot be read
    // changes nothing.
    let text = prompt(invocation)?;
    let named = invocation.get("session").expect("required by grammar");
    let json = invocation.has("json");

    if named == "new" && text.is_none() {
        return Err(invalid("--continue needs a session to go on with", None));
    }

    if named != "new" && invocation.has("auto") {
        // It is what a session is made with, and this one is made.
        return Err(invalid("--auto needs --session new", None));
    }
    if named != "new" && invocation.has("shell") {
        // Where a session's shells run is fixed when it begins.
        return Err(invalid("--shell needs --session new", None));
    }
    if invocation.has("archive") && named.contains('/') {
        return Err(invalid("--archive needs a root session", None));
    }
    let wanted = Wanted::read(invocation)?;

    let _signals = Signals::install()?;
    // An owner started here for a new session needs a configuration: one
    // elsewhere has its own.
    let here = !invocation.has("host");
    let state = super::state_dir(invocation)?;

    if here && named == "new" && !state.join(lh_daemon::socket::NAME).try_exists()? {
        let path = config_path(invocation)?;
        if !path.try_exists()? {
            return super::missing(Err(Error::new(Error::FILE_NOT_FOUND)), &path, invocation);
        }
    }

    let mut connection = super::connect(invocation, false, None)?;

    let (session, profile) = match named {
        "new" => {
            let session = create(&mut connection, invocation, out, json)?;

            if !json {
                writeln!(std::io::stderr(), "session {session}")?;
            }
            let profile = invocation.get("profile").unwrap_or_default().to_owned();
            (session, profile)
        }
        id => {
            let brief = super::resolve::brief(&mut connection, id)?;
            let profile = invocation
                .get("profile")
                .map_or(brief.profile, str::to_owned);
            (brief.id, profile)
        }
    };

    // The prompt goes to the session that was asked for, or not at all.
    let mut seen = |down: &Down| match json {
        true => line(&mut *out, down),
        false => Ok(()),
    };
    wanted.settle(&mut connection, &session, named == "new", &mut seen)?;

    let load = match text.as_deref() {
        Some(text) if text.contains(Loadable::SIGIL) => {
            let files = loadable(&mut connection, &profile)?;
            Loadable::mentioned(text, &files)
        }
        _ => Vec::new(),
    };

    connection.send(&Up::Subscribe {
        session: session.clone(),
    })?;
    let mut mine = Mine {
        going: text.is_none(),
        ..Mine::default()
    };
    connection.send(&match text {
        Some(text) => Up::Prompt {
            session: session.clone(),
            key: KEY,
            text,
            load,
        },
        None => Up::Continue {
            session: session.clone(),
            key: KEY,
        },
    })?;

    let mut printing = true;

    loop {
        let down = match connection.events.recv_timeout(LOOK) {
            Ok(down) => down,

            Err(RecvTimeoutError::Timeout) => {
                if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
                    return Ok(130);
                }
                if !mine.stopping && cancel::requested() {
                    mine.stopping = true;

                    if !stop(&mut connection, &session, &mine)? {
                        return Ok(130);
                    }
                }
                continue;
            }

            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("DaemonClosed")),
        };

        // A busy stream must not starve signals. Hangup only detaches; an
        // explicit cancellation must still withdraw/stop our work.
        if cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested() {
            return Ok(130);
        }
        if !mine.stopping && cancel::requested() {
            mine.stopping = true;
            printing = false;
            if !stop(&mut connection, &session, &mine)? {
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
            if !mine.stopping {
                mine.stopping = true;
                if !stop(&mut connection, &session, &mine)? {
                    return Ok(130);
                }
            }
        }

        let Down::Event { session: of, event } = down else {
            continue;
        };
        if of != session {
            continue;
        }

        if let Some(code) = mine.follow(event, connection.identity(), &session)? {
            if !json && !mine.stopping && !mine.answer.is_empty() {
                writeln!(out, "{}", mine.answer)?;
            }
            if !mine.stopping {
                out.flush()?;
            }
            if code == 0 && !mine.stopping && invocation.has("archive") {
                archive(&mut connection, &session)?;
            }

            return Ok(code);
        }
    }
}

impl Mine {
    /// Takes what the session did, and the exit code once this run is over.
    fn follow(&mut self, event: Event, client: &str, session: &str) -> Result<Option<u8>> {
        match event {
            Event::Record { record, .. } => match record.as_ref() {
                Record::Input(input) if input.client == client && input.key == KEY => {
                    self.id = Some(input.id);
                }

                Record::Started { .. } if self.going => self.taken = true,

                // Somebody took it back before a turn had it.
                Record::Withdrawn { inputs } if !self.taken => {
                    if self.id.is_some_and(|id| inputs.contains(&id)) {
                        return Ok(Some(130));
                    }
                }

                Record::Message { message, input } => {
                    self.taken |= input.is_some() && *input == self.id;

                    if !self.taken {
                        return Ok(None);
                    }

                    if message.role == Role::Assistant && message.tool_calls.is_empty() {
                        self.answer
                            .push_str(message.content.as_deref().unwrap_or_default());
                    } else {
                        self.answer.clear();
                    }
                }

                Record::Done(done) if self.taken => return finish(done).map(Some),

                _ => {}
            },

            // A tree a person attends waits for them, and they are not here.
            Event::Live(Live::Asked { .. }) if self.taken => {
                self.answer.clear();
                writeln!(
                    std::io::stderr(),
                    "lh: a call waits for approval: answer it with `lh --session {session}`"
                )?;

                return Ok(Some(4));
            }

            Event::Refused {
                client: of,
                key,
                error,
            } if of == client && key == KEY => {
                writeln!(std::io::stderr(), "lh: {error}")?;

                return Ok(Some(exit_code(&error).max(1)));
            }

            Event::Fault(error) => {
                writeln!(std::io::stderr(), "lh: {error}")?;

                return Ok(Some(1));
            }

            _ => {}
        }

        Ok(None)
    }
}

/// Ends this run's own work, never another's: a prompt no turn has taken is
/// taken back, and only the turn that took it is stopped. Whether anything
/// is left to wait for.
fn stop(connection: &mut Connection, session: &str, mine: &Mine) -> Result<bool> {
    let session = session.to_owned();

    match (mine.taken, mine.id) {
        (true, _) => connection.send(&Up::Stop { session })?,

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

/// Makes the session, unattended: nobody is here to answer, so an ask ends the turn.
fn create(
    connection: &mut Connection,
    invocation: &Invocation<'_>,
    out: &mut dyn Write,
    json: bool,
) -> Result<String> {
    let directory = std::env::current_dir()?
        .into_os_string()
        .into_string()
        .map_err(|_| Error::new("InvalidDirectory"))?;

    connection.send(&Up::Create {
        tag: CREATE,
        profile: invocation.get("profile").unwrap_or_default().into(),
        directory,
        shells: super::shells(invocation)?,
        auto: invocation.has("auto"),
    })?;

    loop {
        let down = connection
            .events
            .recv_timeout(client::WAIT)
            .map_err(|_| Error::new("DaemonClosed"))?;

        if json {
            line(out, &down)?;
        }

        match down {
            Down::Created {
                tag: CREATE,
                session,
            } => return Ok(session),

            Down::Failed { tag: CREATE, error } => {
                return Err(Error::new("SessionNotCreated").with(Fact::Told(error)));
            }

            _ => {}
        }
    }
}

/// The files a prompt may send along for `profile`, filtered to names that
/// can be spelled as `@MOUNT/PATH`.
fn loadable(connection: &mut Connection, profile: &str) -> Result<Vec<Loadable>> {
    connection.send(&Up::Loadable {
        tag: LOADABLE,
        profile: profile.to_owned(),
    })?;

    loop {
        let down = connection
            .events
            .recv_timeout(client::WAIT)
            .map_err(|_| Error::new("DaemonClosed"))?;

        match down {
            Down::Loadable {
                tag: LOADABLE,
                files,
            } => return Ok(files.into_iter().filter(Loadable::spelled).collect()),

            Down::Failed {
                tag: LOADABLE,
                error,
            } => return Err(Error::new("FilesNotListed").with(Fact::Told(error))),

            _ => {}
        }
    }
}

/// Puts `session` away once its turn has completed cleanly.
fn archive(connection: &mut Connection, session: &str) -> Result<()> {
    connection.send(&Up::Archive {
        tag: ARCHIVE,
        session: session.to_owned(),
    })?;

    loop {
        let down = connection
            .events
            .recv_timeout(client::WAIT)
            .map_err(|_| Error::new("DaemonClosed"))?;

        match down {
            Down::Done { tag: ARCHIVE } => return Ok(()),

            Down::Failed {
                tag: ARCHIVE,
                error,
            } => return Err(Error::new("SessionNotArchived").with(Fact::Told(error))),

            _ => {}
        }
    }
}

/// With `--json`, every message as it came, one a line: the protocol is the schema.
fn line(out: &mut dyn Write, down: &Down) -> Result<()> {
    serde_json::to_writer(&mut *out, down)?;
    writeln!(out)?;

    Ok(())
}

/// The turn's end as an exit code: 0 done, 4 a call needs approval, 130 stopped.
fn finish(done: &Done) -> Result<u8> {
    if let Some(failure) = &done.failure {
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
