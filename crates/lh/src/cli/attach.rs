//! A person at a terminal, in one session the daemon holds.
//!
//! Nothing here decides what a key means or what a screen shows: that is
//! `lh_tui::app`, the same for every surface. This carries what happened
//! to it and does what it asks, so leaving ends the client, never the
//! session.
use super::{
    Invocation, config_path, first,
    resolve::{self, Wanted},
    setup, spell, tell,
};
use lh_client::protocol::{Down, Event, UPLOAD_LIMIT, Up};
use lh_core::time::Wall;
use lh_core::{
    error::{Error, Fact, Result},
    text::shell_word,
};
use lh_daemon::client::Connection;
use lh_front::{
    notify::{Notify, Report},
    spell::Spell,
};
use lh_host::{
    clock::Clock,
    config::{Config, Paths},
};
use lh_looks::Looks;
use lh_terminal::{Input, Terminal};
use lh_tui::app::{App, ClipboardOutcome, ContextEdit, Intent, LocalFile, Occurrence, Origin};
use lh_view::page::lines::Env;
use std::{
    collections::{BTreeMap, VecDeque},
    io::{IsTerminal, Read as _, Seek as _, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

/// How long the loop waits while a reconnect is away before hearing
/// whether it came: short enough that a key is answered without a delay
/// worth noticing, long enough that an idle client stays idle.
const RECONNECT_MS: u64 = 80;

/// How long the loop waits while a local clipboard/file worker is running.
const WORKER_MS: u64 = 25;

/// How long a client that is going waits for the owner to say it kept the
/// drafts it sent on the way out. Past it the client goes anyway: the bytes
/// are already the owner's to read, and the bound is said once the terminal
/// is the shell's again.
const KEEP_MS: u64 = 400;

/// The time a person lived through since a client began. A machine that
/// sleeps does not count the time, and its wall does: what the wall has
/// more than the count, by enough to be a sleep and not a correction, is
/// added. So an age shown is true after a night with the lid closed, and
/// the time never goes back, whatever the wall is set to.
struct Lived {
    started: Instant,
    /// The count and the wall when last read.
    read: (u64, Wall),
    slept: u64,
}

/// The least the wall runs ahead of the count for it to be a sleep.
const SLEEP_MS: u64 = 2000;

impl Lived {
    fn begin(clock: &Clock) -> Self {
        Self {
            started: clock.now(),
            read: (0, clock.wall()),
            slept: 0,
        }
    }

    /// The milliseconds since it began.
    fn millis(&mut self, clock: &Clock) -> u64 {
        let counted = u64::try_from(clock.since(self.started).as_millis()).unwrap_or(u64::MAX);
        let read = (counted, clock.wall());

        self.slept = self.slept.saturating_add(slept(self.read, read));
        self.read = read;

        counted.saturating_add(self.slept)
    }
}

/// What the machine slept between two reads of the count and the wall.
fn slept((counted, wall): (u64, Wall), (counted_now, wall_now): (u64, Wall)) -> u64 {
    let counted = counted_now.saturating_sub(counted);
    let passed = wall_now.since(wall);

    Some(passed.saturating_sub(counted))
        .filter(|ahead| *ahead >= SLEEP_MS)
        .unwrap_or(0)
}

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    if invocation.has("session") && invocation.has("auto") {
        // It is what a session is made with, and this one is made.
        let made = "--auto makes a new session: leave --session out";

        return Err(super::invalid(made, None));
    }
    if invocation.has("session") && invocation.all("shell").len() > 1 {
        return Err(super::invalid(
            "at most one --shell may be given for an existing session",
            None,
        ));
    }
    // What cannot be read is said first, wherever it was typed.
    let wanted = Wanted::read(invocation)?;
    let prompt = super::prompt(invocation)?;

    // Refuse before starting a daemon or making a session for nobody.
    require_tty()?;
    if !first::offer(invocation, out)? {
        return Ok(1);
    }
    let looks = looks(invocation)?;
    let keymap = keymap(&looks)?;

    let mut connection = connect(invocation)?;
    let (session, made) = match invocation.get("session") {
        Some(id) => (resolve::session(&mut connection, id)?, false),
        None => (
            // Attach shows the session it makes, so that session is listed.
            resolve::create(&mut connection, invocation, false)?,
            true,
        ),
    };

    // A session that cannot be what was asked for is said while the
    // screen is still the shell's.
    if let Err(error) = wanted.settle(&mut connection, &session, made) {
        if made {
            let _ = resolve::delete(&mut connection, &session);
        }
        return Err(error);
    }

    open(invocation, connection, session, looks, keymap, prompt)
}

/// Opens the first session that needs the person, without creating one.
pub(super) fn next(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let looks = looks(invocation)?;
    let keymap = keymap(&looks)?;
    let mut connection = connect(invocation)?;
    let briefs = resolve::watch(&mut connection)?;
    let chosen = lh_client::roster::list(&briefs, None)
        .into_iter()
        .find(|(_, brief)| brief.attention() < lh_client::roster::Attention::Running);

    match chosen {
        Some((_, brief)) => {
            let session = brief.id.clone();

            open(invocation, connection, session, looks, keymap, None)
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
    match Config::read(&config_path(invocation)?, Looks::read) {
        Err(error) if error.name() == Error::FILE_NOT_FOUND => Ok(Looks::default()),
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

fn require_tty() -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Error::new("TerminalRequiresTty"));
    }
    Ok(())
}

/// Validates configured key overrides before connecting to the daemon or
/// entering raw mode.
fn keymap(looks: &Looks) -> Result<Option<lh_tui::keys::Keymap>> {
    if looks.keys.is_empty() {
        Ok(None)
    } else {
        Ok(Some(lh_tui::keys::Keymap::with_overrides(&looks.keys)?))
    }
}

/// Opens one chosen session using the shared terminal loop.
fn open(
    invocation: &Invocation<'_>,
    connection: Connection,
    session: String,
    looks: Looks,
    keymap: Option<lh_tui::keys::Keymap>,
    prompt: Option<String>,
) -> Result<u8> {
    require_tty()?;
    let notify = looks.notify;
    let zoom = looks.zoom;
    let spell = looks.spell;
    let config = config_path(invocation)?;

    let mut terminal = Terminal::enter()?;
    terminal.dress(&looks.theme);
    let (width, height) = terminal.size();
    let env = Env {
        utc_offset_seconds: utc_offset(),
    };
    // The view's clock: only differences of it are ever shown.
    let clock = Clock::from_env();

    // A session the person makes from here starts as this one did.
    let origin = Origin {
        directory: resolve::here()?,
        shells: super::shells(invocation)?,
        auto: invocation.has("auto"),
        program: format!("{} {}", lh_host::TITLE, lh_host::VERSION),
        status: looks.status,
        picks: lh_view::settings::Picks::new(
            invocation.get("profile").map(str::to_owned),
            invocation.get("model").map(str::to_owned),
            super::effort(invocation)?,
        ),
        started_unix_ms: clock.wall(),
        remote: invocation.has("host"),
    };
    let name: String = connection.identity().into();
    let mut app = App::new(session, name.clone(), origin, env, width, height)
        .map_err(|fault| Error::new("Keymap").with(Fact::Reason(format!("{fault:?}"))))?;
    app.set_notify(notify.clone());
    // tmux says it only where `focus-events` is on, and screen never does.
    if ["TMUX", "STY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        app.set_focus_unsure();
    }
    app.set_zoom(zoom);

    if let Some(keymap) = keymap {
        app.set_keymap(keymap);
    }

    let mut client = Client {
        name,
        terminal,
        app,
        clock,
        connection: Some(connection),
        // The drafts sent and not heard kept yet: what a client going waits
        // for, a bounded while.
        sent: Sent::default(),
        resume: notify
            .report
            .contains(&Report::Resume)
            .then(tell::Resume::here)
            .flatten(),
        notify,
        spell,
        config,
    };

    // However the loop ends — the key that quits, a hangup, a fault of the
    // terminal or of the owner — the client leaves by this one way, so that
    // the screen is given back and the line said whatever happened.
    let ended = client.carry(invocation, prompt);

    client.leave(invocation, ended)
}

/// A client at a terminal, for as long as it lasts: what it paints on, what it
/// drives, what it speaks to, and what it has sent and not heard kept yet.
struct Client {
    /// The name this client is known to the owner by.
    name: String,
    terminal: Terminal,
    app: App,
    /// The view's clock: only differences of it are ever shown.
    clock: Clock,
    connection: Option<Connection>,
    sent: Sent,
    notify: Notify,
    /// How the terminal is told what brings this client back, where it asks.
    resume: Option<tell::Resume>,
    spell: Spell,
    /// The file this client was configured by: the person's words are kept
    /// beside it.
    config: PathBuf,
}

impl Client {
    /// The loop a client is while it lasts: what happens is carried to the
    /// view, and what the view asks for is done before the next screen is
    /// shown. It ends with a value — `Ok` for the key that quits and for a
    /// hangup, the fault for anything the terminal or the owner did — so that
    /// `open` says the same thing however it ended.
    fn carry(&mut self, invocation: &Invocation<'_>, prompt: Option<String>) -> Result<u8> {
        let Client {
            terminal,
            app,
            clock,
            connection,
            name,
            sent,
            notify,
            resume,
            spell,
            config,
        } = self;
        let client: &str = name;
        let stats_state = super::state_dir(invocation).ok();
        // A file that cannot be read is carried to the panel rather than kept
        // from the screen: a session reads only the profile it runs, so a spare
        // record it never reads must not shut a person out of a session that
        // opened. The panel says the file could not be read, and draws no
        // figure from a guess.
        let stats_billings = super::setup::billings(invocation);
        let mut lived = Lived::begin(clock);
        let mut now = || lived.millis(clock);

        let mut intents = VecDeque::from(app.open());
        // What the person wrote on the way in goes as if written here first.
        intents.extend(prompt.into_iter().flat_map(|prompt| app.begin(prompt)));
        let mut happened = VecDeque::new();
        // The answer of a reconnect that is away, heard on a tick.
        let mut pending: Option<Receiver<Result<Connection>>> = None;
        // Results from local clipboard/file reader workers.
        let (worker_tx, worker_rx) = mpsc::channel::<Occurrence>();
        let active_workers = Arc::new(AtomicUsize::new(0));
        // Results owed: one for each worker started, one given back for each one
        // read. While one is owed the loop never waits longer than a worker's
        // tick, so a result already in the channel is read before the next sleep,
        // and one whose worker finished between the drain and the wait is no
        // longer waited past.
        let mut owed = Owed::default();

        // The dictionaries take a moment to read, and the screen waits for no
        // word to be checked. One that cannot be read here is none.
        if spell.on {
            let tx = worker_tx.clone();
            let guard = WorkerGuard::enter(&active_workers);
            let (spell, config) = (spell.clone(), config.clone());
            let spawned = thread::Builder::new()
                .name("attach-spell".into())
                .spawn(move || {
                    let _guard = guard;
                    let machine = spell::Machine::here();
                    let (speller, problem) = spell::load(&spell, &machine, &config);
                    let _ = tx.send(Occurrence::Speller { speller, problem });
                });

            if spawned.is_ok() {
                owed.started();
            }
        }

        loop {
            while let Ok(occurrence) = worker_rx.try_recv() {
                owed.drained();
                happened.push_back(occurrence);
            }
            // A reconnect away is done when it says so: what it found is the
            // connection from here on, and the view hears it as it always did.
            let heard = pending.as_ref().map(Receiver::try_recv);

            match heard {
                Some(Ok(Ok(found))) => {
                    *connection = Some(found);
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
                            if let Up::Draft { session, from, .. } = &up {
                                sent.saved(session, *from);
                            }

                            let took = connection
                                .as_mut()
                                .is_some_and(|connection| connection.send(&up).is_ok());

                            if !took {
                                *connection = None;
                                happened.push_back(Occurrence::Lost(None));
                            }
                        }

                        // An owner that takes its time to answer is no reason to
                        // freeze the screen: the attempt is made away from here,
                        // and the loop hears of it on a tick.
                        Intent::Connect if pending.is_none() => {
                            match setup::Target::read(invocation) {
                                Ok(how) => {
                                    let (says, back) = mpsc::channel();
                                    let client = client.to_owned();

                                    thread::Builder::new()
                                        .name("attach-reconnect".into())
                                        .spawn(move || {
                                            // A client that left wants no answer.
                                            let _ = says.send(how.connect(true, Some(client)));
                                        })?;
                                    pending = Some(back);
                                }

                                Err(error) => {
                                    let why = error.name().to_owned();

                                    happened.push_back(Occurrence::Lost(Some(why)));
                                }
                            }
                        }

                        // One attempt at a time: an ask made while one is away
                        // is answered by that one.
                        Intent::Connect => {}

                        Intent::DiscardInput => terminal.discard_input()?,

                        Intent::Ring(ring) => {
                            let first = stats_state
                                .as_deref()
                                .is_none_or(|state| tell::first(state, &ring, clock.wall()));

                            if first {
                                terminal.ring(&ring, &notify.how)?;
                                if let Err(error) = tell::run(&notify.command, &ring) {
                                    happened.push_back(Occurrence::Problem(error));
                                }
                            }
                        }

                        Intent::Copy(text) => {
                            terminal.copy(&text)?;
                            let _ = super::clipboard::copy(&text);
                        }

                        Intent::Learn(word) => {
                            if let Err(error) = spell::learn(config, &word) {
                                let why = format!("not kept: {}", error.report(false));

                                happened.push_back(Occurrence::Problem(why));
                            }
                        }

                        Intent::Edit(draft) => {
                            let edited = super::editor::edit(terminal, &draft);
                            let edited = edited.map_err(|error| error.report(false));

                            happened.push_back(Occurrence::Edited(edited));
                            happened.push_back(resized(terminal));
                        }

                        Intent::EditContext {
                            session,
                            base_seq,
                            slots,
                        } => {
                            let outcome = match super::editor::edit_context(terminal, &slots) {
                                Ok(super::editor::ContextEditOutcome::Apply {
                                    entries,
                                    summary,
                                }) => ContextEdit::Apply {
                                    session,
                                    base_seq,
                                    entries,
                                    summary,
                                },
                                Ok(super::editor::ContextEditOutcome::Cancelled) => {
                                    ContextEdit::Cancelled
                                }
                                Err(error) => ContextEdit::Failed(error.report(false)),
                            };

                            happened.push_back(Occurrence::ContextEdited(outcome));
                            happened.push_back(resized(terminal));
                        }

                        Intent::Read(text) => {
                            let read = super::editor::edit(terminal, &text);

                            if let Err(error) = read {
                                happened.push_back(Occurrence::Edited(Err(error.report(false))));
                            }
                            happened.push_back(resized(terminal));
                        }

                        Intent::Stats(query) => {
                            let tx = worker_tx.clone();
                            let state = stats_state.clone();
                            let billings = stats_billings.clone();
                            let guard = WorkerGuard::enter(&active_workers);
                            let spawned = thread::Builder::new().name("attach-stats".into()).spawn(
                                move || {
                                    let _guard = guard;
                                    let outcome = match &billings {
                                        Ok(billings) => {
                                            run_tui_stats(state.as_deref(), billings, &query)
                                        }
                                        Err(error) => Err(format!(
                                            "the configuration could not be read: {error}"
                                        )),
                                    };
                                    let _ = tx.send(Occurrence::Stats(outcome));
                                },
                            );
                            match spawned {
                                Ok(_) => owed.started(),
                                Err(err) => happened.push_back(Occurrence::Stats(Err(format!(
                                    "could not start stats worker: {err}"
                                )))),
                            }
                        }

                        Intent::ReadClipboard { id, session } => {
                            let tx = worker_tx.clone();
                            let worker_session = session.clone();
                            let guard = WorkerGuard::enter(&active_workers);
                            let spawned = thread::Builder::new().name("attach-clip".into()).spawn(
                                move || {
                                    let _guard = guard;
                                    let outcome = read_clipboard_outcome();
                                    let _ = tx.send(Occurrence::Clipboard {
                                        id,
                                        session: worker_session,
                                        outcome,
                                    });
                                },
                            );
                            match spawned {
                                Ok(_) => owed.started(),
                                Err(err) => happened.push_back(Occurrence::Clipboard {
                                    id,
                                    session,
                                    outcome: ClipboardOutcome::Error(format!(
                                        "could not start clipboard reader: {err}"
                                    )),
                                }),
                            }
                        }

                        Intent::ReadFile { id, session, path } => {
                            let tx = worker_tx.clone();
                            let worker_session = session.clone();
                            let worker_path = path.clone();
                            let guard = WorkerGuard::enter(&active_workers);
                            let spawned = thread::Builder::new().name("attach-file".into()).spawn(
                                move || {
                                    let _guard = guard;
                                    let expanded = expand_tilde(&worker_path);
                                    let result = read_local_file(&expanded);
                                    let _ = tx.send(Occurrence::LocalFile {
                                        id,
                                        session: worker_session,
                                        result,
                                        note: None,
                                    });
                                },
                            );
                            match spawned {
                                Ok(_) => owed.started(),
                                Err(err) => happened.push_back(Occurrence::LocalFile {
                                    id,
                                    session,
                                    result: Err(format!("could not read {path}: {err}")),
                                    note: None,
                                }),
                            }
                        }

                        Intent::ProbeMediaPaste {
                            id,
                            session,
                            path,
                            raw,
                        } => {
                            let tx = worker_tx.clone();
                            let worker_raw = raw.clone();
                            let guard = WorkerGuard::enter(&active_workers);
                            let spawned = thread::Builder::new().name("attach-probe".into()).spawn(
                                move || {
                                    let _guard = guard;
                                    let occ = match probe_local_media(&path) {
                                        Some((result, note)) => Occurrence::LocalFile {
                                            id,
                                            session,
                                            result,
                                            note,
                                        },
                                        None => Occurrence::PasteFallback {
                                            id,
                                            text: worker_raw,
                                        },
                                    };
                                    let _ = tx.send(occ);
                                },
                            );
                            match spawned {
                                Ok(_) => owed.started(),
                                Err(_) => {
                                    happened.push_back(Occurrence::PasteFallback { id, text: raw })
                                }
                            }
                        }

                        // What is typed goes before the client does, and the
                        // owner says whether it kept it.
                        Intent::Quit => {
                            if let Some(gone) = resume
                                .as_mut()
                                .and_then(|resume| resume.clear(clock.wall()))
                            {
                                terminal.command(&gone)?;
                            }
                            return Ok(0);
                        }
                    }
                }

                if let Some(occurrence) = happened.pop_front() {
                    intents.extend(app.handle(occurrence, now()));
                }
            }

            let at = now();
            let began = clock.now();
            let screen = app.screen(at);
            terminal.title(&screen.title)?;
            terminal.paint(&screen.lines, screen.caret)?;
            if notify.report.contains(&Report::Status) {
                terminal.report(&app.records())?;
            }
            if let Some(resume) = resume {
                let session = app.saved().then(|| app.session());
                let argv =
                    session.and_then(|session| tell::argv(invocation, reach(invocation), session));

                if let Some(said) = resume.change(argv, clock.wall()) {
                    terminal.command(&said)?;
                }
            }

            // A draw is the shortest wait worth having. A reply being shown out
            // asks to be drawn as often as its front moves, which on a long answer
            // is more often than this terminal can draw: waiting no less than the
            // last draw took keeps the drawing from eating the answers to the
            // keyboard, and a front that is looked at late has more of it to show
            // rather than one lost. The bound is what the machine says, so a draw
            // that costs nothing is bound by nothing and no pace is chosen here.
            let drew = clock.now().saturating_duration_since(began).as_millis() as u64;

            // On a clock that stands, a time due never comes: waiting for it
            // would return at once, for ever. A time the view names is how long
            // from now it falls, on the view's clock, and the wait is real: the
            // terminal is given the distance, never an instant of that clock.
            let named: Option<Duration> = app
                .due(at)
                .filter(|_| clock.runs())
                .map(|due| Duration::from_millis(due.max(at + drew).saturating_sub(at)));
            // A reconnect away is heard on a tick that runs even where the view's
            // clock stands: a key, a redraw and a quit are never held up by an
            // owner slow to answer. So is a result a worker owes: one started this
            // round may already be done, its answer in the channel, and one still
            // running will answer soon — the wait is short either way, so the loop
            // never sleeps past an answer that has already come.
            let owed_awake = owed.keep_awake(active_workers.load(Ordering::Relaxed));
            let tick: Option<Duration> = if owed_awake {
                Some(Duration::from_millis(WORKER_MS))
            } else if pending.is_some() {
                Some(Duration::from_millis(RECONNECT_MS))
            } else {
                None
            };
            let wait = named.into_iter().chain(tick).min();
            let wake = connection.as_ref().map(Connection::wake_fd);

            let inputs = match terminal.wait(wake, wait) {
                Ok(inputs) => inputs,
                // A hangup is not a reason to lose what is typed: what the
                // person has is kept first, a bounded while, and the signal goes
                // on once it is.
                Err(error) if error.name() == "TerminalInterrupted" => return Ok(0),
                Err(error) => return Err(error),
            };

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
                            && !hear(heard, sent, client, &mut happened)
                        {
                            // A closed connection stays readable: stop waiting
                            // on it.
                            *connection = None;
                            happened.push_back(Occurrence::Lost(None));
                        }
                    }

                    // The terminal paints anew after a stop; nothing was missed
                    // that the connection does not still hold. Its size may be
                    // another by now.
                    Input::Resumed => {
                        // Another program had the terminal, and may have left
                        // it with its own way back.
                        if let Some(resume) = resume {
                            resume.again();
                        }
                        happened.push_back(resized(terminal));
                    }
                }
            }
        }
    }

    /// The one way out: every draft typed and not saved is sent, and the owner
    /// is given a bounded while to say it kept each of them. The screen is the
    /// person's again before anything is said of it — a notice printed while
    /// the full screen holds the terminal is a notice nobody sees — and a
    /// signal that ended the loop goes on after all of it. What ended the loop
    /// is what the caller gets: the fault says itself, on stderr, once the
    /// screen is the person's.
    fn leave(&mut self, invocation: &Invocation<'_>, ended: Result<u8>) -> Result<u8> {
        let Client {
            terminal,
            app,
            connection,
            name,
            sent,
            ..
        } = self;
        let client: &str = name;

        terminal.give_back();
        // The wait for the owner's word is the real clock's, whatever clock
        // the view keeps: a test that moves its own must not move this bound.
        let kept = keep(app, &Clock::default(), connection, client, sent);

        let draft = format!("the draft of {}", names(app, sent));
        match kept {
            Kept::All => {}
            Kept::Unconfirmed => {
                eprintln!("lh: {draft} was sent, and the owner did not say it kept it")
            }
            Kept::Unsent => {
                eprintln!("lh: {draft} could not be sent: there is no owner to keep it")
            }
        }

        // The screen is the person's again: one line says how to come back to
        // the session it showed, said after what became of the drafts and
        // before a signal that ended the loop goes on.
        if let Some(line) = reopen(invocation, app.session()) {
            let mut out = std::io::stdout();

            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }

        terminal.end();
        ended
    }
}

