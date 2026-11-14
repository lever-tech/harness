//! A person at a terminal, in one session the daemon holds.
//!
//! Nothing here decides what a key means or what a screen shows: that is
//! `lh_view::app`, the same for every surface. This carries what happened
//! to it and does what it asks, so leaving ends the client, never the
//! session.
use super::{Invocation, config_path};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection, Launch};
use lh_front::theme::Theme;
use lh_host::{
    clock::Clock,
    config::{self, Config},
};
use lh_session::protocol::{Down, Up};
use lh_terminal::{Input, Terminal};
use lh_view::{
    app::{App, Intent, Occurrence, Origin},
    page::lines::Env,
};
use std::{
    collections::VecDeque,
    io::{IsTerminal, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    sync::mpsc::TryRecvError,
    time::Duration,
};

/// The tag of the one request made before the view makes its own.
const CREATE: u64 = 0;

pub(super) fn run(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    if invocation.has("session") && (invocation.has("profile") || invocation.has("auto")) {
        // They are what a session is made with, and this one is made: its
        // profile is changed from within.
        let made = "--profile and --auto make a new session: leave --session out";

        return Err(super::invalid(made, None));
    }

    // What cannot be read is said first, wherever it was typed.
    let begin = Begin {
        name: invocation.get("name").map(str::to_owned),
        effort: super::effort(invocation)?,
        prompt: super::prompt(invocation)?,
    };

    // Refuse before starting a daemon or making a session for nobody.
    require_tty()?;
    let theme = theme(invocation)?;

    let mut connection = connect(invocation)?;
    let session = match invocation.get("session") {
        Some(id) => known(&mut connection, id)?,
        None => create(&mut connection, invocation)?,
    };

    open(invocation, connection, session, &theme, begin)
}

/// What the person asked for on the command line, for the session the
/// terminal opens in: `App::begin` does it.
#[derive(Default)]
struct Begin {
    name: Option<String>,
    effort: Option<lh_core::model::Effort>,
    prompt: Option<String>,
}

/// Opens the first session that needs the person, without creating one.
pub(super) fn next(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let theme = theme(invocation)?;
    let mut connection = connect(invocation)?;
    let briefs = super::resolve::watch(&mut connection)?;
    let chosen = lh_session::roster::list(&briefs, None)
        .into_iter()
        .find(|(_, brief)| brief.attention() < lh_session::roster::Attention::Running);

    match chosen {
        Some((_, brief)) => {
            let session = brief.id.clone();

            open(invocation, connection, session, &theme, Begin::default())
        }
        None => {
            writeln!(out, "no session needs you")?;
            out.flush()?;
            Ok(0)
        }
    }
}

/// How this client looks, read before anything is started for it: a theme
/// that cannot be read is said while the screen is still the shell's. With
/// no file there is no theme to read, and what is missing is the owner's
/// to say.
fn theme(invocation: &Invocation<'_>) -> Result<Theme> {
    match Config::theme(&config_path(invocation)?) {
        Err(error) if error.name() == Error::FILE_NOT_FOUND => Ok(Theme::default()),
        read => read,
    }
}

/// Connects each terminal entry with the same launch options.
fn connect(invocation: &Invocation<'_>) -> Result<Connection> {
    connect_as(invocation, None)
}

/// Connects under `client`, the name of a client that comes back; under a
/// new name without one. The daemon is started if there is none.
fn connect_as(invocation: &Invocation<'_>, client: Option<String>) -> Result<Connection> {
    let state = invocation
        .get("state-dir")
        .map(PathBuf::from)
        .map_or_else(config::state_root, Ok)?;
    let mut launch = Launch::current()?;
    launch.attended = true;
    launch.client = client;
    if invocation.has("config") {
        launch.config = Some(config_path(invocation)?);
    }

    client::connect_or_start_with(&state, &launch)
}

fn require_tty() -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Error::new("TerminalRequiresTty"));
    }
    Ok(())
}

