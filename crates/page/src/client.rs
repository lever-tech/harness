//! The page's client: it greets the owner, makes or opens its session,
//! and from there hands everything to the view.
use lh_front::{
    Line,
    border::Part,
    keys::{Key, Mouse},
    line::Style,
};
use lh_session::protocol::{Down, Up, VERSION};
use lh_view::{
    app::{App, Intent, Occurrence, Origin},
    page::lines::Env,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// The tag of the one session a page makes before it has a view.
const CREATE: u64 = 0;

/// How long a page that never reached the owner waits to try again.
const AGAIN_MS: u64 = 2_000;

/// One row a script paints: the ground it stands on, if any, then its spans,
/// each the name of its role and its text.
type PaintedRow = (Option<&'static str>, Vec<(&'static str, String)>);

/// What the script says: when, on a clock that counts from the page's
/// start and never stands, and what.
#[derive(Deserialize)]
struct Told {
    now_ms: u64,
    what: Happened,
    /// The next is told at once: nothing is shown for this one.
    #[serde(default)]
    more: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Happened {
    /// The page is open: who it is as a client, the session it is to show
    /// if it names one, how many cells it has, and what time it is there.
    Begin(Begun),
    /// A stream to the owner is open, and nothing was said on it yet.
    Stream,
    /// A line the owner said.
    Down(String),
    Key(Key),
    Paste(String),
    Mouse(Mouse),
    Resize {
        width: u16,
        height: u16,
    },
    Focused(bool),
    /// The time the last answer named has come.
    Due,
    /// The stream ended; or, with words, none could be opened.
    Lost(Option<String>),
}

#[derive(Deserialize)]
struct Begun {
    client: String,
    #[serde(default)]
    session: Option<String>,
    /// What the border of the draft says of a session at its right, by the
    /// names the configuration has for the parts. Absent is the profile and
    /// its effort.
    #[serde(default)]
    border: Option<Vec<String>>,
    width: u16,
    height: u16,
    /// The time there, in milliseconds since 1970, when `now_ms` was 0.
    started_unix_ms: u64,
    utc_offset_seconds: i32,
}

/// What the script is to do, and what it is to show.
#[derive(Default, Serialize)]
struct Answer {
    /// Lines for the owner, in this order.
    send: Vec<String>,
    /// Open a stream to the owner, and say `stream` when it is open.
    connect: bool,
    /// The owner is another lh than this page is of: load the page anew.
    reload: bool,
    /// The person left the client. The session goes on.
    quit: bool,
    /// Forget what was typed and not yet said here.
    discard: bool,
    /// What to tell a person who looks elsewhere.
    notify: Vec<String>,
    /// What to put on the clipboard.
    copy: Option<String>,
    /// The session shown, for an address that comes back to it.
    session: String,
    title: String,
    /// One row a line, top to bottom: the name of the role the row stands
    /// on, if any, and a run of spans, a span the name of its role and its
    /// text.
    rows: Vec<PaintedRow>,
    /// Row and column, from 0.
    caret: Option<(u16, u16)>,
    /// When to say `due`, on the clock of `now_ms`.
    due_ms: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Page {
    begun: Option<Begun>,
    app: Option<App>,
    /// Why there is no view, when it is not that the owner has yet to answer.
    fault: Option<String>,
    /// When to ask for a stream again, while there is no view to ask.
    again: Option<u64>,
}

impl Page {
    pub(crate) fn take(&mut self, happened: &str) -> String {
        let mut answer = Answer::default();

        match serde_json::from_str::<Told>(happened) {
            Ok(told) => {
                self.happened(told.what, told.now_ms, &mut answer);

                if !told.more {
                    self.show(told.now_ms, &mut answer);
                }
            }

            Err(error) => {
                answer.rows = vec![row(Style::Fault, &format!("not understood: {error}"))]
            }
        }

        serde_json::to_string(&answer).unwrap_or_default()
    }

    fn happened(&mut self, what: Happened, now_ms: u64, answer: &mut Answer) {
        let occurrence = match what {
            Happened::Begin(begun) => {
                self.begun = Some(begun);
                answer.connect = true;
                return;
            }

            Happened::Stream => return self.greet(answer),

            Happened::Down(line) => match serde_json::from_str(&line) {
                Ok(down) => return self.heard(down, now_ms, answer),

                // A line this lh does not know is one of another lh, whose
                // greeting says so.
                Err(_) => return,
            },

            Happened::Due if self.app.is_none() => {
                answer.connect = self.again.take().is_some();
                return;
            }

            Happened::Lost(why) if self.app.is_none() => {
                self.fault = Some(why.unwrap_or_else(|| "the connection went".into()));
                self.again = Some(now_ms + AGAIN_MS);
                return;
            }

            Happened::Resize { width, height } => {
                if let Some(begun) = &mut self.begun {
                    (begun.width, begun.height) = (width, height);
                }
                Occurrence::Resize { width, height }
            }

            Happened::Key(key) => Occurrence::Key(key),
            Happened::Paste(text) => Occurrence::Paste(text),
            Happened::Mouse(mouse) => Occurrence::Mouse {
                kind: mouse.kind,
                column: mouse.column,
                row: mouse.row,
            },
            Happened::Focused(focused) => Occurrence::Focused(focused),
            Happened::Due => Occurrence::Due,
            Happened::Lost(why) => Occurrence::Lost(why),
        };

        self.occurred(occurrence, now_ms, answer);
    }