/// The command that opens the session this client showed again, with the
/// flags that reach that same session where they are not the ones lh finds by
/// itself. Every value is the shell's word, so a directory or a command with
/// spaces in it is one each. Nothing where the screen held no session: a
/// client that never made one has none to name, and a command that opens
/// nothing is one a person retries.
pub(super) fn reopen(invocation: &Invocation<'_>, session: &str) -> Option<String> {
    if session.is_empty() {
        return None;
    }

    let mut words = vec!["lh".to_owned()];
    words.extend(reach(invocation));
    words.extend(["--session".to_owned(), session.to_owned()]);

    let words: Vec<String> = words.iter().map(|word| shell_word(word)).collect();
    Some(words.join(" "))
}

/// The flags that reach this client's owner where lh would not find it by
/// itself.
fn reach(invocation: &Invocation<'_>) -> Vec<String> {
    [
        config_flag(invocation),
        state_flag(invocation),
        invocation
            .get("host")
            .map(|command| ["--host".to_owned(), command.to_owned()]),
    ]
    .into_iter()
    .flatten()
    .flatten()
    .collect()
}

/// `--config FILE` for the file this client read, where that is not the one lh
/// finds by itself: a file that is the default says nothing a command needs.
/// The path is named whole, so the line works from whatever directory the
/// person runs it in; one whose place cannot be named is said as it was given
/// rather than dropped.
fn config_flag(invocation: &Invocation<'_>) -> Option<[String; 2]> {
    let given = invocation.get("config")?;
    let path = super::config_path(invocation).unwrap_or_else(|_| PathBuf::from(given));

    match Paths::discover().ok().map(|paths| paths.config) {
        Some(found) if found == path => None,
        _ => Some(["--config".to_owned(), path.to_string_lossy().into_owned()]),
    }
}

