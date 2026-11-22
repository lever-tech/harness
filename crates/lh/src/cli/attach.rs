//! A person at a terminal, in one session the daemon holds.
//!
//! Nothing here decides what a key means or what a screen shows: that is
//! `lh_view::app`, the same for every surface. This carries what happened
//! to it and does what it asks, so leaving ends the client, never the
//! session.
use super::{Invocation, config_path, resolve::Wanted, setup};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection, Launch};
use lh_host::{
    clock::Clock,
    config::{Config, Looks},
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
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

/// The tag of the one request made before the view makes its own.
const CREATE: u64 = 0;

/// How long the loop waits while a reconnect is away before hearing
/// whether it came: short enough that a key is answered without a delay
/// worth noticing, long enough that an idle client stays idle.
const RECONNECT_MS: u64 = 80;

/// The time a person lived through since a client began. A machine that
/// sleeps does not count the time, and its wall does: what the wall has
/// more than the count, by enough to be a sleep and not a correction, is
/// added. So an age shown is true after a night with the lid closed, and
/// the time never goes back, whatever the wall is set to.
struct Lived {
    started: Instant,
    /// The count and the wall when last read.
    read: (u64, u64),
    slept: u64,
}

/// The least the wall runs ahead of the count for it to be a sleep.
const SLEEP_MS: u64 = 2000;

impl Lived {
    fn begin(clock: &Clock) -> Self {
        Self {
            started: clock.now(),
            read: (0, clock.wall_ms()),
            slept: 0,
        }
    }

    /// The milliseconds since it began.
    fn millis(&mut self, clock: &Clock) -> u64 {
        let counted = u64::try_from(clock.since(self.started).as_millis()).unwrap_or(u64::MAX);
        let read = (counted, clock.wall_ms());

        self.slept = self.slept.saturating_add(slept(self.read, read));
        self.read = read;

        counted.saturating_add(self.slept)
    }
}

/// What the machine slept between two reads of the count and the wall.
fn slept((counted, wall): (u64, u64), (counted_now, wall_now): (u64, u64)) -> u64 {
    let counted = counted_now.saturating_sub(counted);
    let passed = wall_now.saturating_sub(wall);

    Some(passed.saturating_sub(counted))
        .filter(|ahead| *ahead >= SLEEP_MS)
        .unwrap_or(0)
}

pub(super) fn run(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    if invocation.has("session") && invocation.has("auto") {
        // It is what a session is made with, and this one is made.
        let made = "--auto makes a new session: leave --session out";

        return Err(super::invalid(made, None));
    }
    if invocation.has("session") && invocation.has("shell") {
        // Where a session's shells run is fixed when it begins.
        let made = "--shell makes a new session: leave --session out";

        return Err(super::invalid(made, None));
    }

    // What cannot be read is said first, wherever it was typed.
    let wanted = Wanted::read(invocation)?;
    let prompt = super::prompt(invocation)?;

    // Refuse before starting a daemon or making a session for nobody.
    require_tty()?;
    let looks = looks(invocation)?;

    // A client that reaches inside this machine starts an owner for what it
    // reads here: a configuration that is missing is a setup step, said
    // while a session directory is still the only thing it could make.
    setup::ensure_config(invocation)?;

    let mut connection = connect(invocation)?;
    let (session, made) = match invocation.get("session") {
        Some(id) => (known(&mut connection, id)?, false),
        None => (create(&mut connection, invocation)?, true),
    };

    // A session that cannot be what was asked for is said while the
    // screen is still the shell's.
    wanted.settle(&mut connection, &session, made, &mut |_| Ok(()))?;

    open(invocation, connection, session, looks, prompt)
}

/// Opens the first session that needs the person, without creating one.
pub(super) fn next(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let looks = looks(invocation)?;
    let mut connection = connect(invocation)?;
    let briefs = super::resolve::watch(&mut connection)?;
    let chosen = lh_session::roster::list(&briefs, None)
        .into_iter()
        .find(|(_, brief)| brief.attention() < lh_session::roster::Attention::Running);

    match chosen {
        Some((_, brief)) => {
            let session = brief.id.clone();

            open(invocation, connection, session, looks, None)
        }
        None => {
            writeln!(out, "no session needs you")?;
            out.flush()?;
            Ok(0)
        }
    }
}

/// How this client looks, read before anything is started for it: a file
/// that cannot be read is said while the screen is still the shell's. With
/// no file there is no theme to read, and what is missing is the owner's
/// to say.
pub(super) fn looks(invocation: &Invocation<'_>) -> Result<Looks> {
    match Config::looks(&config_path(invocation)?) {
        Err(error) if error.name() == Error::FILE_NOT_FOUND => Ok(Looks {
            theme: Default::default(),
            border: lh_front::border::Part::unsaid(),
        }),
        read => read,
    }
}

/// Connects each terminal entry the same way, as a client a person is at.
fn connect(invocation: &Invocation<'_>) -> Result<Connection> {
    connect_as(invocation, None)
}

/// Connects under `client`, the name of a client that comes back; under a
/// new name without one.
fn connect_as(invocation: &Invocation<'_>, client: Option<String>) -> Result<Connection> {
    super::connect(invocation, true, client)
}

/// How to reach the owner again, read from the invocation and owned: a
/// reconnect is made on a thread of its own, which outlives the invocation
/// this client was asked with. It connects the way every terminal entry does.
struct Reconnect {
    host: Option<String>,
    state: PathBuf,
    launch: Launch,
}

impl Reconnect {
    /// Reads what a connection needs, or says what kept it from being read.
    fn read(invocation: &Invocation<'_>) -> Result<Self> {
        Ok(Self {
            host: invocation.get("host").map(str::to_owned),
            state: setup::state_dir(invocation)?,
            launch: setup::launch(invocation)?,
        })
    }

    /// Connects under `client`: through the command `--host` names, which
    /// nothing is started for, or to the owner of the state here.
    fn connect(self, client: String) -> Result<Connection> {
        if let Some(command) = self.host {
            return client::through(&command, true, Some(client));
        }

        let mut launch = self.launch;
        launch.attended = true;
        launch.client = Some(client);

        client::connect_or_start_with(&self.state, &launch)
    }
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
    looks: Looks,
    prompt: Option<String>,
) -> Result<u8> {
    require_tty()?;
    let mut terminal = Terminal::enter()?;
    terminal.dress(&looks.theme);
    let (width, height) = terminal.size();
    let env = Env {
        utc_offset_seconds: utc_offset(),
    };
    // The view's clock: only differences of it are ever shown.
    let clock = Clock::from_env();
    let mut lived = Lived::begin(&clock);

    // A session the person makes from here starts as this one did.
    let origin = Origin {
        directory: here()?,
        shells: super::shells(invocation)?,
        auto: invocation.has("auto"),
        program: format!("{} v{}", lh_host::TITLE, lh_host::VERSION),
        border: looks.border,
        started_unix_ms: clock.wall_ms(),
    };
    let client: String = connection.identity().into();
    let mut app = App::new(session, client.clone(), origin, env, width, height)
        .map_err(|fault| Error::new("Keymap").with(Fact::Reason(format!("{fault:?}"))))?;
    let mut now = || lived.millis(&clock);

    let mut connection = Some(connection);
    let mut intents = VecDeque::from(app.open());
    // What the person wrote on the way in goes as if written here first.
    intents.extend(prompt.into_iter().flat_map(|prompt| app.begin(prompt)));
    let mut happened = VecDeque::new();
    // The answer of a reconnect that is away, heard on a tick.
    let mut pending: Option<Receiver<Result<Connection>>> = None;

    loop {
        // A reconnect away is done when it says so: what it found is the
        // connection from here on, and the view hears it as it always did.
        let heard = pending.as_ref().map(Receiver::try_recv);

        match heard {
            Some(Ok(Ok(found))) => {
                connection = Some(found);
                happened.push_back(Occurrence::Found);
                pending = None;
            }

            Some(Ok(Err(error))) => {
                let why = error.name().to_owned();

                happened.push_back(Occurrence::Lost(Some(why)));
                pending = None;
            }

            // The attempt ended without an answer: nothing was gained, and
            // the view asks again as it does for any lost one.
            Some(Err(TryRecvError::Disconnected)) => {
                happened.push_back(Occurrence::Lost(None));
                pending = None;
            }

            // Still away, or none away at all: nothing to hear yet.
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        // Everything asked for is done before the next screen is shown.
        while !intents.is_empty() || !happened.is_empty() {
            while let Some(intent) = intents.pop_front() {
                match intent {
                    // What cannot be sent is lost, and said so even when no
                    // connection was left to send it on: a prompt is never
                    // dropped in silence.
                    Intent::Send(up) => {
                        let sent = connection
                            .as_mut()
                            .is_some_and(|connection| connection.send(&up).is_ok());

                        if !sent {
                            connection = None;
                            happened.push_back(Occurrence::Lost(None));
                        }
                    }

                    // An owner that takes its time to answer is no reason to
                    // freeze the screen: the attempt is made away from here,
                    // and the loop hears of it on a tick.
                    Intent::Connect if pending.is_none() => match Reconnect::read(invocation) {
                        Ok(how) => {
                            let (says, back) = mpsc::channel();
                            let client = client.clone();

                            thread::Builder::new()
                                .name("attach-reconnect".into())
                                .spawn(move || {
                                    // A client that left wants no answer.
                                    let _ = says.send(how.connect(client));
                                })?;
                            pending = Some(back);
                        }

                        Err(error) => {
                            let why = error.name().to_owned();

                            happened.push_back(Occurrence::Lost(Some(why)));
                        }
                    },

                    // One attempt at a time: an ask made while one is away
                    // is answered by that one.
                    Intent::Connect => {}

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
        // would return at once, for ever. A time the view names is how long
        // from now it falls, on the view's clock, and the wait is real: the
        // terminal is given the distance, never an instant of that clock.
        let named: Option<Duration> = app
            .due(at)
            .filter(|_| clock.runs())
            .map(|due| Duration::from_millis(due.saturating_sub(at)));
        // A reconnect away is heard on a tick that runs even where the view's
        // clock stands: a key, a redraw and a quit are never held up by an
        // owner slow to answer.
        let tick: Option<Duration> = pending
            .is_some()
            .then_some(Duration::from_millis(RECONNECT_MS));
        let wait = named.into_iter().chain(tick).min();
        let wake = connection.as_ref().map(Connection::wake_fd);

        let inputs = terminal.wait(wake, wait)?;

        // Nothing came: the time the view named did, unless the loop came
        // back sooner only to hear a reconnect.
        if inputs.is_empty() && wait == named {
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
        shells: super::shells(invocation)?,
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

#[cfg(test)]
mod tests {
    use super::slept;

    #[test]
    fn a_sleep_is_what_the_wall_has_more_than_the_count() {
        const NIGHT: u64 = 8 * 3_600_000;

        // Awake, both run alike, and a wall put right is no sleep.
        assert_eq!(slept((0, 1000), (500, 1500)), 0);
        assert_eq!(slept((0, 1000), (500, 3499)), 0);

        // Asleep, the count stood.
        assert_eq!(slept((500, 1500), (600, NIGHT + 1600)), NIGHT);

        // A wall set back takes nothing away.
        assert_eq!(slept((500, 9000), (600, 100)), 0);
    }
}