    /// The first line on a stream: who this is, and of which lh.
    fn greet(&mut self, answer: &mut Answer) {
        let Some(begun) = &self.begun else {
            return;
        };

        answer.send.push(line(&Up::Hello {
            version: VERSION,
            client: begun.client.clone(),
            attended: true,
            build: String::new(),
        }));
    }

    fn heard(&mut self, down: Down, now_ms: u64, answer: &mut Answer) {
        let named = self.begun.as_ref().and_then(|begun| begun.session.clone());

        match (down, self.app.is_some()) {
            // The page and the owner are one build: another owner has
            // another page to give.
            (Down::Hello { version }, _) if version != VERSION => answer.reload = true,

            (Down::Hello { .. }, true) => self.occurred(Occurrence::Found, now_ms, answer),

            (Down::Hello { .. }, false) => match named {
                Some(session) => self.open(session, now_ms, answer),

                // A session of the owner's default profile, in its home.
                None => answer.send.push(line(&Up::Create {
                    tag: CREATE,
                    profile: String::new(),
                    directory: String::new(),
                    auto: false,
                })),
            },

            (
                Down::Created {
                    tag: CREATE,
                    session,
                },
                false,
            ) => self.open(session, now_ms, answer),

            (Down::Failed { tag: CREATE, error }, false) => self.fault = Some(error),

            (down, true) => self.occurred(Occurrence::Down(down), now_ms, answer),

            (_, false) => {}
        }
    }

    /// A view of `session`, which asks the owner for what it shows.
    fn open(&mut self, session: String, now_ms: u64, answer: &mut Answer) {
        let Some(begun) = &self.begun else {
            return;
        };
        let origin = Origin {
            directory: String::new(),
            auto: false,
            program: String::new(),
            border: begun.border.as_ref().map_or_else(Part::unsaid, |names| {
                names.iter().filter_map(|name| Part::named(name)).collect()
            }),
            started_unix_ms: begun.started_unix_ms,
        };
        let env = Env {
            utc_offset_seconds: begun.utc_offset_seconds,
        };
        let (client, width, height) = (begun.client.clone(), begun.width, begun.height);

        match App::new(session, client, origin, env, width, height) {
            Ok(mut app) => {
                let intents = app.open();

                self.app = Some(app);
                self.fault = None;
                self.act(intents, now_ms, answer);
            }

            Err(fault) => self.fault = Some(format!("{fault:?}")),
        }
    }

    fn occurred(&mut self, occurrence: Occurrence, now_ms: u64, answer: &mut Answer) {
        if let Some(app) = &mut self.app {
            let intents = app.handle(occurrence, now_ms);

            self.act(intents, now_ms, answer);
        }
    }

    /// Does what the view asks, as far as a page does it itself, and
    /// leaves the rest in the answer.
    fn act(&mut self, intents: Vec<Intent>, now_ms: u64, answer: &mut Answer) {
        let Some(app) = &mut self.app else {
            return;
        };
        let mut intents = VecDeque::from(intents);

        while let Some(intent) = intents.pop_front() {
            match intent {
                Intent::Send(up) => answer.send.push(line(&up)),
                Intent::DiscardInput => answer.discard = true,
                Intent::Notify(text) => answer.notify.push(text),
                Intent::Copy(text) => answer.copy = Some(text),
                Intent::Connect => answer.connect = true,
                Intent::Quit => answer.quit = true,

                // The browser has no editor to hand a text to.
                Intent::Edit(_) | Intent::Read(_) => {
                    let none = Err("a page has no editor to open".to_owned());

                    intents.extend(app.handle(Occurrence::Edited(none), now_ms));
                }
            }
        }
    }

    fn show(&mut self, now_ms: u64, answer: &mut Answer) {
        let Some(app) = &mut self.app else {
            let waits = (Style::Muted, "reaching lh");
            let (style, text) = (self.fault.as_deref()).map_or(waits, |why| (Style::Fault, why));

            answer.title = "lh".into();
            answer.rows = vec![row(style, text)];
            answer.due_ms = self.again;
            return;
        };
        let screen = app.screen(now_ms);

        answer.session = app.session().to_owned();
        answer.title = screen.title;
        answer.rows = screen.lines.into_iter().map(spans).collect();
        answer.caret = screen.caret;
        answer.due_ms = app.due(now_ms);
    }
}

/// A message as the line the owner reads.
fn line(up: &Up) -> String {
    serde_json::to_string(up).unwrap_or_default()
}

fn row(style: Style, text: &str) -> PaintedRow {
    spans(Line::new(style, text))
}

/// A line as a script can paint it: the role whose ground the row stands on,
/// and its spans, each role by the name a theme has for it, which is the name
/// of its class in the page.
fn spans(line: Line) -> PaintedRow {
    let named = |(style, text): (Style, String)| (role(style), text);

    (
        line.paper.map(role),
        line.spans.into_iter().map(named).collect(),
    )
}

fn role(style: Style) -> &'static str {
    let named = Style::ROLES.iter().find(|(role, _)| *role == style);

    // The one role no theme names is two of them laid together.
    named.map_or("strong emphasis", |(_, name)| name)
}