/// `--state-dir DIR` for the directory this client's owner keeps its state in,
/// where that is not the one lh finds by itself: a directory that is the
/// default, or one named another way that comes to the same place, says
/// nothing a command needs. The path is named whole, so the line works from
/// whatever directory the person runs it in.
fn state_flag(invocation: &Invocation<'_>) -> Option<[String; 2]> {
    let given = invocation.get("state-dir")?;
    let dir = super::state_dir(invocation)
        .ok()
        .and_then(|dir| lh_host::file::absolute(&dir).ok())
        .unwrap_or_else(|| PathBuf::from(given));

    match lh_host::config::state_root().ok() {
        Some(found) if found == dir => None,
        _ => Some(["--state-dir".to_owned(), dir.to_string_lossy().into_owned()]),
    }
}

/// What became of the drafts a client sent on its way out.
enum Kept {
    /// The owner said it kept every one of them.
    All,
    /// The owner was sent them, and said nothing before the bound passed.
    Unconfirmed,
    /// There was nowhere to send them.
    Unsent,
}

/// How many messages a client leaving reads at most while it waits: a session
/// busy enough to fill the channel is no reason to wait on past the bound.
const HEARD_MOST: usize = 64;

/// How many times a client leaving sends what the view holds: what is typed,
/// and what a save the owner did not take turns it into.
const ROUNDS: usize = 3;