/// Opens one chosen session using the shared terminal loop.
fn open(
    invocation: &Invocation<'_>,
    connection: Connection,
    session: String,
    theme: &Theme,
    begin: Begin,
) -> Result<u8> {
    require_tty()?;
    let mut terminal = Terminal::enter()?;
    terminal.dress(theme);
    let (width, height) = terminal.size();
    let env = Env {
        utc_offset_seconds: utc_offset(),
    };
    // The view's clock: only differences of it are ever shown.
    let clock = Clock::from_env();
    let started = clock.now();

    // A session the person makes from here starts as this one did.
    let origin = Origin {
        directory: here()?,
        auto: invocation.has("auto"),
        started_unix_ms: clock.wall_ms(),
    };
    let client: String = connection.identity().into();
    let mut app = App::new(session, client.clone(), origin, env, width, height)
        .map_err(|fault| Error::new("Keymap").with(Fact::Reason(format!("{fault:?}"))))?;
    let now = || u64::try_from(clock.since(started).as_millis()).unwrap_or(u64::MAX);

    let mut connection = Some(connection);
    let mut intents = VecDeque::from(app.open());
    intents.extend(app.begin(begin.name, begin.effort, begin.prompt));
    let mut happened = VecDeque::new();

    loop {
        // Everything asked for is done before the next screen is shown.
        while !intents.is_empty() || !happened.is_empty() {
            while let Some(intent) = intents.pop_front() {
                match intent {
                    Intent::Send(up) => {
                        let sent = connection
                            .as_mut()
                            .is_some_and(|connection| connection.send(&up).is_ok());

                        if !sent && connection.take().is_some() {
                            happened.push_back(Occurrence::Lost(None));
                        }
                    }

                    Intent::Connect => match connect_as(invocation, Some(client.clone())) {
                        Ok(found) => {
                            connection = Some(found);
                            happened.push_back(Occurrence::Found);
                        }

                        Err(error) => {
                            let why = error.name().to_owned();
                            happened.push_back(Occurrence::Lost(Some(why)));
                        }
                    },

                    Intent::DiscardInput => terminal.discard_input()?,

                    Intent::Notify(text) => terminal.notify(&text)?,

                    Intent::Copy(text) => terminal.copy(&text)?,

                    Intent::Edit(draft) => {
                        let edited = super::editor::edit(&mut terminal, &draft);
                        let edited = edited.map_err(|error| error.report(false));

                        happened.push_back(Occurrence::Edited(edited));
                        happened.push_back(resized(&terminal));
                    }

                    Intent::Read(text) => {
                        let read = super::editor::edit(&mut terminal, &text);

                        if let Err(error) = read {
                            happened.push_back(Occurrence::Edited(Err(error.report(false))));
                        }
                        happened.push_back(resized(&terminal));
                    }

                    Intent::Quit => return Ok(0),
                }
            }

            if let Some(occurrence) = happened.pop_front() {
                intents.extend(app.handle(occurrence, now()));
            }
        }

        let at = now();
        let screen = app.screen(at);
        terminal.title(&screen.title)?;
        terminal.paint(&screen.lines, screen.caret)?;

        // On a clock that stands, a time due never comes: waiting for it
        // would return at once, for ever.
        let deadline = app
            .due(at)
            .filter(|_| clock.runs())
            .and_then(|due| started.checked_add(Duration::from_millis(due)));
        let wake = connection.as_ref().map(Connection::wake_fd);

        let inputs = terminal.wait(wake, deadline)?;

        // Nothing came: the time the view named did.
        if inputs.is_empty() {
            happened.push_back(Occurrence::Due);
        }

        for input in inputs {
            match input {
                Input::Key(key) => happened.push_back(Occurrence::Key(key)),

                Input::Paste(text) => happened.push_back(Occurrence::Paste(text)),

                Input::Mouse(mouse) => happened.push_back(Occurrence::Mouse {
                    kind: mouse.kind,
                    column: mouse.column,
                    row: mouse.row,
                }),

                Input::Focused(focused) => happened.push_back(Occurrence::Focused(focused)),

                Input::Resize { width, height } => {
                    happened.push_back(Occurrence::Resize { width, height });
                }

                Input::Woken => {
                    if let Some(heard) = connection.as_ref()
                        && !hear(heard, &mut happened)
                    {
                        // A closed connection stays readable: stop waiting on it.
                        connection = None;
                        happened.push_back(Occurrence::Lost(None));
                    }
                }

                // The terminal paints anew after a stop; nothing was missed
                // that the connection does not still hold. Its size may be
                // another by now.
                Input::Resumed => happened.push_back(resized(&terminal)),
            }
        }
    }
}

/// The size of a terminal that was away, which may have changed unseen.
fn resized(terminal: &Terminal) -> Occurrence {
    let (width, height) = terminal.size();

    Occurrence::Resize { width, height }
}

/// Makes the session this client is for, attended: a person is here to answer.
fn create(connection: &mut Connection, invocation: &Invocation<'_>) -> Result<String> {
    connection.send(&Up::Create {
        tag: CREATE,
        profile: invocation.get("profile").unwrap_or_default().into(),
        directory: here()?,
        auto: invocation.has("auto"),
    })?;

    loop {
        match connection.events.recv_timeout(client::WAIT) {
            Ok(Down::Created {
                tag: CREATE,
                session,
            }) => return Ok(session),

            Ok(Down::Failed { tag: CREATE, error }) => {
                return Err(Error::new("SessionNotCreated").with(Fact::Told(error)));
            }

            Ok(_) => {}

            Err(_) => return Err(Error::new("DaemonClosed")),
        }
    }
}

/// The session `id`, once the owner has shown it has one: a name it does
/// not know is said before the screen is taken.
fn known(connection: &mut Connection, id: &str) -> Result<String> {
    super::resolve::session(connection, id)
}

/// Where the person stands: the session works from there.
fn here() -> Result<String> {
    std::env::current_dir()?
        .into_os_string()
        .into_string()
        .map_err(|_| Error::new("InvalidDirectory"))
}

/// Takes every message that has come, and whether more can.
fn hear(connection: &Connection, happened: &mut VecDeque<Occurrence>) -> bool {
    let mut bytes = [0u8; 256];
    let wake = connection.wake_fd().as_raw_fd();

    // One byte was written for each message; they only say "look".
    // SAFETY: the descriptor is live and nonblocking, and `bytes` is writable.
    while unsafe { libc::read(wake, bytes.as_mut_ptr().cast(), bytes.len()) } > 0 {}

    loop {
        match connection.events.try_recv() {
            Ok(down) => happened.push_back(Occurrence::Down(down)),
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        }
    }
}

/// How far local time is from UTC now, in seconds east.
fn utc_offset() -> i32 {
    // SAFETY: `time` accepts null, and `localtime_r` fills the storage it is given.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut local: libc::tm = std::mem::zeroed();

        if libc::localtime_r(&now, &mut local).is_null() {
            return 0;
        }
        i32::try_from(local.tm_gmtoff).unwrap_or(0)
    }
}