/// The sessions whose drafts the owner has not said it kept, named as the
/// person knows them.
fn names(app: &App, sent: &Sent) -> String {
    let names: Vec<String> = (sent.0.keys()).map(|session| app.label(session)).collect();

    match names.len() {
        0 => String::new(),
        1 => names.join(""),
        _ => format!("{} and {} more", names[0], names.len() - 1),
    }
}

/// Sends the drafts typed and not saved, then waits at most [`KEEP_MS`] for
/// the owner to say it kept every draft sent and not answered. A save the
/// owner does not take is answered, not kept: what the view holds joins what
/// the owner named, and that is sent too, within the same while. The clock is
/// the caller's: a client of a test is given one that stands, and the wait is
/// the same bound of real time either way.
fn keep(
    app: &mut App,
    clock: &Clock,
    connection: &mut Option<Connection>,
    client: &str,
    sent: &mut Sent,
) -> Kept {
    let until = clock.now() + Duration::from_millis(KEEP_MS);

    // Three sendings at most: what is typed, and what a refusal turns it
    // into, and no more than one answer to each — all within the same bound.
    for _ in 0..ROUNDS {
        for up in app.flush().into_iter().filter_map(|intent| match intent {
            Intent::Send(up) => Some(up),
            _ => None,
        }) {
            if let Up::Draft { session, from, .. } = &up {
                sent.saved(session, *from);
            }

            let took = connection
                .as_mut()
                .is_some_and(|connection| connection.send(&up).is_ok());

            if !took {
                return Kept::Unsent;
            }
        }

        if sent.is_empty() {
            return Kept::All;
        }
        let Some(open) = connection.as_ref() else {
            return Kept::Unsent;
        };

        for _ in 0..HEARD_MOST {
            if sent.is_empty() {
                return Kept::All;
            }

            let left = until.saturating_duration_since(clock.now());
            if left.is_zero() {
                return Kept::Unconfirmed;
            }

            let Ok(down) = open.events.recv_timeout(left) else {
                return Kept::Unconfirmed;
            };
            // The owner's own word that it kept the draft this client saved,
            // or that it holds another and what was sent is joined with it.
            sent.heard(&down, client);
        }
    }

    match sent.is_empty() {
        true => Kept::All,
        false => Kept::Unconfirmed,
    }
}

/// The size of a terminal that was away, which may have changed unseen.
fn resized(terminal: &Terminal) -> Occurrence {
    let (width, height) = terminal.size();

    Occurrence::Resize { width, height }
}

/// Takes every message that has come, and whether more can.
fn hear(
    connection: &Connection,
    sent: &mut Sent,
    client: &str,
    happened: &mut VecDeque<Occurrence>,
) -> bool {
    let mut bytes = [0u8; 256];
    let wake = connection.wake_fd().as_raw_fd();

    // One byte was written for each message; they only say "look".
    // SAFETY: the descriptor is live and nonblocking, and `bytes` is writable.
    while unsafe { libc::read(wake, bytes.as_mut_ptr().cast(), bytes.len()) } > 0 {}

    loop {
        match connection.events.try_recv() {
            Ok(down) => {
                sent.heard(&down, client);
                happened.push_back(Occurrence::Down(down));
            }
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        }
    }
}

/// The drafts this client sent that the owner has not said it kept yet, by
/// session: what a client leaving waits for, a bounded while.
///
/// A save is answered by the `draft` the owner tells every client following
/// the session, this one included: its own save, come back with its name on
/// it. That answer is read wherever a message is, on the loop's own path as
/// much as on the one a client leaving waits on, so a draft already kept is
/// never waited for again.
#[derive(Default)]
struct Sent(BTreeMap<String, u64>);

impl Sent {
    /// The save of `session` written from the draft at `from`: the owner
    /// keeps it under the next revision, and says so under that one.
    fn saved(&mut self, session: &str, from: u64) {
        self.0.insert(session.to_owned(), from.saturating_add(1));
    }

    /// The owner's word about a save of this client's, if this is it: it kept
    /// it, or it holds another draft and says what this one was written from.
    fn heard(&mut self, down: &Down, client: &str) -> bool {
        match down {
            Down::Event {
                session,
                event: Event::Draft { by, revision, .. },
            } if by == client && self.0.get(session) == Some(revision) => {
                self.0.remove(session).is_some()
            }
            // The save was not taken: the view joins what it holds with what
            // the owner named, and saves that. What was sent is no longer
            // waited for.
            Down::DraftConflict { session, .. } => self.0.remove(session).is_some(),
            _ => false,
        }
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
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

/// RAII counter for running background worker threads, decrementing even on panic.
struct WorkerGuard(Arc<AtomicUsize>);

impl WorkerGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(counter))
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The results the loop is still owed, one for each worker started: a result
/// is read by the drain, and a wait must never sleep past one already sent.
#[derive(Default)]
struct Owed {
    count: usize,
    /// A round stood in which nothing was drained and no worker is alive: the
    /// one look that settles whether a result was sent just before the wait.
    quiet: bool,
}

impl Owed {
    /// A worker was started, and one result will be sent. A quiet the round
    /// before gave up on said nothing of this one: it is looked for once of
    /// its own, however fast it answers.
    fn started(&mut self) {
        self.count += 1;
        self.quiet = false;
    }

    /// One result was read.
    fn drained(&mut self) {
        self.count = self.count.saturating_sub(1);
        self.quiet = false;
    }

    /// Whether the loop must look at the channel again before it sleeps, with
    /// `alive` workers still running. A result owed is a reason to look again
    /// soon, even where no worker is alive: the send comes before its guard is
    /// dropped, so one more look finds what the drain before it missed. A
    /// second such round is a worker that died without answering, and waiting
    /// for a result that will never come would be a tick for ever.
    fn keep_awake(&mut self, alive: usize) -> bool {
        if self.count == 0 {
            return false;
        }
        if alive > 0 {
            self.quiet = false;

            return true;
        }
        let look = !self.quiet;

        self.quiet = true;
        if !look {
            self.count = 0;
        }

        look
    }
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn read_clipboard_outcome() -> ClipboardOutcome {
    match super::clipboard::read() {
        Ok(super::clipboard::Clip::Empty) => ClipboardOutcome::Empty,
        Ok(super::clipboard::Clip::Text(text)) => ClipboardOutcome::Text(text),
        Ok(super::clipboard::Clip::Media { ext, bytes }) => ClipboardOutcome::Media {
            ext: ext.into(),
            data: lh_core::base64::standard(&bytes),
        },
        Ok(super::clipboard::Clip::File(path)) => match read_local_file(&path) {
            Ok(file) => ClipboardOutcome::File(file),
            Err(why) => ClipboardOutcome::Error(why),
        },
        Err(why) => ClipboardOutcome::Error(why),
    }
}

fn read_local_file(path: &Path) -> std::result::Result<LocalFile, String> {
    let display = path.display();
    let meta = std::fs::metadata(path).map_err(|err| format!("{display}: {err}"))?;
    if meta.is_dir() {
        return Err(format!("{display}: is a directory"));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("file")
        .to_owned();

    let limit_mib = UPLOAD_LIMIT / (1024 * 1024);
    if meta.len() > UPLOAD_LIMIT as u64 {
        return Err(format!("{name}: over {limit_mib} MiB"));
    }

    let file = std::fs::File::open(path).map_err(|err| format!("{display}: {err}"))?;
    let mut bytes = Vec::new();
    let cap = (UPLOAD_LIMIT as u64).saturating_add(1);
    file.take(cap)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{display}: {err}"))?;
    if bytes.len() > UPLOAD_LIMIT {
        return Err(format!("{name}: over {limit_mib} MiB"));
    }

    Ok(LocalFile {
        name,
        data: lh_core::base64::standard(&bytes),
    })
}

/// Probes whether `path` is an existing local regular file with supported media
/// magic bytes. Returns `None` if it should stay a plain text paste.
fn probe_local_media(
    path: &str,
) -> Option<(std::result::Result<LocalFile, String>, Option<String>)> {
    let expanded = expand_tilde(path);
    let meta = std::fs::metadata(&expanded).ok()?;
    if !meta.is_file() {
        return None;
    }
    let name = expanded
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("file")
        .to_owned();

    let mut file = std::fs::File::open(&expanded).ok()?;
    let mut head = [0u8; 16];
    let n = file.read(&mut head).ok()?;
    // Check magic bytes first so non-media files never allocate up to UPLOAD_LIMIT.
    lh_host::media::magic(&head[..n])?;

    let limit_mib = UPLOAD_LIMIT / (1024 * 1024);
    if meta.len() > UPLOAD_LIMIT as u64 {
        return Some((Err(format!("{name}: over {limit_mib} MiB")), None));
    }

    file.rewind().ok()?;
    let mut bytes = Vec::new();
    let cap = (UPLOAD_LIMIT as u64).saturating_add(1);
    file.take(cap).read_to_end(&mut bytes).ok()?;

    if bytes.len() > UPLOAD_LIMIT {
        return Some((Err(format!("{name}: over {limit_mib} MiB")), None));
    }

    let note = format!("attached {name} · local path not on remote host");
    Some((
        Ok(LocalFile {
            name,
            data: lh_core::base64::standard(&bytes),
        }),
        Some(note),
    ))
}

fn run_tui_stats(
    state: Option<&Path>,
    billings: &lh_core::usage::Billings,
    query: &str,
) -> std::result::Result<lh_client::stats::StatsReport, String> {
    let state = state.ok_or_else(|| "stats unavailable: no local state directory".to_owned())?;
    let now = super::stats::now();
    let mut filter = lh_client::stats::StatsFilter {
        since_ms: lh_client::stats::parse_time_bound("30d", now, false)?,
        range: Some("30d".into()),
        ..lh_client::stats::StatsFilter::default()
    };
    for token in query.split_whitespace() {
        if let Ok(group) = lh_client::stats::GroupBy::parse(token) {
            filter.group_by = group;
        } else if let Ok(purpose) = lh_client::stats::parse_purpose(token) {
            filter.purpose = Some(purpose);
        } else if let Ok(bound) = lh_client::stats::parse_time_bound(token, now, false) {
            // The word the person typed is what the title says the range is.
            filter.range = bound.map(|_| token.to_owned());
            filter.since_ms = bound;
        } else {
            filter.model = Some(token.to_owned());
        }
    }
    lh_daemon::stats::collect(state, filter, billings, true, now, &mut |_| {})
        .map_err(|err| err.report(false))
}

#[cfg(test)]
mod tests {
    use super::{Owed, Sent, slept};
    use lh_client::protocol::{Down, Event};
    use lh_core::time::Wall;

    #[test]
    fn a_result_owed_keeps_the_loop_awake_and_a_worker_that_never_answers_does_not() {
        let mut owed = Owed::default();
        assert!(!owed.keep_awake(0), "nothing owed: the loop may sleep");

        // A worker runs: look again soon, however long it takes.
        owed.started();
        assert!(owed.keep_awake(1), "a worker is running");
        assert!(owed.keep_awake(1), "still running");

        // Read: nothing is owed, and the loop may sleep.
        owed.drained();
        assert!(!owed.keep_awake(0), "the result was read");

        // A result whose guard is already dropped was sent before it was: one
        // more look finds it, and the wait never sleeps past it.
        owed.started();
        assert!(owed.keep_awake(0), "a result may have just been sent");
        owed.drained();
        assert!(!owed.keep_awake(0), "and it was there");

        // A worker that died without answering: one look, and then no more,
        // rather than a tick for ever.
        owed.started();
        assert!(owed.keep_awake(0), "a result may have just been sent");
        assert!(!owed.keep_awake(0), "no worker is alive: nothing will come");
        assert!(!owed.keep_awake(0), "and the loop sleeps again");

        // The next worker is looked for once even where it has already
        // finished: the quiet the round before gave up on says nothing of it.
        owed.started();
        assert!(owed.keep_awake(0), "a new result is looked for once");
        owed.drained();
        assert!(!owed.keep_awake(0), "read");

        // And one that runs is owed for as long as it takes.
        owed.started();
        assert!(owed.keep_awake(1), "a new worker is running");
        owed.drained();
        assert!(!owed.keep_awake(0), "read");
    }

    /// The owner's word that it kept a save of a session, by its author and
    /// under its revision.
    fn kept(session: &str, revision: u64, by: &str) -> Down {
        Down::Event {
            session: session.into(),
            event: Event::Draft {
                text: String::new(),
                caret: 0,
                revision,
                by: by.into(),
            },
        }
    }

    #[test]
    fn a_save_the_owner_did_not_take_is_no_longer_waited_for() {
        const CLIENT: &str = "00000000000000aa";
        let mut sent = Sent::default();

        // A save written from the draft at 2 was answered with another draft:
        // nothing of it waits, because the view saves what it holds joined
        // with what the owner named.
        sent.saved("root", 2);
        let conflict = Down::DraftConflict {
            session: "root".into(),
            text: "mine".into(),
            caret: 4,
            revision: 9,
        };

        assert!(sent.heard(&conflict, CLIENT));
        assert!(sent.is_empty());
        assert!(!sent.heard(&conflict, CLIENT), "said once");
    }

    #[test]
    fn a_save_the_owner_kept_is_no_longer_waited_for() {
        const CLIENT: &str = "00000000000000aa";
        let mut sent = Sent::default();

        // A save written from the draft at 2 is kept under 3, and nothing
        // else answers for it.
        sent.saved("root", 2);
        assert!(!sent.is_empty());
        assert!(!sent.heard(&kept("root", 3, "00000000000000bb"), CLIENT));
        assert!(
            !sent.heard(&kept("root", 2, CLIENT), CLIENT),
            "another save"
        );
        assert!(!sent.is_empty());

        // Its own save, at the revision it was written from: nothing waits
        // for it any more, and waiting on it would say it was not kept.
        assert!(sent.heard(&kept("root", 3, CLIENT), CLIENT));
        assert!(sent.is_empty());
    }

    #[test]
    fn a_sleep_is_what_the_wall_has_more_than_the_count() {
        const NIGHT: u64 = 8 * 3_600_000;

        // Awake, both run alike, and a wall put right is no sleep.
        assert_eq!(
            slept((0, Wall::from_millis(1000)), (500, Wall::from_millis(1500))),
            0
        );
        assert_eq!(
            slept((0, Wall::from_millis(1000)), (500, Wall::from_millis(3499))),
            0
        );

        // Asleep, the count stood.
        assert_eq!(
            slept(
                (500, Wall::from_millis(1500)),
                (600, Wall::from_millis(NIGHT + 1600))
            ),
            NIGHT
        );

        // A wall set back takes nothing away.
        assert_eq!(
            slept(
                (500, Wall::from_millis(9000)),
                (600, Wall::from_millis(100))
            ),
            0
        );
    }

    #[test]
    fn local_file_and_remote_media_probe_respect_magic_and_bounds() {
        let dir = lh_testkit::tempdir();
        let png = dir.path().join("shot.png");
        let png_bytes = lh_core::base64::unstandard("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==").unwrap();
        std::fs::write(&png, &png_bytes).unwrap();

        let read = super::read_local_file(&png).unwrap();
        assert_eq!(read.name, "shot.png");
        assert_eq!(lh_core::base64::unstandard(&read.data).unwrap(), png_bytes);

        // Directories are refused cleanly.
        let err = super::read_local_file(dir.path()).unwrap_err();
        assert!(err.contains("directory"), "{err}");

        // Remote media probe accepts real PNG and includes notice.
        let (res, note) = super::probe_local_media(png.to_str().unwrap()).expect("media probe");
        assert_eq!(res.unwrap().name, "shot.png");
        assert!(note.unwrap().contains("local path not on remote host"));

        // Plain text file named .png is NOT treated as media by remote probe.
        let fake = dir.path().join("fake.png");
        std::fs::write(&fake, b"not actually a png").unwrap();
        assert!(super::probe_local_media(fake.to_str().unwrap()).is_none());

        // Missing file falls back to plain paste.
        let missing = dir.path().join("missing.png");
        assert!(super::probe_local_media(missing.to_str().unwrap()).is_none());
    }
}
