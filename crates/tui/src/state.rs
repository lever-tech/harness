//! Pure UI state: the prompt, `:` commands, and the rows a turn adds to the transcript.
//! Nothing here touches the terminal.
mod ask;
mod transcript;

#[cfg(test)]
use super::line::{Style, safe};
#[cfg(test)]
use super::{input::Key, line::Line};
use super::{
    input::{Code, Input, Mouse},
    line::plural,
    snippet::{self, Found},
};
use lh_core::command::Command;
use lh_core::error::Result;
#[cfg(test)]
use lh_core::error::{Error, Fact};
use lh_core::event::Event;
use lh_core::record::Record;
#[cfg(test)]
use lh_core::{
    conversation::{self, Message, Role},
    record::Outcome,
    usage::Rate,
};
#[cfg(test)]
use lh_engine::tools::Request;
use lh_front::pick::{Item, Kind, Pick};
#[cfg(test)]
use lh_front::width::columns;
use lh_host::clock::Clock;
use std::{
    ops::{Deref, DerefMut},
    path::PathBuf,
    time::{Duration, Instant},
};

/// The profile facts the portable core owns; the host's own sit beside them in
/// [`Host`].
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub(crate) use lh_core::meta::Meta;
use lh_core::policy::Approval;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub(crate) use lh_front::state::{Action, Click, Frame, Pinned, Program, Selection};
#[cfg(test)]
use lh_front::state::{COMPACTING, Call, ModelActivity, duration};

/// Holds what only a host with a terminal knows; a browser keeps only [`Meta`].
#[derive(Clone, Default)]
pub(crate) struct Host {
    /// The `$name` snippet dirs and files, in the order they are searched.
    pub(crate) snippets: Vec<PathBuf>,
    /// The working directory: where `$./` paths start.
    pub(crate) cwd: PathBuf,
    /// `$HOME`, for `$~/` paths; `None` leaves them unset.
    pub(crate) home: Option<PathBuf>,
    /// The UI runs inside tmux, so a notification goes through it.
    pub(crate) tmux: bool,
}

pub(crate) struct State {
    /// The session as any view shows it, shared with every other view of it.
    pub(crate) view: lh_front::View,
    /// The host's own facts, which the core never reads.
    pub(crate) host: Host,
    clock: Clock,
    /// A command's own words on the status line, when they go, and where
    /// they start in it: a line that also holds something else keeps it.
    said: Option<(Instant, usize, String)>,
    #[cfg(test)]
    taken: Option<u64>,
    /// Physical Record requests during explicit paging, never descriptor reads.
    #[cfg(test)]
    replay_payloads: usize,
}

impl Deref for State {
    type Target = lh_front::View;
    fn deref(&self) -> &lh_front::View {
        &self.view
    }
}
impl DerefMut for State {
    fn deref_mut(&mut self) -> &mut lh_front::View {
        &mut self.view
    }
}

/// Wraps each OSC 777 in `raw` for tmux, doubling every escape; the bell that precedes it
/// goes as it is.
fn wrap(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("\x1b]777;") {
        out.push_str(&rest[..start]);
        let body = &rest[start..];
        let end = body.find('\x07').map_or(body.len(), |end| end + 1);
        out.push_str("\x1bPtmux;");
        out.push_str(&body[..end].replace('\x1b', "\x1b\x1b"));
        out.push_str("\x1b\\");
        rest = &body[end..];
    }
    out.push_str(rest);
    out
}
/// A second press within this many milliseconds of the session's clock acts as `twice`.
const TWICE: u64 = 1000;
/// Rows one notch of the wheel moves the transcript.
const WHEEL: usize = 3;
/// How long a command's own words stay on the status line: what a reader
/// needs to see once, never a row the transcript keeps.
const SAID: Duration = Duration::from_secs(4);
use lh_front::state::SPIN;

/// The program names itself from the crate's own constants: its name already holds the title
/// and the version, so neither is written twice.
pub(crate) const PROGRAM: Program = Program {
    name: std::borrow::Cow::Borrowed(lh_host::NAME),
    title: std::borrow::Cow::Borrowed(lh_host::TITLE),
    version: std::borrow::Cow::Borrowed(lh_host::VERSION),
};

impl State {
    pub(crate) fn new(meta: Meta, host: Host, clock: Clock) -> Self {
        let mut view = lh_front::View::new(
            lh_front::Env {
                meta,
                ..Default::default()
            },
            PROGRAM,
            lh_front::Size {
                width: 80,
                height: 24,
            },
        );
        view.capabilities = lh_front::router::Capabilities::TERMINAL;
        Self {
            view,
            host,
            clock,
            said: None,
            #[cfg(test)]
            taken: None,
            #[cfg(test)]
            replay_payloads: 0,
        }
    }
    /// Returns the rows the transcript gained since the last call, as lines: a test's window into
    /// what a turn wrote.
    #[cfg(test)]
    pub(crate) fn take(&mut self) -> Vec<Line> {
        // A fold takes rows back and puts a newly numbered header in their
        // place, so read what is newer than the last row seen, not by index.
        let from = self.taken.map_or(0, |last| {
            self.view
                .core
                .body
                .iter()
                .position(|row| row.id > last)
                .unwrap_or(self.view.core.body.len())
        });
        let rows: Vec<Line> = (self.view.core.body[from..])
            .iter()
            .map(|row| row.line.clone())
            .collect();
        self.taken = self.view.core.body.last().map(|row| row.id).or(self.taken);
        rows
    }
    pub(crate) fn turn_time(&self) -> Option<Duration> {
        self.since.map(|since| self.clock.elapsed(since))
    }
    #[cfg(test)]
    pub(crate) fn rule(&self) -> String {
        self.view
            .core
            .top_rule(self.local.limit(), self.turn_time())
            .text()
    }
    /// Say what a command did on the status line, and drop it soon.
    pub(crate) fn said(&mut self, text: &str) {
        // One command may say several things at once, and a failure already
        // on the line is not the command's to wipe: the line lists them.
        let mine = (self.said.as_ref())
            .filter(|(_, prefix, said)| self.message.get(*prefix..) == Some(said.as_str()))
            .map(|(_, prefix, _)| *prefix);
        let prefix = match mine {
            Some(prefix) => prefix,
            None if self.message.ends_with(text) => return,
            None if self.message.is_empty() => 0,
            None => {
                self.message.push_str("; ");
                self.message.len()
            }
        };
        if !self.message.ends_with(text) {
            if mine.is_some() {
                self.message.push_str("; ");
            }
            self.message.push_str(text);
        }
        let said = self.message[prefix..].to_owned();
        self.said = Some((self.clock.now() + SAID, prefix, said));
    }
    /// Drop the command's words once their time is up and they are still the line's.
    pub(crate) fn expired(&mut self) -> bool {
        let Some((at, prefix, text)) = &self.said else {
            return false;
        };
        if self.clock.now() < *at {
            return false;
        }
        let (prefix, text) = (*prefix, text.clone());
        self.said = None;
        if self.message.get(prefix..) != Some(text.as_str()) {
            return false;
        }
        let rest = if prefix == 0 { 0 } else { prefix - 2 };
        self.message.truncate(rest);
        true
    }
    #[cfg(test)]
    pub(crate) fn phase(&self) -> Option<String> {
        self.view.core.phase(self.turn_time())
    }
    /// Draws the whole frame at this view's width, height and clock, where the core holds the
    /// window and this view holds only the wrap cache.
    pub(crate) fn frame(&mut self, width: usize, height: usize) -> Frame {
        let now = self.clock.moment();
        self.view.tick(now.millis());
        self.view.local.width = width;
        self.view.local.height = height;
        self.view.core.frame(&mut self.view.local, now, &PROGRAM)
    }
    /// The session dropped `count` prompts, and the first of them returns to the prompt, where a
    /// draft moves to prompt history.
    pub(crate) fn rewound(&mut self, count: usize, prompt: String) {
        self.prompt.replace(prompt);
        self.usage.last = None;
        let prompts = plural(count, "prompt");
        self.said(&format!("rewound {prompts}; the model no longer sees them"));
    }
    pub(crate) fn insert(&mut self, start: usize, text: Result<String>) {
        self.message.clear();
        let cursor = self.prompt.cursor;
        if let Err(error) = text.and_then(|text| self.prompt.splice(start, cursor, &text)) {
            self.fail(&error);
        }
    }
    /// Test adapter for the same router used by native input.
    #[cfg(test)]
    pub(crate) fn key(&mut self, key: Key) -> Action {
        let action = self.view.route_key(key, self.clock.moment());
        self.host_action(action)
    }
    fn host_action(&mut self, action: Action) -> Action {
        match action {
            Action::Snippet(start, word, room, _) => self.snippet(start, &word, room),
            other => other,
        }
    }
    fn snippet(&mut self, start: usize, rest: &str, room: usize) -> Action {
        match snippet::complete(rest, &self.host) {
            Ok(None) => {}
            Err(error) => self.fail(&error),
            Ok(Some(Found::Prefix(word))) => {
                let end = self.prompt.cursor;
                if let Err(error) = self.prompt.splice(start, end, &format!("${word}")) {
                    self.fail(&error);
                }
            }
            Ok(Some(Found::One { runs, .. })) => {
                return Action::Snippet(start, rest.to_owned(), room, runs);
            }
            Ok(Some(Found::Many)) => {
                let head = self.prompt.text[..=start].to_owned();
                let names = snippet::matching(rest, &self.host);
                let items = (names.into_iter())
                    .map(|(name, path)| Item {
                        detail: lh_host::error::home(&path),
                        label: name.clone(),
                        value: name,
                        current: false,
                        ..Item::default()
                    })
                    .collect();
                self.view.local.pick = Some(Pick::new(Kind::Snippet, &head, items, rest));
            }
        }
        Action::None
    }

    pub(crate) fn offer(&mut self, name: &str, text: &str, items: Vec<Item>) {
        let head = format!("/{name} ");
        self.prompt.set(format!("{head}{text}"));
        self.view.local.pick = Some(Pick::new(Kind::Argument, &head, items, text));
    }
    /// The open list's rows, the count first, for tests that drive the UI.
    #[cfg(test)]
    pub(crate) fn listed(&self) -> Option<Vec<String>> {
        let rows = self.view.local.pick.as_ref()?.rows(1000, 1000);
        Some(rows.iter().map(Line::text).collect())
    }
    #[cfg(test)]
    pub(crate) fn question(&self) -> Option<&str> {
        self.view
            .local
            .confirm
            .as_ref()
            .map(|confirm| confirm.question.as_str())
    }
    /// Shows the newest records of a session as they first showed, and offers its prompts as
    /// history. Materializes only the captured edit-aware interval, one bounded owner fragment
    /// at a time, through the portable fold a browser uses. `started_ms` times an open turn on
    /// the wall clock its record wrote; without it the turn is timed from this opening.
    pub(crate) fn replay_owner(
        &mut self,
        client: &lh_host::client::Client,
        head: lh_core::Head,
        started_ms: Option<u64>,
    ) -> Result<u64> {
        let (end, open) = (head.end, head.open);
        self.view.now = self.clock.moment();
        let reloaded = self
            .view
            .reseed(head, Some(open), None)
            .and_then(|()| self.drive(client));
        if reloaded.is_err() {
            self.view.seed = None;
        } else if open {
            // A turn this view did not start is timed from the record's own
            // wall clock, which is not this view's clock. The seed times it
            // from this view's opening instead: that resets a running clock.
            self.view.core.since =
                Some(started_ms.map_or(self.view.now, |at| self.clock.moment_of_wall(at)));
        }
        reloaded.map(|()| end)
    }
    /// Answers every owner read the view's replays name, one at a time, with the same bounded
    /// fragments a page host reads.
    pub(crate) fn drive(&mut self, client: &lh_host::client::Client) -> Result<()> {
        self.view.now = self.clock.moment();
        while let Some(read) = self.view.need() {
            #[cfg(test)]
            if matches!(read, lh_core::projection::Read::Record { .. }) && self.view.page.is_some()
            {
                self.replay_payloads += 1;
            }
            match client.read(read) {
                lh_core::projection::Answer::Done(reply) => self.view.give(None, reply)?,
                // The owner's window moved under this read: reseed the window
                // from the head that supersedes it, as a page does. Its
                // replays answer nothing now, so none is left waiting.
                lh_core::projection::Answer::Stale(head) => {
                    let open = head.open;
                    self.view.stale(head, Some(open))?;
                }
                lh_core::projection::Answer::Fatal(error) => {
                    self.view.read_failed(None);
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    /// Pages older, or `newer`, through the owner; false when there is no seam, or when a forward
    /// page found nothing before Latest.
    pub(crate) fn page_owner(
        &mut self,
        client: &lh_host::client::Client,
        newer: bool,
    ) -> Result<bool> {
        if !self.view.page(newer, false)? {
            return Ok(false);
        }
        self.drive(client)?;
        if newer {
            if self.view.forward_end.is_some() {
                return Ok(false);
            }
            // The next frame resolves the OLD visible source anchor after layout.
            self.view.local.scroll = 1;
            self.view.local.wrap_width = 0;
        }
        Ok(true)
    }
    /// Returns the bell and the notification to write before the next frame, once. tmux passes
    /// the notification on only wrapped, with `allow-passthrough on`; the bell goes as it is.
    pub(crate) fn take_notification(&mut self) -> String {
        let raw = self.view.core.take_notification();
        match self.host.tmux {
            false => raw,
            true => wrap(&raw),
        }
    }
    /// How long until the spinner's next step, while a turn shows its time,
    /// or until a command's words go.
    pub(crate) fn step(&self) -> Option<Duration> {
        let spin = self.turn_time().map(|elapsed| {
            SPIN - Duration::from_millis((elapsed.as_millis() % SPIN.as_millis()) as u64)
        });
        let said =
            (self.said.as_ref()).map(|(at, ..)| at.saturating_duration_since(self.clock.now()));
        [spin, said].into_iter().flatten().min()
    }
    /// Returns what the redraw loop watches of a running turn, its whole seconds and the spinner's
    /// step; the screen is redrawn when either changes.
    pub(crate) fn tick(&self) -> Option<(u64, u128)> {
        let elapsed = self.clock.elapsed(self.since?);
        Some((elapsed.as_secs(), elapsed.as_millis() / SPIN.as_millis()))
    }
    /// Switching views drops local presentation only; the authority keeps accepted and queued
    /// input, including its recovery disposition.
    pub(crate) fn select(&mut self) {
        self.view.invalidate_presentation();
        self.view.end_turn();
        let now = self.clock.moment();
        self.view.core.select(&mut self.view.local, now)
    }
    #[cfg(test)]
    pub(crate) fn tail(&self) -> Vec<Line> {
        lh_front::grid::rows(
            &self.view.core.tail(self.clock.moment()),
            self.view.local.limit(),
        )
    }

    /// What a key or a paste does. A waiting question takes it first, and what it does not take
    /// is read as if none waited: the reader can still scroll, close a list, and write the next
    /// prompt.
    pub(crate) fn press(&mut self, input: &Input, now: Instant) -> Action {
        match input {
            Input::Key(key) => {
                let action = self.view.route_key(*key, self.clock.moment_at(now));
                self.host_action(action)
            }
            Input::Paste(text) => {
                self.paste(text.as_deref());
                Action::None
            }
            Input::Mouse(_) => Action::None,
        }
    }
    #[cfg(test)]
    pub(crate) fn answer(&mut self, input: &Input, now: Instant) -> Action {
        let moment = self.clock.moment_at(now);
        match input {
            Input::Key(key) => self.view.route_key(*key, moment),
            _ => Action::None,
        }
    }
    /// A click on transcript row `row`, as the last frame drew it: it opens the file a finished
    /// call wrote, or folds or opens a block of calls. A fold keeps its header where clicked
    /// while the block reshapes.
    pub(crate) fn row_click(&mut self, row: usize) -> Action {
        let Some(id) = self.view.local.row_id(row) else {
            return Action::None;
        };
        let key = self.view.core.fold_key(id);
        let action = self.view.core.row_click(id);
        if action == Action::Relay
            && let Some(key) = key
        {
            self.view.local.hold = Some((key, row));
        }
        action
    }
    pub(crate) fn hit(&self, column: usize, row: usize, height: usize) -> Option<Click> {
        self.pinned(height).hit(column, row, height)
    }
    pub(crate) fn mouse(&mut self, mouse: &Mouse, now: Instant) -> Option<Action> {
        // A drag and a release act on no row: they are the selection's, not a press's, and they
        // leave the status line's message alone.
        match mouse.code {
            Code::WheelUp | Code::WheelDown | Code::Click => self.message.clear(),
            _ => return None,
        }
        match mouse.code {
            Code::WheelUp => {
                self.view.local.back(WHEEL);
                return None;
            }
            Code::WheelDown => {
                self.view.local.forward(WHEEL);
                return None;
            }
            _ => {}
        }
        // A second press on the same cell, soon after the first, takes the list's choice rather
        // than only marking it.
        let mark = self.clock.moment_at(now);
        let twice = self
            .view
            .local
            .clicked
            .take()
            .is_some_and(|(at, column, row)| {
                (column, row) == (mouse.column, mouse.row) && mark.since(at) <= TWICE
            });
        self.view.local.clicked = Some((mark, mouse.column, mouse.row));
        match self.hit(mouse.column, mouse.row, self.view.local.height)? {
            Click::Latest => {
                self.view.local.scroll = 0;
                self.view.core.detached.then_some(Action::Latest)
            }
            Click::Session => Some(Action::Run(Command {
                name: "session",
                arg: None,
            })),
            Click::Child(id) => Some(Action::Run(Command {
                name: "session",
                arg: Some(id),
            })),
            // A hint drawn for an approval that is gone answers nothing.
            Click::Answer(_, Some(id))
                if self.view.core.asking.front().map(|ask| ask.question.id) != Some(id) =>
            {
                None
            }
            Click::Answer(yes, _) => {
                let ask = self.view.core.asking.front()?;
                let (run, id) = (ask.question.run, ask.question.id);
                let choice = if yes {
                    Approval::AllowOnce
                } else {
                    Approval::Deny
                };
                Some(
                    self.view
                        .route_answer(run, id, choice, self.clock.moment_at(now)),
                )
            }
            Click::Jump(start) => {
                self.prompt.leap(start);
                self.view.core.refilter(&mut self.view.local);
                None
            }
            Click::Cancel => (self.activity.is_some()).then_some(Action::Cancel),
            Click::Pick(index) => {
                self.view.local.pick.as_mut()?.choose(index);
                twice.then(|| {
                    let action = self.view.route_take(true);
                    self.host_action(action)
                })
            }
        }
    }
    pub(crate) fn pinned(&self, height: usize) -> Pinned {
        self.view.core.pinned(
            &self.view.local,
            self.clock.moment(),
            self.turn_time(),
            height,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lh_core::record::Attempt;
    use lh_core::tool::ShellCall;
    use lh_core::{
        command::{entries, parse, usages},
        conversation::{Call as ToolCall, ToolResult},
        keys::Bindings,
        usage::{Speed, Usage},
    };
    use lh_front::line::{Origin, Row, RowKind};
    use lh_front::prompt::INPUT_LIMIT;
    use lh_front::state::{Core, Local};
    use std::collections::BTreeMap;
    /// The rule an approval in these tests names.
    const WHY: &str = "no shell rule matches: ask";
    const EXITED: conversation::Status = conversation::Status::Exited;

    fn state() -> State {
        let meta = Meta {
            head: "fast".into(),
            shell: "bash -c".into(),
            cost: true,
            ..Meta::default()
        };
        State::new(meta, Host::default(), Clock::test(None))
    }
    fn wide(width: usize) -> State {
        let mut ui = state();
        ui.local.width = width;
        ui
    }
    fn stream(ui: &mut State, content: &str) {
        let content = content.into();
        ui.update(Event::Text { content });
    }
    fn took(ui: &mut State) -> Vec<String> {
        texts(&ui.take())
    }
    fn pins(ui: &State, height: usize) -> Vec<String> {
        texts(&ui.pinned(height).rows)
    }
    fn pin(ui: &State, height: usize) -> (Vec<Line>, usize, usize) {
        let pinned = ui.pinned(height);
        (pinned.rows, pinned.row, pinned.column)
    }
    fn has(rows: &[String], row: &str) -> bool {
        rows.iter().any(|it| it == row)
    }
    /// A line's spans, each as `Style:text`, joined by `|`.
    fn spans(line: &Line) -> String {
        let spans = (line.0.iter()).map(|(s, text)| format!("{s:?}:{text}"));
        spans.collect::<Vec<_>>().join("|")
    }
    fn quiet(line: &Line) -> bool {
        quiet_in(line, Style::Secondary)
    }
    fn quiet_in(line: &Line, style: Style) -> bool {
        line.0.iter().all(|(it, _)| *it == style)
    }
    fn think(ui: &mut State, content: &str, elapsed_ms: u64) {
        let content = content.into();
        ui.update(Event::Reasoning {
            content,
            elapsed_ms,
        });
    }
    fn saved(artifact: &str) -> ToolResult {
        let mut result = exited(Some(0), None);
        result.artifact = Some(artifact.into());
        result
    }
    fn child(id: &str, busy: bool) -> lh_front::state::Child {
        let name = id.rsplit('/').next().unwrap_or(id).into();
        let activity = busy.then_some("generating");
        lh_front::state::Child {
            id: id.into(),
            name,
            busy,
            activity,
            since: None,
        }
    }
    fn press(state: &mut State, keys: &str) -> Action {
        let mut last = Action::None;
        for ch in keys.chars() {
            let code = match ch {
                '\r' => Code::Enter,
                '\x1b' => Code::Esc,
                '\t' => Code::Tab,
                '\x08' => Code::Backspace,
                ch => Code::Char(ch),
            };
            last = state.key(Key::new(code));
        }
        last
    }
    fn control(state: &mut State, ch: char) -> Action {
        state.key(Key::parse(&format!("ctrl+{ch}")).unwrap())
    }
    fn input(code: Code) -> Input {
        Input::Key(Key::new(code))
    }
    fn alt(code: Code) -> Key {
        Key::new(code).with(3)
    }
    fn bindings(keys: &[(&str, &[&str])]) -> Bindings {
        let map = keys.iter().map(|(key, actions)| {
            (
                key.to_string(),
                actions.iter().map(|a| a.to_string()).collect(),
            )
        });
        Bindings::parse(&map.collect::<BTreeMap<_, _>>()).unwrap()
    }
    /// A real native layout must capture the question before a flush receipt.
    fn present(ui: &mut State, width: usize, height: usize) {
        ui.frame(width, height);
        let presentation = ui.view.presentation();
        assert!(
            presentation.is_some(),
            "the question survived the native layout"
        );
        ui.view.presented(presentation);
    }
    fn click_row(ui: &mut State, width: usize, text: &str, nth: usize) -> Action {
        let frame = ui.frame(width, 30);
        let row = (frame.rows.iter().enumerate())
            .find(|(_, line)| line.text().starts_with(text))
            .map(|(row, _)| row)
            .unwrap_or_else(|| panic!("no row starts with {text:?}"));
        ui.row_click(row + nth)
    }
    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }
    fn words(argv: &[&str]) -> lh_core::argv::Argv {
        let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
        argv.try_into().unwrap()
    }
    fn text(role: Role, text: &str) -> Message {
        Message::text(role, text.into())
    }
    /// A value read from this JSON.
    macro_rules! de {
        ($($json:tt)+) => { serde_json::from_value(serde_json::json!($($json)+)).unwrap() };
    }
    fn msg(message: Message) -> Record {
        let input = None;
        Record::Message { input, message }
    }
    pub(crate) fn rec(role: Role, content: &str) -> Record {
        msg(text(role, content))
    }
    fn begun(at_ms: u64) -> Record {
        let inputs = Vec::new();
        Record::Started { inputs, at_ms }
    }
    fn turn(user: &str, assistant: &str) -> Vec<Record> {
        let (user, assistant) = (rec(Role::User, user), rec(Role::Assistant, assistant));
        let done = Record::done(&Ok(Outcome::Completed), 1500);
        vec![begun(0), user, assistant, done]
    }
    fn usage(prompt_tokens: u64, completion_tokens: u64) -> Usage {
        de!({"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens})
    }
    fn exited(exit_code: Option<i32>, elapsed_ms: Option<u64>) -> ToolResult {
        let mut result = ToolResult::new(EXITED);
        (result.exit_code, result.elapsed_ms) = (exit_code, elapsed_ms);
        result
    }
    fn tool(id: &str, result: ToolResult, content: &str) -> Message {
        Message::tool(id.into(), result, content.into())
    }
    fn calls(calls: &[(&str, &str)]) -> Message {
        let mut reply = text(Role::Assistant, "");
        for (id, command) in calls {
            let arguments = serde_json::json!({ "command": command }).to_string();
            let call = ToolCall::shell((*id).into(), arguments);
            reply.tool_calls.push(call);
        }
        reply
    }
    fn call(ui: &State, id: &str, tool: &'static str, command: &str, out: Option<&str>) -> Call {
        Call {
            id: id.into(),
            command: command.into(),
            load: None,
            store: out.map(Into::into),
            view: false,
            tool,
            since: ui.clock.moment(),
            why: None,
        }
    }
    fn say(ui: &mut State, message: Message) {
        ui.update(Event::Record(msg(message)));
    }
    fn begin(ui: &mut State) {
        ui.update(Event::Record(begun(0)));
    }
    fn requested(ui: &mut State) {
        begin(ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
    }
    fn working(ui: &mut State) {
        ui.activity = Some("working");
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
    }
    fn attempt(ui: &mut State, attempt: Attempt) {
        let mut record = attempt;
        (record.attempt, record.http_status) = (1, 200);
        record.body_sha256 = "0123456789abcdef".into();
        ui.update(Event::Record(Record::Attempt(record)));
    }
    fn tried(change: impl FnOnce(&mut Attempt)) -> Attempt {
        let mut attempt = Attempt::default();
        change(&mut attempt);
        attempt
    }
    fn finish(ui: &mut State, result: Result<Outcome>, ms: u64) {
        ui.update(Event::Record(Record::done(&result, ms)));
        ui.finished(&result);
    }
    fn status(ui: &State, width: usize) -> String {
        ui.view.core.status(width, ui.local.pick.is_some()).text()
    }
    /// `records` seeded as an owner's whole log, through the begin, display and end a host
    /// drives.
    pub(crate) fn seed_log(
        core: &mut Core,
        local: &mut Local,
        records: &[Record],
        now: lh_core::time::Moment,
        followed: Option<lh_core::time::Moment>,
    ) {
        let count = records.len() as u64;
        let head = lh_core::Head {
            records: count,
            total_records: count,
            ..Default::default()
        };
        core.seed_begin(local, &head, &PROGRAM);
        for (index, record) in records.iter().enumerate() {
            if let Some(record) = lh_core::wire::Recorded::from_record(record) {
                core.seed_display(record, &head, index as u64, Default::default(), now);
            }
        }
        core.seed_end(&head, followed);
    }
    /// The rows `records` build on a canvas with `core`'s budget.
    pub(crate) fn folded(core: &Core, records: &[Record]) -> Core {
        let mut canvas = Core::new(core.meta.clone(), core.budget());
        let now = lh_core::time::Moment::default();
        seed_log(&mut canvas, &mut Local::default(), records, now, None);
        canvas
    }
    fn replay(ui: &mut State, messages: &[Message]) {
        let records: Vec<_> = messages.iter().cloned().map(msg).collect();
        let now = ui.clock.moment();
        seed_log(&mut ui.view.core, &mut ui.view.local, &records, now, None);
    }

    fn grid_frame(frame: Frame) -> lh_front::grid::Frame<'static> {
        let (width, height) = (frame.size.width, frame.size.height);
        let size = lh_front::grid::Size { width, height };
        lh_front::grid::Frame::from_lines(size, frame.rows, frame.cursor)
    }

    pub(crate) fn started(path: &std::path::Path, argv: &[&str]) -> lh_host::session::Session {
        let mut log = lh_host::session::Session::open(path).unwrap().0;
        let header = de!({"shell": argv, "created_ms": 0});
        let frame = de!({"endpoint": "http://127.0.0.1:1/model", "wire": "chat_completions",
            "model": "fixture", "effort": null, "max_tokens": null, "tools": [],
            "instructions": "fixture instructions\n", "extra_body": null, "cache_ttl": null});
        log.start(header, frame).unwrap();
        log
    }
    /// A private, validated owner, without configuration or provider execution.
    fn with_owner(records: Vec<Record>, test: impl FnOnce(&lh_host::client::Client)) {
        let root = lh_testkit::tempdir();
        let sessions = root.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let path = sessions.join("abcd1234");
        let mut log = started(&path, &["bash", "-c"]);
        for record in records {
            log.append(record).unwrap();
        }
        drop(log);
        lh_runtime::testing(root.path(), || {
            let clock = Clock::test(None);
            let inspection =
                lh_host::client::inspect(&path, &sessions, clock, lh_runtime::START).unwrap();
            test(inspection.client());
        });
    }

    /// Both adapters materialize the same captured descriptor and source ranks.
    fn seeded(
        client: &lh_host::client::Client,
        head: lh_core::Head,
        window: Option<usize>,
    ) -> (State, lh_front::View) {
        let meta = Meta {
            head: "fast".into(),
            shell: "bash -c".into(),
            id: "abcd1234".into(),
            ..Meta::default()
        };
        let mut native = State::new(meta.clone(), Host::default(), Clock::test(None));
        (native.local.width, native.local.height) = (30, 12);
        native.core.window = window.unwrap_or(0);
        assert_eq!(
            native.replay_owner(client, head.clone(), None).unwrap(),
            head.end
        );
        let env = lh_front::Env {
            meta,
            window,
            settings: Default::default(),
        };
        let (width, height) = (30, 12);
        let size = lh_front::Size { width, height };
        let mut view = lh_front::View::new(env, PROGRAM, size);
        view.tick(0);
        view.apply(lh_core::AuthorityEvent::Snapshot(
            de!({"incarnation": "inc", "run": null,
            "seen": head.end, "busy": false, "cursor": {"log": head.end, "live": 0}, "head": head}),
        ));
        for index in head.first..head.records {
            let mut offset = Some(0);
            while let Some(at) = offset {
                let fragment = client
                    .display_fragment(head.revision, index, at)
                    .settled()
                    .unwrap();
                offset = fragment.next;
                view.apply(lh_core::AuthorityEvent::Projection { fragment });
            }
        }
        assert_eq!(
            grid_frame(native.frame(30, 12)),
            view.frame(),
            "the captured seed must draw identically before following"
        );
        (native, view)
    }

    /// A page host answers each read its window asks; the number of Record payloads it moved.
    fn portable_page(
        view: &mut lh_front::View,
        client: &lh_host::client::Client,
        newer: bool,
    ) -> usize {
        let mut out = view.dispatch(lh_front::Msg::Page { newer });
        let mut payloads = 0;
        while let Some((serial, read)) = out.into_iter().find_map(|cmd| match cmd {
            lh_front::Cmd::Read { serial, read } => Some((serial, read)),
            _ => None,
        }) {
            payloads += usize::from(matches!(read, lh_core::projection::Read::Record { .. }));
            let reply = client.read(read).settled().unwrap();
            out = view.dispatch(lh_front::Msg::Read { serial, reply });
        }
        payloads
    }
    #[test]
    fn canonical_native_and_portable_pages_keep_literal_markdown_without_repeat_record_reads() {
        let text = "首 **太**\n[文](u)\n标题\n===\n| 甲 | 乙 |\n|---|---|\n| 中 | 😀 |\n```rs\n原 **样**\n\n```\n尾\n".repeat(2000);
        with_owner(turn("question", &text), |client| {
            let head = client.seed().settled().unwrap().head;
            let (mut native, mut portable) = seeded(client, head.clone(), Some(1536));
            for prompt in [&mut native.prompt, &mut portable.core.prompt] {
                prompt.set("draft é中".into());
                prompt.cursor = 8;
            }
            assert!(native.page_owner(client, false).unwrap());
            let payloads = portable_page(&mut portable, client, false);
            assert!(payloads > 1);
            assert_eq!(native.replay_payloads, payloads);
            let mut initial = native.replay_payloads;
            for (leg, newer) in [false, true, false, true].into_iter().enumerate() {
                if leg == 1 {
                    // Exercise a cold forward index as well as an older-built
                    // index moved through both directions.
                    native.core.release_text_replay();
                    portable.core.release_text_replay();
                }
                let origin = |ui: &State| {
                    let origin = [ui.core.origin(), ui.core.newer_origin()][usize::from(newer)];
                    origin.unwrap().position()
                };
                for step in 0..8 {
                    let seam = origin(&native);
                    assert!(native.page_owner(client, newer).unwrap());
                    let payloads = portable_page(&mut portable, client, newer);
                    if leg == 1 && step == 0 {
                        assert!(payloads > 1, "one cold forward source decode");
                        assert_eq!(native.replay_payloads - initial, payloads);
                        initial = native.replay_payloads;
                    } else {
                        assert_eq!(payloads, 0, "Head-only portable page");
                        let read = native.replay_payloads;
                        assert_eq!(read, initial, "no native Record payloads after validation");
                    }
                    let current = origin(&native);
                    assert!(current != seam && (current > seam) == newer);
                    let (a, b) = (&native.core, &portable.core);
                    assert_eq!(a.origin(), b.origin());
                    assert_eq!(a.newer_origin(), b.newer_origin());
                    assert_eq!(a.body_bytes, b.body_bytes);
                    assert!(a.body_bytes <= 1536);
                    assert!(a.row_metadata_bytes() <= 4 * 1024 * 1024);
                    let draft = (&*native.prompt.text, native.prompt.cursor);
                    assert_eq!(draft, ("draft é中", 8));
                    assert_eq!(a.window().len(), b.window().len());
                    for (a, b) in a.window().iter().zip(b.window()) {
                        assert_eq!((&a.kind, &a.line, &a.links), (&b.kind, &b.line, &b.links));
                        assert_eq!((a.origin, a.part), (b.origin, b.part));
                        let Some(at) = a.origin else { continue };
                        let cells = |kind: &RowKind| match kind {
                            RowKind::Table { header, cells } => {
                                let texts = cells.iter().map(|cell| cell.line.text());
                                format!("{header} {}", texts.collect::<Vec<_>>().join("|"))
                            }
                            _ => panic!("literal table"),
                        };
                        let kind = (&a.kind, &*a.text());
                        match at.row % 10 {
                            0 => assert_eq!(a.text(), "首 太"),
                            1 => assert_eq!((&*a.text(), &*a.links[0].href), ("文 (u)", "u")),
                            2 => assert_eq!(kind, (&RowKind::Heading { level: 1 }, "标题")),
                            3 => assert_eq!(cells(&a.kind), "true 甲|乙"),
                            4 => assert_eq!(cells(&a.kind), "false 中|😀"),
                            5 => assert_eq!(a.text(), "```rs"),
                            6 => assert_eq!(kind, (&RowKind::FenceBody, "原 **样**")),
                            7 => assert_eq!(kind, (&RowKind::FenceBody, "")),
                            8 => assert_eq!(a.kind, RowKind::FenceClose),
                            9 => assert_eq!(a.text(), "尾"),
                            _ => unreachable!(),
                        }
                    }
                }
            }
            assert_eq!(
                native.replay_owner(client, head.clone(), None).unwrap(),
                head.end
            );
            assert!(
                !native.core.detached,
                "explicit Latest is a real replacement seed"
            );
            let draft = (&*native.prompt.text, native.prompt.cursor);
            assert_eq!(draft, ("draft é中", 8));
        });
    }

    #[test]
    fn cached_row_zero_and_preceding_user_import_keep_the_literal_single_blank() {
        let reply = format!("first\n{}", "continuation\n".repeat(512));
        with_owner(turn("U", &reply), |client| {
            let head = client.seed().settled().unwrap().head;
            let source = |index| {
                client
                    .display_fragment(head.revision, index, 0)
                    .settled()
                    .unwrap()
                    .source
            };
            let (user_source, source) = (source(1), source(2));
            let (mut native, mut portable) = seeded(client, head, Some(1536));
            assert!(native.core.origin().unwrap().row > 0);
            assert!(native.page_owner(client, false).unwrap());
            let initial = portable_page(&mut portable, client, false);
            assert!(initial > 0, "one cold context replay builds the cache");
            assert_eq!(native.replay_payloads, initial);
            let origin = |index, row| Origin {
                index,
                row,
                part: 0,
                source: [user_source, source][index as usize - 1],
            };
            while native.core.origin() != Some(origin(2, 0)) {
                let seam = native.core.origin().unwrap();
                assert_eq!(seam.index, 2);
                assert!(native.page_owner(client, false).unwrap());
                let payloads = portable_page(&mut portable, client, false);
                assert_eq!(payloads, 0, "Head-only through row zero");
                assert_eq!(native.replay_payloads, initial);
                assert!(native.core.origin().unwrap().position() < seam.position());
                assert_eq!(native.core.origin(), portable.core.origin());
            }
            let blanks = |rows: &[Row]| rows.iter().filter(|row| row.origin.is_none()).count();
            for core in [&native.view.core, &portable.core] {
                assert_eq!(core.origin(), Some(origin(2, 0)));
                let first = &core.window()[0];
                assert_eq!((first.origin, &*first.text()), (None, ""));
                assert_eq!(blanks(core.window()), 1);
            }
            assert!(native.page_owner(client, false).unwrap());
            let payloads = portable_page(&mut portable, client, false);
            assert!(
                payloads > 0,
                "import the preceding user through ordinary context replay"
            );
            assert_eq!(native.replay_payloads - initial, payloads);
            let part = |row: &Row| (row.part.start, row.part.end, row.part.total);
            for core in [&native.view.core, &portable.core] {
                let rows = core.window();
                let first: Vec<_> = rows.iter().take(3).map(|row| row.text()).collect();
                assert_eq!(first, ["U", "", "first"]);
                assert_eq!(rows[0].kind, RowKind::User);
                let user = (rows[0].origin, part(&rows[0]));
                assert_eq!((user, blanks(rows)), ((Some(origin(1, 0)), (0, 1, 1)), 1));
                assert_eq!((rows[1].origin, &rows[1].kind), (None, &RowKind::Paragraph));
                assert_eq!(part(&rows[1]), (0, 0, 0));
                for (ordinal, row) in rows.iter().skip(2).enumerate() {
                    let literal = ["continuation", "first"][usize::from(ordinal == 0)];
                    assert_eq!(row.text(), literal);
                    assert_eq!(row.origin, Some(origin(2, ordinal as u64)));
                    let len = literal.len() as u64;
                    assert_eq!(part(row), (0, len, len));
                }
                assert!(core.body_bytes <= 1536);
                assert!(core.row_metadata_bytes() <= 4 * 1024 * 1024);
            }
        });
    }

    /// Feeds the real append end through each adapter's canonical follow path.
    fn follow_views(
        client: &lh_host::client::Client,
        native: &mut State,
        view: &mut lh_front::View,
        record: Record,
    ) {
        let at = client.fixture(vec![record.clone()]).unwrap().end;
        let recorded = lh_core::Recorded::from_record(&record).unwrap();
        native.followed(Event::Record(record), at);
        let record = recorded;
        view.apply(lh_core::AuthorityEvent::Recorded { at, record });
    }
    fn holds(ui: &State, text: &str) -> bool {
        ui.core.body.iter().any(|row| row.text() == text)
    }

    #[test]
    fn a_view_seeded_with_a_snapshot_head_draws_what_a_terminal_replay_does() {
        let turn = |n: usize| turn(&format!("question {n}"), &format!("answer {n} 世界"));
        let exchange = |prompt, completion| -> Attempt {
            de!({"attempt": 1, "http_status": 200, "bytes": 0, "ms": 0,
                "body_sha256": "0123456789abcdef", "usage": usage(prompt, completion)})
        };
        // Real records outside the display interval supply lifetime totals.
        let done = Record::done(&Ok(Outcome::Completed), 1500);
        let mut records = vec![begun(0), Record::Attempt(exchange(1_200, 30)), done];
        records.extend((0..4).map(|at_ms| {
            let (phase, exchange) = (lh_core::warming::Phase::Idle, exchange(100, 1));
            Record::Warm(de!({"at_ms": at_ms, "phase": phase, "source": 0, "exchange": exchange}))
        }));
        // The first user is the owner's next safe semantic checkpoint.
        let recorded = records.iter().filter_map(lh_core::Recorded::from_record);
        let first = recorded.count() as u64 + 1;
        records.extend((0..3).flat_map(turn));
        with_owner(records, |client| {
            let captured = client.seed().settled().unwrap().head;
            let head = client.after(captured.revision, first).settled().unwrap();
            assert_eq!(head.first, first);
            assert!(head.first > 0, "the seed omits a real prefix");
            assert_eq!(head.records, captured.records);
            assert_eq!(head.total_records, captured.total_records);
            assert_eq!((head.usage.prompt, head.usage.completion), (1_200, 30));
            assert_eq!((head.warming.prompt, head.warming.completion), (400, 4));
            assert_eq!(head.warm_requests, 4);
            let (mut native, mut view) = seeded(client, head, None);
            for record in turn(3) {
                follow_views(client, &mut native, &mut view, record);
            }
            let (a, b) = (&native.core, &view.core);
            assert_eq!(b.usage, a.usage);
            assert_eq!(b.warming_usage, a.warming_usage);
            assert_eq!(b.warm_requests, a.warm_requests);
            assert_eq!((a.usage.prompt, a.usage.completion), (1_200, 30));
            let warming = &a.warming_usage;
            assert_eq!((warming.prompt, warming.completion), (400, 4));
            assert_eq!((a.warm_requests, b.body.len()), (4, a.body.len()));
            assert!(holds(&native, "answer 3 世界"));
            assert_eq!(
                grid_frame(native.frame(30, 12)),
                view.frame(),
                "the seeded view and the replay must draw identical rows and status"
            );
        });
    }

    #[test]
    fn a_click_after_another_view_rewinds_reseeds_and_opens_the_block() {
        let reply = calls(&[("one", "printf hi")]);
        let mut result = exited(Some(0), Some(10));
        (result.artifact, result.output_bytes) = (Some(lh_core::conversation::artifact(0)), 2);
        let tool = Message::tool("one".into(), result, "ok".into());
        let records = vec![
            begun(0),
            rec(Role::User, "go"),
            msg(reply),
            Record::Policy(lh_core::record::PolicyRecord {
                tool_call_id: "one".into(),
                command: Some("printf hi".into()),
                mcp: None,
                agent: None,
                decision: Some(lh_core::policy::Action::Allow),
                rule: None,
                why: None,
                approval: None,
            }),
            msg(tool),
            rec(Role::Assistant, "done"),
            Record::done(&Ok(Outcome::Completed), 1500),
        ];
        with_owner(records, |client| {
            let head = client.seed().settled().unwrap().head;
            let (mut native, _page) = seeded(client, head, None);
            assert_eq!(click_row(&mut native, 30, " ▸ 1 call", 0), Action::Relay);
            native.view.relay().unwrap();
            // Another view rewound the log: keeping every message still
            // replaces the display a click names, because its order moves.
            let kept = (0..5).map(lh_core::record::Entry::Keep).collect();
            let edit = Record::Edit {
                frame: None,
                messages: kept,
            };
            client.fixture(vec![edit]).unwrap();
            native.drive(client).unwrap();
            assert_eq!(native.core.message, "the log changed; shown again");
            // The rows the click named are the first click's, so the block
            // still opens: the second click reads the window the head named.
            assert_eq!(click_row(&mut native, 30, " ▸ 1 call", 0), Action::Relay);
            native.view.relay().unwrap();
            native.drive(client).unwrap();
            assert!(
                native
                    .view
                    .core
                    .body
                    .iter()
                    .any(|row| row.text().starts_with(" ▾ 1 call")),
                "the block opens"
            );
            assert!(
                !native.core.message.contains("Projection"),
                "{}",
                native.core.message
            );
        });
    }

    #[test]
    fn a_followed_turn_names_the_process_that_can_stop_it() {
        let mut ui = state();
        ui.following = true;
        ui.cancel_refused();
        let note = "another lh process runs this turn; this view cannot stop it";
        assert!(has(&took(&mut ui), note));
        let mut ui = state();
        ui.cancel_refused();
        assert!(ui.take().is_empty());
    }

    #[test]
    fn esc_twice_cancels_a_turn_then_twice_clears_the_prompt() {
        let mut ui = state();
        press(&mut ui, "draft");
        ui.activity = Some("working");
        // One press does nothing; the second, soon after, cancels the turn.
        assert_eq!(
            hits(&mut ui, "esc esc"),
            "None:draft:5 Cancel:draft:5",
            "the text stays with the turn"
        );
        ui.activity = None;
        // A press that acted leaves nothing armed: the next pair starts over.
        let twice = "None:draft:5 None::0";
        assert_eq!(hits(&mut ui, "esc esc"), twice);
        // On an idle prompt, twice clears it and a single press keeps it.
        let mut ui = state();
        press(&mut ui, "draft");
        assert_eq!(hits(&mut ui, "esc esc"), twice);
        // A second Esc too late, or after another key, does not act.
        press(&mut ui, "draft\x1b");
        ui.clock.advance(Duration::from_secs(2));
        assert_eq!(
            hits(&mut ui, "esc esc"),
            twice,
            "too late to count as twice"
        );
        press(&mut ui, "x\x1b");
        assert_eq!(ui.prompt.text, "x", "typing in between disarms it");
    }

    #[test]
    fn no_op_esc_and_a_paste_between_presses_keep_the_armed_state_honest() {
        for busy in [false, true] {
            // A no-op Esc after closing commands keeps the list closed.
            let mut ui = state();
            press(&mut ui, "/r");
            assert!(!listed_closed(&ui));
            ui.activity = busy.then_some("working");
            assert_eq!(hits(&mut ui, "esc"), "None:/r:2");
            assert!(listed_closed(&ui));
            assert_eq!(hits(&mut ui, "esc"), "None:/r:2");
            assert!(listed_closed(&ui), "a no-op must not reopen commands");
            let third = if busy { "Cancel:/r:2" } else { "None::0" };
            assert_eq!(hits(&mut ui, "esc"), third);
            // A paste between Esc presses disarms cancel and clear.
            let mut ui = state();
            press(&mut ui, "draft");
            ui.activity = busy.then_some("working");
            assert_eq!(hits(&mut ui, "esc"), "None:draft:5");
            ui.paste(Some(" pasted\nsecond line"));
            let pasted = "draft pasted\nsecond line";
            let third = ["None::0".to_owned(), format!("Cancel:{pasted}:24")];
            assert_eq!(
                hits(&mut ui, "esc esc"),
                format!("None:{pasted}:24 {}", third[usize::from(busy)])
            );
        }
    }

    #[test]
    fn bindings_act_twice_only_on_no_ops_and_fall_through_when_they_fail() {
        let bound = |keys: &[(&str, &[&str])], text: &str| {
            let mut ui = state();
            ui.keys = bindings(keys);
            ui.prompt.set(text.into());
            ui
        };
        // Twice bindings do not arm when the fallback edits or moves.
        let open: &[&str] = &["twice:editor.open"];
        let mut ui = bound(&[("right", open), ("backspace", open)], "ab");
        ui.prompt.cursor = 0;
        assert_eq!(hits(&mut ui, "right right"), "None:ab:1 None:ab:2");
        assert_eq!(hits(&mut ui, "right"), "None:ab:2", "first no-op arms");
        let edited = hits(&mut ui, "right backspace backspace");
        assert_eq!(edited, "Edit:ab:2 None:a:1 None::0");
        // Recalling same-length prompts does not arm a twice binding.
        let mut ui = bound(&[("up", open)], "c");
        ui.prompt.remember("a");
        ui.prompt.remember("b");
        assert_eq!(hits(&mut ui, "up up"), "None:b:1 None:a:1");
        // Editing keys can be rebound without changing unbound editing.
        let mut ui = bound(&[("shift+enter", &["editor.open"])], "");
        assert_eq!(hits(&mut ui, "shift+enter alt+enter"), "Edit::0 None:\n:1");
        // A configured key runs its actions and an unbound one types nothing.
        let mut ui = bound(&[("ctrl+e", &["editor.open"]), ("ctrl+g", &[])], "");
        assert_eq!(hits(&mut ui, "ctrl+e ctrl+g"), "Edit::0 None::0");
        // An action whose condition fails falls through to editing: quit
        // needs an empty prompt; with text, Up is the prompt's own key.
        let mut ui = bound(&[("up", &["app.quit"])], "a\nb");
        assert_eq!(hits(&mut ui, "up"), "None:a\nb:1");
        ui.prompt.set(String::new());
        assert_eq!(hits(&mut ui, "up"), "Quit::0");
    }
    /// Each key these specs name, pressed in turn: what it did, and the prompt's text and cursor
    /// after it.
    fn hits(ui: &mut State, keys: &str) -> String {
        let hit = |ui: &mut State, key| {
            let action = ui.key(Key::parse(key).unwrap());
            format!("{action:?}:{}:{}", ui.prompt.text, ui.prompt.cursor)
        };
        let hits: Vec<_> = keys.split(' ').map(|key| hit(ui, key)).collect();
        hits.join(" ")
    }

    #[test]
    fn keys_edit_send_and_recall() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "hello\r"), Action::Send("hello".into()));
        assert_eq!(press(&mut ui, "   \r"), Action::None);
        ui.prompt.set(String::new());
        assert_eq!(hits(&mut ui, "up down"), "None:hello:5 None::0");
        // A newline, then Up moves within the prompt before reaching history.
        // Outside the kitty protocol, Alt-Enter and Ctrl-J are the newline.
        press(&mut ui, "ab");
        ui.key(Key::parse("shift+enter").unwrap());
        press(&mut ui, "c");
        assert_eq!(
            hits(&mut ui, "alt+enter ctrl+j"),
            "None:ab\nc\n:5 None:ab\nc\n\n:6"
        );
        press(&mut ui, "\x08\x08");
        let typed = "None:ab\nc:1 None:ab\nc:1 None:b\nc:0 None:b\nc:0";
        assert_eq!(
            hits(&mut ui, "up alt+x backspace backspace"),
            typed,
            "alt keys type nothing"
        );
        ui.prompt.set("one two.three  ".into());
        assert_eq!(hits(&mut ui, "ctrl+w ctrl+u"), "None:one :4 None::0");
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'g'), Action::Edit);
        ui.edited("from editor\n".into());
        assert_eq!(ui.prompt.text, "from editor");
        ui.activity = Some("working");
        // A prompt sent now is queued by the UI, not refused.
        assert_eq!(press(&mut ui, "\r"), Action::Send("from editor".into()));
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
        press(&mut ui, "draft");
        assert_eq!(
            hits(&mut ui, "ctrl+c ctrl+c ctrl+d"),
            "None::0 Quit::0 Quit::0"
        );
        // Ctrl-C clears the prompt and Up brings it back; Ctrl-Z is no key
        // of the prompt's.
        let mut ui = state();
        press(&mut ui, "one two");
        assert_eq!(
            hits(&mut ui, "ctrl+c up ctrl+z"),
            "None::0 None:one two:7 None:one two:7"
        );
    }

    #[test]
    fn native_input_moves_across_wrapped_prompt_rows_without_recalling_history() {
        let mut ui = wide(3);
        ui.prompt.remember("older");
        ui.prompt.set("abcdef".into());
        ui.prompt.cursor = 5;
        let now = ui.clock.now();
        let arrow = |ui: &mut State, code| ui.press(&input(code), now);
        let at = |ui: &State| (ui.prompt.cursor, ui.prompt.measure(ui.local.limit()));
        assert_eq!(arrow(&mut ui, Code::Up), Action::None);
        assert_eq!((&*ui.prompt.text, at(&ui)), ("abcdef", (2, (0, 2, 2))));
        assert_eq!(arrow(&mut ui, Code::Down), Action::None);
        assert_eq!(ui.prompt.cursor, 5);
        ui.prompt.set("a\n\nbc".into());
        ui.prompt.cursor = 4;
        arrow(&mut ui, Code::Up);
        assert_eq!(
            at(&ui),
            (2, (1, 0, 3)),
            "the empty rendered row keeps its caret"
        );
        // A large prompt counts its rows, and arrows stay bounded in it.
        ui.prompt.set("\n".repeat(262_144));
        assert_eq!(ui.prompt.measure(ui.local.limit()), (262_144, 0, 262_145));
        assert_eq!(ui.key(alt(Code::Up)), Action::None);
        let (rows, row, column, above, total) = ui.core.prompt_rows(ui.local.limit(), 3);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.text().is_empty()));
        assert_eq!((row, column, above, total), (3, 0, 262_141, 262_145));
        assert_eq!(ui.prompt.cursor, 262_144);
        assert_eq!(arrow(&mut ui, Code::Up), Action::None);
        assert_eq!((ui.prompt.cursor, ui.prompt.scroll), (262_143, 0));
        assert_eq!(at(&ui), (262_143, (262_143, 0, 262_145)));
        assert_eq!(ui.prompt.text.len(), 262_144);
        assert_eq!(arrow(&mut ui, Code::Down), Action::None);
        assert_eq!(ui.prompt.cursor, 262_144);
        assert_eq!(
            ui.prompt.text.len(),
            262_144,
            "arrows did not recall history"
        );
    }

    #[test]
    fn empty_send_interrupts_only_when_input_is_queued_and_answers_no_approval() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "\r"), Action::None);
        ui.queued("one");
        ui.queued("two");
        assert_eq!(press(&mut ui, "\r"), Action::SendNow);
        assert_eq!(ui.pending, ["one", "two"], "the authority owns delivery");
        ui.prompt.set(" \t".into());
        assert_eq!(press(&mut ui, "\r"), Action::SendNow);
        assert_eq!(ui.prompt.text, " \t", "keep an unsent whitespace draft");
        ui.prompt.set("another".into());
        assert_eq!(press(&mut ui, "\r"), Action::Send("another".into()));
        ui.pending(Vec::new());
        assert_eq!(press(&mut ui, "\r"), Action::None);
        // During an approval, it interrupts without answering it.
        let mut ui = state();
        let now = Instant::now();
        ui.ask(&shell("true"), None, WHY, now);
        ui.queued("follow-up");
        assert_eq!(ui.answer(&input(Code::Enter), now), Action::SendNow);
        assert!(
            ui.asking(),
            "only the authority closes the unanswered approval"
        );
        assert_eq!(ui.pending, ["follow-up"]);
        ui.pending(Vec::new());
        assert_eq!(ui.answer(&input(Code::Enter), now), Action::None);
    }

    /// Where a click with this effect lands, for the tests that press it.
    fn at(ui: &State, click: Click) -> (usize, usize) {
        let pinned = ui.pinned(ui.local.height);
        let top = ui.local.height - pinned.rows.len();
        for (row, hits) in pinned.hits.iter().enumerate() {
            if let Some(hit) = hits.iter().find(|hit| hit.click == click) {
                return (top + row, hit.start);
            }
        }
        panic!("no {click:?} on the frame");
    }
    fn click(ui: &mut State, (row, column): (usize, usize)) -> Option<Action> {
        let (now, code) = (ui.clock.now(), Code::Click);
        ui.mouse(&Mouse { code, column, row }, now)
    }
    fn question(id: u64, run: u64) -> lh_core::authority::Question {
        let mut question = lh_core::authority::Question::new(id, run, "call".into(), "ask".into());
        (question.call, question.details) = ("true".into(), "details".into());
        question
    }
    fn answer(run: u64, id: u64, choice: Approval) -> Option<Action> {
        Some(Action::Answer { run, id, choice })
    }
    fn run(name: &'static str, arg: Option<&str>) -> Action {
        let arg = arg.map(Into::into);
        Action::Run(Command { name, arg })
    }

    #[test]
    fn a_click_does_what_the_row_it_lands_on_says() {
        let mut ui = state();
        // The way back from a scroll: the newest row.
        let content = (0..400).map(|n| format!("row {n}\n")).collect();
        ui.update(Event::Text { content });
        ui.take();
        (ui.local.scroll, ui.local.scroll_max) = (3, 3);
        let back = at(&ui, Click::Latest);
        assert_eq!(click(&mut ui, back), None);
        assert_eq!(ui.local.scroll, 0, "the way back returns to the newest row");
        // The session's name opens the list of sessions.
        let badge = at(&ui, Click::Session);
        assert_eq!(click(&mut ui, badge), Some(run("session", None)));
        // A list's row: one click chooses it, a second takes it.
        ui.offer("profile", "", items(&["one", "two"], "one"));
        let row = at(&ui, Click::Pick(1));
        assert_eq!(click(&mut ui, row), None);
        let pick = ui.local.pick.as_ref().unwrap();
        assert_eq!(pick.chosen().unwrap().label, "two");
        assert!(matches!(click(&mut ui, row), Some(Action::Run(_))));
        assert!(ui.local.pick.is_none(), "taken, so closed");
        // A completed paint, never elapsed time, authorizes the first click.
        let asked = ui.clock.now();
        ui.ask_display(question(1, 2), asked);
        present(&mut ui, 80, 24);
        let no = at(&ui, Click::Answer(false, Some(1)));
        assert_eq!(click(&mut ui, no), answer(2, 1, Approval::Deny));
        ui.resolved(2, 1, asked);
        ui.ask_display(question(2, 3), asked);
        present(&mut ui, 80, 24);
        let yes = at(&ui, Click::Answer(true, Some(2)));
        assert_eq!(click(&mut ui, yes), answer(3, 2, Approval::AllowOnce));
    }

    #[test]
    fn a_finished_calls_row_and_its_wrapped_rows_open_the_file_its_output_went_to() {
        let long = format!("echo {}", "x".repeat(115));
        for (command, start, width, nth, elapsed) in [
            ("pwd", " └ $ pwd", 80, 0, Some(1_200)),
            (&*long, " └ $ echo", 40, 1, None),
        ] {
            let mut ui = state();
            ui.core.open_block("c1");
            let call = call(&ui, "c1", "shell", command, Some("c1.out"));
            ui.result(&call, &tool("c1", exited(None, elapsed), "output"));
            let row = took(&mut ui).remove(1);
            assert!(row.starts_with(start), "{row:?}");
            // The row a click lands on opens the file, never the output's text.
            let clicked = click_row(&mut ui, width, start, nth);
            assert_eq!(clicked, Action::View("c1.out".into()));
        }
    }

    #[test]
    fn a_denied_calls_row_names_the_rule_that_denied_it() {
        let mut ui = wide(120);
        ui.core.open_block("one");
        say(&mut ui, calls(&[("one", "git push")]));
        let why = r#"shell rule 3 "git push.*": deny"#;
        let policy = de!({"tool_call_id": "one", "command": "git push", "decision": "deny",
            "rule": 3, "why": why});
        ui.update(Event::Record(Record::Policy(policy)));
        let skipped = ToolResult::skipped(lh_core::conversation::Skip::Denied);
        say(&mut ui, tool("one", skipped, ""));
        let rows = took(&mut ui);
        let denied = |row: &String| row.starts_with(" └ $ git push") && row.contains(why);
        assert!(rows.iter().any(denied), "{rows:?}");
    }

    #[test]
    fn the_turns_phase_cancels_it() {
        let mut ui = state();
        ui.activity = Some("working");
        ui.model_activity = Some(ModelActivity::Generating);
        ui.since = Some(ui.clock.moment());
        let phase = at(&ui, Click::Cancel);
        assert_eq!(click(&mut ui, phase), Some(Action::Cancel));
        // Nothing runs, so the phase is gone and the row cannot be clicked.
        (ui.activity, ui.model_activity, ui.since) = (None, None, None);
        assert!(ui.phase().is_none());
    }

    fn queued_in_frame(ui: &State) -> bool {
        pins(ui, 10).iter().any(|line| line.starts_with('»'))
    }

    #[test]
    fn a_prompt_sent_during_a_turn_waits_in_the_chat_and_enters_where_it_can() {
        let mut ui = wide(30);
        ui.user("first");
        ui.take();
        // The UI queues it: it waits at the end of the chat, where the turn
        // will read it, with its first line and an ellipsis for the rest.
        let sent = press(&mut ui, "second\nline\r");
        assert_eq!(sent, Action::Send("second\nline".into()));
        ui.queued("second\nline");
        assert_eq!(texts(&ui.tail()), ["", "» second …"]);
        // The input frame holds the prompt alone: no queued row sits in it.
        let rule = ui.rule();
        assert_eq!(pins(&ui, 10)[..2], ["", rule.as_str()]);
        assert!(!queued_in_frame(&ui));
        // Two wait as a list, each with its place.
        ui.queued("third");
        let list = ["", "» 1. second …", "» 2. third"];
        assert_eq!(texts(&ui.tail()), list, "several read as a list");
        ui.entered("second\nline");
        ui.entered("third");
        let entered = took(&mut ui);
        assert_eq!(
            entered,
            ["", "second", "line", "", "third"],
            "set apart like a sent prompt"
        );
        let tail = texts(&ui.tail());
        assert_eq!(
            tail, list,
            "conversation text is not authoritative queue consumption"
        );
        ui.pending(Vec::new());
        assert!(
            ui.tail().is_empty(),
            "the authoritative resync cleared the queue"
        );
        // An authoritative resync leaves the unsent draft alone.
        let mut ui = state();
        ui.queued("already delivered");
        ui.prompt.set("unsent\nwhole draft".into());
        ui.pending(vec!["still queued\nwhole input".into()]);
        let left = |ui: &State| format!("{}|{}", ui.pending.join("|"), ui.prompt.text);
        assert_eq!(left(&ui), "still queued\nwhole input|unsent\nwhole draft");
        ui.pending(Vec::new());
        assert_eq!(left(&ui), "|unsent\nwhole draft");
    }

    #[test]
    fn prompts_the_turn_never_took_return_to_the_prompt() {
        let mut ui = state();
        ui.queued("one");
        ui.queued("two");
        ui.queued("newer unrelated admission");
        ui.prompt.set("draft".into());
        ui.returned(vec!["one".into(), "two".into()]);
        assert_eq!(ui.prompt.text, "one\n\ntwo\n\ndraft");
        assert_eq!(took(&mut ui), ["returned 2 queued prompts"]);
        let pending = ["one", "two", "newer unrelated admission"];
        assert_eq!(
            ui.pending, pending,
            "returned editable text cannot clear queue disposition or a newer admission"
        );
        let tail = ["» 1. one", "» 2. two", "» 3. newer unrelated admission"];
        assert_eq!(texts(&ui.tail()), tail);
        // Only the native Worker's authoritative disposition clears waiting rows.
        ui.pending(Vec::new());
        assert!(ui.tail().is_empty() && !queued_in_frame(&ui));
        // Returned prompts remain whole in history when the display is clipped.
        let mut ui = state();
        let first = format!("first{}", "x".repeat(INPUT_LIMIT - 5));
        let second = format!("second{}", "y".repeat(INPUT_LIMIT - 6));
        ui.returned(vec![first.clone(), second.clone()]);
        assert!(ui.prompt.text.len() <= INPUT_LIMIT);
        ui.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(ui.prompt.text, second);
        ui.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(ui.prompt.text, first);
        // Returned prompts are cut to the prompt limit, keeping the draft.
        let mut ui = state();
        let long = "x".repeat(INPUT_LIMIT);
        ui.queued(&long);
        ui.prompt.set("draft".into());
        ui.returned(vec![long]);
        assert!(ui.prompt.text.len() <= INPUT_LIMIT);
        assert!(ui.prompt.text.ends_with("\n\ndraft"));
        assert_eq!(ui.message, "InputLimit");
    }

    #[test]
    fn only_working_children_are_above_input_without_moving_its_cursor() {
        let mut ui = state();
        ui.meta.id = "parent".into();
        ui.agents = vec![child("parent/draft", false), child("parent/review", true)];
        let (rows, row, column) = pin(&ui, 8);
        let rule = ui.rule();
        let rows = texts(&rows);
        assert_eq!(
            rows[..2],
            ["⠋ review · generating", rule.as_str()],
            "a child's row names it, what it does, and spins with its own frames"
        );
        assert_eq!(rows[2], "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        for height in 1..8 {
            let Pinned { rows, row, .. } = ui.pinned(height);
            assert!(rows.len() <= height && row < rows.len());
        }
        ui.select();
        assert!(ui.agents.is_empty());
        // Idle children leave no strip or overflow.
        let mut ui = state();
        let without_agents = pins(&ui, 8);
        let kids =
            |busy: fn(usize) -> bool| (0..10).map(move |i| child(&format!("p/{i}"), busy(i)));
        ui.agents = kids(|_| false).collect();
        assert_eq!(pins(&ui, 8), without_agents);
        // The strip's overflow counts only working children.
        ui.agents = kids(|i| i % 2 == 1).collect();
        let (rows, row, column) = pin(&ui, 8);
        let strip = ["⠋ 1 · generating", "⠋ 3 · generating", "3 more agents"];
        assert_eq!(texts(&rows)[..4], [&strip[..], &[&*ui.rule()]].concat());
        assert_eq!((row, column), (4, 0), "the caret is on the prompt");
        ui.agents.iter_mut().for_each(|agent| agent.busy = false);
        assert!(!pins(&ui, 8).iter().any(|line| line.contains("agents")));
    }

    #[test]
    fn paste_is_bounded() {
        let mut ui = state();
        let long = "z".repeat(INPUT_LIMIT);
        ui.paste(Some(&long));
        ui.paste(Some("more"));
        assert_eq!(ui.message, "InputLimit");
        assert_eq!(ui.prompt.text.len(), INPUT_LIMIT);
        let mut ui = state();
        ui.paste(None);
        let shown = (ui.message.as_str(), ui.prompt.text.as_str());
        assert_eq!(shown, ("InputLimit", ""));
    }

    fn tab(state: &mut State) -> Action {
        state.key(Key::new(Code::Tab))
    }
    fn arrow(state: &mut State, code: Code) {
        state.key(Key::new(code));
    }
    /// The open list's rows under the prompt, the count last.
    fn listed(state: &State) -> Vec<String> {
        state.listed().unwrap()
    }
    fn listed_closed(state: &State) -> bool {
        state.local.pick.is_none()
    }
    fn items(names: &[&str], current: &str) -> Vec<Item> {
        (names.iter())
            .map(|name| Item {
                value: name.to_string(),
                label: name.to_string(),
                detail: String::new(),
                current: *name == current,
                ..Item::default()
            })
            .collect()
    }

    #[test]
    fn typing_slash_opens_the_commands_and_each_letter_filters_them() {
        let mut ui = state();
        let all = format!("{0}/{0}", usages().count());
        press(&mut ui, "/");
        assert_eq!(listed(&ui).last().unwrap(), &all);
        press(&mut ui, "r");
        let rows = listed(&ui);
        assert!(rows[0].starts_with("›   rewind"), "{rows:?}");
        press(&mut ui, "x");
        assert!(listed_closed(&ui), "no match closes the list");
        press(&mut ui, "\x08");
        assert_eq!(ui.prompt.text, "/r");
        assert!(!listed_closed(&ui), "a backspace that matches reopens it");
        press(&mut ui, " ");
        assert!(listed_closed(&ui), "a space ends the name");
        // Text set without typing does not open the list; the next key does.
        ui.prompt.set("/r".into());
        assert!(listed_closed(&ui));
        press(&mut ui, "\x08");
        assert_eq!(ui.prompt.text, "/");
        assert!(!listed_closed(&ui));
    }

    #[test]
    fn tab_completes_one_command_and_lists_several() {
        let mut ui = state();
        press(&mut ui, "/pr");
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "/profile ");
        ui.prompt.set("/he".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "/help", "a bare command takes no space");
        // A bare `/` lists every command; typing filters, prefixes first.
        let open = |ui: &mut State| {
            ui.prompt.set("/".into());
            tab(ui);
        };
        open(&mut ui);
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), &format!("{0}/{0}", usages().count()));
        assert!(rows[0].starts_with("›   new [TEXT]      start a new session"));
        press(&mut ui, "n");
        let rows = listed(&ui);
        assert!(rows[0].starts_with("›   new [TEXT]"), "{rows:?}");
        assert!(rows[1].starts_with("    name [TEXT]"), "{rows:?}");
        arrow(&mut ui, Code::Down);
        // Tab fills in the choice and its space, without running it.
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "/name ");
        assert!(listed_closed(&ui));
        open(&mut ui);
        press(&mut ui, "hel");
        assert_eq!(press(&mut ui, "\r"), run("help", None));
        // Esc closes the list and keeps the text; it does not open the editor.
        open(&mut ui);
        press(&mut ui, "re");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "/re");
        assert!(listed_closed(&ui));
        // A space ends the command name, and the list.
        open(&mut ui);
        press(&mut ui, "new ");
        assert!(listed_closed(&ui));
        // An argument with choices asks the UI for them.
        for (prompt, action) in [
            ("/profile fa", Action::Pick("profile", "fa".into())),
            ("/rewind ", Action::Pick("rewind", String::new())),
            ("/new plan", Action::None),
        ] {
            ui.prompt.set(prompt.into());
            assert_eq!(tab(&mut ui), action);
        }
        ui.prompt.set("/bogus".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "/bogus", "no match leaves the word");
        press(&mut ui, "\r");
        assert_eq!(ui.message, "UnknownCommand");
        assert_eq!(ui.prompt.text, "/bogus", "a failed command stays to fix");
        ui.prompt.set(String::new());
        let sent = press(&mut ui, " :not a command\r");
        assert_eq!(sent, Action::Send(" :not a command".into()));
    }

    #[test]
    fn an_argument_list_filters_by_the_prompt_and_runs_the_choice() {
        let mut ui = state();
        let names: Vec<_> = "GLM 5.3 Flash|MiMo V2.6 Flash|MiMo V2.6 Pro [EXPENSIVE]"
            .split('|')
            .collect();
        ui.offer("profile", "", items(&names, "MiMo V2.6 Flash"));
        assert_eq!(ui.prompt.text, "/profile ");
        let shown = "    GLM 5.3 Flash|› * MiMo V2.6 Flash|    MiMo V2.6 Pro [EXPENSIVE]|3/3";
        assert_eq!(
            listed(&ui).join("|"),
            shown,
            "the current one is chosen first"
        );
        // Spaces belong to the argument; up and down wrap at the ends.
        press(&mut ui, "mimo v");
        hits(&mut ui, "down down ctrl+p ctrl+n");
        let chosen = press(&mut ui, "\r");
        assert_eq!(chosen, run("profile", Some("MiMo V2.6 Flash")));
        assert_eq!(ui.prompt.text, "");
        // Backspacing into the command closes it; Ctrl-C closes it too.
        let efforts = || items(&["low", "high"], "");
        ui.offer("effort", "", items(&["low", "high"], "high"));
        press(&mut ui, "\x08");
        assert!(listed_closed(&ui));
        ui.offer("effort", "h", efforts());
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert!(listed_closed(&ui));
        assert_eq!(ui.prompt.text, "/effort h");
        // A paste filters as typing does; with no match, Enter sends what
        // was typed, as the command it is.
        ui.offer("effort", "", efforts());
        ui.paste(Some("zz"));
        assert_eq!(listed(&ui), ["0/2"]);
        assert!(matches!(press(&mut ui, "\r"), Action::Run(_)));
        assert!(listed_closed(&ui));
        // The list fits a short terminal and leaves the prompt in view.
        ui.offer("effort", "", efforts());
        let (rows, row, _) = pin(&ui, 4);
        assert!(rows.len() <= 4 && rows[row].text().starts_with("/effort"));
    }

    #[test]
    fn a_costly_command_waits_for_yes() {
        let mut ui = state();
        let far = || parse("profile far", &Default::default()).unwrap();
        ui.offer("profile", "", items(&["far"], ""));
        let ask = "profile far: re-reads ~1000 tokens";
        ui.local.confirm(ask.into(), far());
        assert!(listed_closed(&ui), "the question replaces the list");
        // The question takes the strip above the input, which keeps its rows.
        let question =
            "? profile far: re-reads ~1000 tokens|y goes ahead · n or esc keeps things as they are";
        assert_eq!(pins(&ui, 10)[..2].join("|"), question);
        assert_eq!(
            pins(&ui, 10)[2],
            ui.rule(),
            "the input stays, its rule below"
        );
        // Other keys and pastes do nothing; n, Esc, or Ctrl-C drop it.
        assert_eq!(press(&mut ui, "x"), Action::None);
        ui.paste(Some("y"));
        assert_eq!(ui.prompt.text, "/profile ");
        assert_eq!(press(&mut ui, "n"), Action::None);
        assert_eq!(ui.local.confirm, None);
        assert_eq!(press(&mut ui, "n"), Action::None, "the prompt again");
        for no in ["\x1b", "n"] {
            ui.local.confirm("costs".into(), far());
            press(&mut ui, no);
            assert_eq!(ui.local.confirm, None);
        }
        ui.local.confirm("costs".into(), far());
        let far =
            matches!(press(&mut ui, "y"), Action::Confirmed(c) if c.arg.as_deref() == Some("far"));
        assert!(far, "y goes ahead");
    }

    #[test]
    fn tab_on_a_snippet_word_replaces_it_and_leaves_other_tabs_alone() {
        let tmp = lh_testkit::tempdir();
        std::fs::write(tmp.path().join("review.md"), "review it\n").unwrap();
        std::fs::write(tmp.path().join("review.txt"), "text").unwrap();
        let mut ui = state();
        ui.host.snippets = vec![tmp.path().to_path_buf()];
        ui.host.cwd = tmp.path().to_path_buf();
        // One match expands, the words around it stay.
        let expand = |ui: &mut State, keys: &str| {
            let Action::Snippet(start, word, room, runs) = press(ui, keys) else {
                panic!("expected one snippet");
            };
            let Some(Found::One { path, .. }) = snippet::complete(&word, &ui.host).unwrap() else {
                panic!("the word names one file");
            };
            let text = snippet::text(&path, room, runs, || panic!("not executable"));
            ui.insert(start, text);
        };
        assert_eq!(press(&mut ui, "please $review.m\t"), Action::None);
        assert_eq!(ui.prompt.text, "please $review.md");
        expand(&mut ui, "\t");
        assert_eq!(ui.prompt.text, "please review it");
        assert_eq!(ui.prompt.cursor, "please review it".len());
        // Several open a list, filtered by the word; Enter expands the
        // choice, Tab only fills in its name.
        ui.prompt.set(String::new());
        press(&mut ui, "see $review\t");
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), "2/2");
        assert!(
            rows[0].starts_with("›   review.md  "),
            "the file's path follows"
        );
        press(&mut ui, ".t");
        assert!(listed(&ui)[0].starts_with("›   review.txt"));
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "see $review.txt");
        ui.prompt.set("$".into());
        tab(&mut ui);
        assert_eq!(
            listed(&ui).last().unwrap(),
            "2/2",
            "a bare `$` lists them all"
        );
        let chosen = press(&mut ui, "\r");
        assert!(
            matches!(chosen, Action::Snippet(0, word, _, _) if word == "review.md"),
            "Enter expands the choice"
        );
        // No match leaves the word and takes no tab with it, as a `/` line with no match
        // does; a Tab outside a `$` word is still a tab. An unreadable path names no error
        // in the message.
        for (keys, left) in [
            ("$gone\t", "$gone"),
            ("plain\t", "plain\t"),
            ("$./gone\t", "$./gone"),
        ] {
            ui.prompt.set(String::new());
            assert_eq!(press(&mut ui, keys), Action::None);
            assert_eq!(ui.prompt.text, left);
            assert!(ui.message.is_empty());
        }
    }

    #[test]
    fn reply_markdown_loses_its_markers_and_keeps_its_text_and_fence_rows() {
        let mut ui = state();
        let all = |ui: &mut State| ui.take().iter().map(spans).collect::<Vec<_>>();
        let reply = "**bold** and `code`\n# Heading\n```\nraw **x**\n```\n";
        stream(&mut ui, reply);
        // A heading keeps its `#`s, so its level is still there to read, and the whole row
        // carries the accent. The fence's rows keep their backticks in the secondary color
        // and its content as the model wrote it, in the foreground one.
        let shown = "Bold:bold|Plain: and |Code:code\nAccent:# Heading\nSecondary:```";
        let shown = format!("{shown}\nPlain:raw **x**\nSecondary:```");
        assert_eq!(all(&mut ui).join("\n"), shown);
        // A fence left open ends with the message that opened it: the next reply is plain
        // text again. The closing row never came, so the rows are the opening one and the
        // code under it.
        stream(&mut ui, "```\nstill code");
        say(&mut ui, text(Role::Assistant, "```\nstill code"));
        assert_eq!(all(&mut ui), ["Secondary:```", "Plain:still code"]);
        stream(&mut ui, "plain\n");
        assert_eq!(all(&mut ui), ["Plain:plain"]);
        // A reply keeps its fence rows and their tag one to one.
        let mut ui = state();
        stream(&mut ui, "```json\n{\"a\": 1}\n```\n");
        let fence = "Secondary:```|Plain:json\nPlain:{\"a\": 1}\nSecondary:```";
        assert_eq!(
            all(&mut ui).join("\n"),
            fence,
            "the fence's backticks are secondary, its tag foreground"
        );
        assert!(ui.tail().is_empty(), "the fence left nothing live");
    }

    #[test]
    fn unfinished_text_shares_the_window_and_canonical_records_replace_it() {
        let mut ui = wide(10);
        stream(&mut ui, "hello wor");
        assert_eq!(took(&mut ui), ["hello wor"]);
        stream(&mut ui, "ld and more\nnext is a ");
        // Raw lookahead is still pending, but its preview is charged in the
        // SAME row window; a later underline may replace its classification.
        assert_eq!(took(&mut ui), ["hello world and more", "next is a "]);
        let window = |ui: &State| texts(&lh_front::grid::rows(ui.core.window(), ui.local.limit()));
        let held = ["hello", "world and", "more", "next is a "];
        assert_eq!(
            window(&ui),
            held,
            "the row that fills is held, as the row under it may underline it"
        );
        stream(&mut ui, "longer row");
        let broken = ["hello", "world and", "more", "next is a", "longer row"];
        assert_eq!(
            window(&ui)[..5],
            broken,
            "the row breaks at the space it filled, which it does not keep"
        );
        let mut message = calls(&[("one", "print 1..4")]);
        message.content = Some("hello world and more\nnext".into());
        ui.core.open_block("one");
        say(&mut ui, message);
        assert_eq!(
            took(&mut ui),
            ["hello world and more", "next", "", " ▾ 1 call"],
            "the durable message replaces, rather than duplicates, provisional text"
        );
        ui.local.width = 40;
        assert_eq!(
            texts(&ui.tail()),
            [" └ ⢄ print 1..4  0s"],
            "a running call hangs under its block's header, set apart from the text"
        );
        assert_eq!(
            pins(&ui, 10)[..2],
            ["", &*ui.rule()],
            "the rule sets the prompt apart"
        );
        let result = tool("one", saved("tool-3.bin"), "exit 0\n\na\nb\nc\nd\n");
        say(&mut ui, result);
        let lines = ui.take();
        assert_eq!(
            texts(&lines),
            [" ▾ 1 call", " └ $ print 1..4"],
            "`$` leads, then the command; no output is printed"
        );
        assert!(quiet(&lines[1]), "success is quiet: all of it in secondary");
        say(&mut ui, text(Role::Assistant, ""));
        say(&mut ui, calls(&[("two", &*"x".repeat(80))]));
        ui.local.width = 30;
        say(&mut ui, tool("two", exited(Some(1), None), "exit 1"));
        let lines = ui.take();
        let shown = texts(&lines);
        assert_eq!(
            shown[shown.len() - 2..],
            [
                " ├ $ print 1..4".to_owned(),
                format!(" └ $ {}  exit 1", "x".repeat(80))
            ]
        );
        assert!(spans(lines.last().unwrap()).ends_with("|Accent:exit 1"));
        // Thinking is never shown; the turn's end line follows directly.
        think(&mut ui, "hmm", 123_400);
        assert_eq!(ui.activity, Some("thinking"));
        assert!(ui.take().is_empty());
        ui.local.width = 34;
        finish(&mut ui, Err(Error::new(Error::CANCELLED)), 0);
        let lines = ui.take();
        let shown = texts(&lines);
        // The end of the turn is a row the user reads: it follows the
        // block, whose header already counts its calls.
        assert_eq!(shown, ["cancelled · 0.0s"]);
        assert!(quiet(&lines[0]), "a record, so all of it is secondary");
        let body: Vec<_> = ui.core.body.iter().map(|row| row.text()).collect();
        assert!(body.iter().any(|row| row == " ▾ 2 calls"), "{body:?}");
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn a_child_call_reads_agenting_over_any_other_call() {
        let mut ui = wide(60);
        requested(&mut ui);
        ui.update(Event::Generating);
        let mut reply = calls(&[("one", "list")]);
        let mut call = ToolCall::shell("two".into(), r#"{"wait":["kid"]}"#.into());
        call.function.name = "agent".into();
        reply.tool_calls.push(call);
        say(&mut ui, reply);
        assert!(ui.phase().unwrap().contains("agenting"), "{:?}", ui.phase());
        // The child's result leaves the shell call, which names itself.
        say(&mut ui, tool("two", ToolResult::new(EXITED), ""));
        assert!(ui.phase().unwrap().contains("tooling"), "{:?}", ui.phase());
    }

    #[test]
    fn one_blank_line_separates_turns_prompts_and_activity() {
        let mut ui = wide(60);
        working(&mut ui);
        assert!(ui.rule().contains("⢄ requested 0s"));
        ui.user("go");
        let phases = [Event::Requested, Event::Generating];
        for (event, label) in phases.into_iter().zip(["requested", "generating"]) {
            ui.update(event);
            // The phase is the top rule's, never a row of its own above it.
            assert!(ui.rule().contains(&format!("⢄ {label} 0s")));
            let below = ui.pinned(20).rows;
            let top = ui.view.core.top_rule(ui.local.limit(), ui.turn_time());
            assert_eq!((&below[1], &*below[2].text()), (&top, ""));
        }
        assert_eq!(took(&mut ui), ["go"]);
        assert!(ui.rule().contains("⢄ generating 0s"));
        ui.activity = None;
        ui.model_stopped();
        say(&mut ui, text(Role::Assistant, "done"));
        assert_eq!(took(&mut ui), ["", "done"]);
        assert_eq!(pins(&ui, 20)[..2], ["", &*ui.rule()]);
        ui.user("again");
        assert_eq!(took(&mut ui), ["", "again"]);
    }

    #[test]
    fn the_spinner_turns_as_the_turns_time_runs() {
        let mut ui = wide(60);
        working(&mut ui);
        // The spinner stands four cells into the top rule: one past the rule
        // cells and the space that sets it off from them.
        let mut frames = Vec::new();
        for _ in 0..9 {
            frames.push(ui.rule().chars().nth(4).unwrap());
            ui.clock.advance(Duration::from_millis(80));
        }
        assert_eq!(frames, ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠', '⢄', '⢂']);
        // The redraw key moves with the spinner, and with the seconds.
        assert_eq!(ui.tick(), Some((0, 9)));
        ui.clock.advance(Duration::from_millis(300));
        assert_eq!(ui.tick(), Some((1, 12)));
        ui.clock.advance(Duration::from_millis(10));
        assert_eq!(ui.tick(), Some((1, 12)), "no redraw between steps");
        ui.clock.advance(Duration::from_millis(60));
        assert_eq!(ui.tick(), Some((1, 13)));
        let rule = ui.rule();
        assert!(rule.starts_with("─── ⡠ requested 1s "), "{rule}");
    }

    #[test]
    fn a_narrow_rule_gives_up_the_word_before_the_clock() {
        let mut ui = wide(60);
        working(&mut ui);
        ui.clock.advance(Duration::from_secs(75));
        assert!(ui.rule().contains("⡠ requested 1m15s"));
        // The word goes first, and the clock stays; the timed spinner exactly
        // fits twelve columns; then the clock: the spinner is what is left.
        for (width, holds, lost) in [
            (21, "⡠ 1m15s", "requested"),
            (12, "⡠ 1m15s", "requested"),
            (11, "⡠", "1m15s"),
        ] {
            ui.local.width = width;
            let rule = ui.rule();
            assert!(rule.contains(holds) && !rule.contains(lost), "{rule:?}");
            assert_eq!(columns(&rule), ui.local.limit(), "the row is still filled");
        }
    }

    #[test]
    fn requested_changes_to_generating_and_stays_visible_through_text() {
        let mut ui = wide(60);
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        let working = |ui: &State| ui.phase().is_some_and(|phase| phase.contains(" working "));
        assert!(working(&ui), "a busy turn is not a model request");
        ui.update(Event::Requested);
        assert_eq!(ui.phase().unwrap(), "⢄ requested 0s");
        ui.clock.advance(Duration::from_secs(1));
        ui.update(Event::Generating);
        think(&mut ui, "hidden thought", 1000);
        assert_eq!(ui.phase().unwrap(), "⡐ generating 1s");
        assert!(
            ui.take().is_empty(),
            "reasoning never enters the transcript"
        );
        stream(&mut ui, "the answer");
        assert!(has(&took(&mut ui), "the answer"));
        assert!(ui.rule().contains("⡐ generating 1s"));
        attempt(&mut ui, Attempt::default());
        assert!(working(&ui), "the turn runs until the view learns it ended");
        say(&mut ui, text(Role::Assistant, "the answer"));
        assert_eq!(took(&mut ui), ["the answer"]);
        // Replay never reconstructs a request from reasoning or a busy turn.
        let mut ui = state();
        let mut message = text(Role::Assistant, "answer");
        message.reasoning = Some("hidden thought".into());
        replay(&mut ui, &[message]);
        assert_eq!(took(&mut ui), ["answer"]);
        assert!(ui.phase().is_none());
    }

    #[test]
    fn tool_only_generation_turns_into_tooling_and_never_survives_a_retry() {
        let mut ui = wide(60);
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.update(Event::Generating); // Tool arguments, without any text/reasoning.
        assert!(ui.phase().unwrap().contains("generating"));
        // The attempt record ends the model's phase before its calls arrive.
        attempt(&mut ui, Attempt::default());
        let working = |ui: &State| ui.phase().is_some_and(|phase| phase.contains(" working "));
        assert!(working(&ui));
        say(&mut ui, calls(&[("one", "list")]));
        assert!(ui.phase().unwrap().contains("tooling"), "{:?}", ui.phase());
        let rows = texts(&ui.tail());
        assert!(
            has(&rows, " ▸ 1 call") && !rows.iter().any(|row| row.contains("thinking")),
            "{rows:?}"
        );
        say(&mut ui, tool("one", ToolResult::new(EXITED), ""));
        assert!(working(&ui), "the batch's last result ends the row");
        ui.update(Event::Requested);
        assert!(ui.phase().unwrap().contains("requested"));
        attempt(&mut ui, tried(|it| it.retry_ms = Some(500)));
        ui.clock.advance(Duration::from_millis(500));
        assert!(working(&ui), "retry delay is not generation");
        ui.update(Event::Requested);
        assert!(ui.phase().unwrap().contains("requested"));
    }

    #[test]
    fn request_activity_does_not_survive_cancellation_completion_or_reset() {
        for end in 0..5 {
            let mut ui = state();
            begin(&mut ui);
            ui.update(Event::Requested);
            ui.update(Event::Generating);
            match end {
                0 | 1 => {
                    ui.activity = Some(["cancelling", "interrupting"][end]);
                    ui.model_stopped();
                }
                2 => finish(&mut ui, Ok(Outcome::Completed), 0),
                3 => ui.update(Event::Reset),
                _ => ui.select(),
            }
            assert!(ui.phase().is_none());
            ui.update(Event::Generating);
            assert!(
                ui.phase().is_none(),
                "late output cannot revive a stopped request"
            );
        }
    }

    #[test]
    fn opening_a_block_keeps_the_header_on_the_row_it_was_clicked_on() {
        let mut ui = wide(40);
        say(&mut ui, text(Role::User, "go"));
        for n in 0..5 {
            say(&mut ui, text(Role::Assistant, &format!("line {n}")));
        }
        say(&mut ui, calls(&[("one", "run")]));
        let screen = |frame: &Frame, arrow: &str| {
            (frame.rows.iter())
                .position(|line| line.text().starts_with(&format!(" {arrow} 1 call")))
                .expect("the live header is on screen")
        };
        let at = screen(&ui.frame(40, 30), "▸");
        assert_eq!(click_row(&mut ui, 40, " ▸ 1 call", 0), Action::Relay);
        let after = ui.frame(40, 30);
        assert_eq!(screen(&after, "▾"), at, "the header stays under the click");
        assert!(
            ui.core
                .body
                .iter()
                .any(|row| row.text().starts_with(" ▾ 1 call")),
            "the block opened"
        );
    }

    #[test]
    fn a_folding_block_takes_back_the_rows_the_screen_shows_and_holds_thinking_between_calls() {
        let mut ui = wide(60);
        say(&mut ui, text(Role::User, "go"));
        say(&mut ui, calls(&[("one", "run"), ("two", "run")]));
        // The header stands from the calls' start, folded: it counts them
        // and its time grows with theirs, and no command shows.
        assert_eq!(took(&mut ui), ["go"]);
        assert_eq!(texts(&ui.tail()), ["", " ▸ 2 calls"]);
        ui.clock.advance(Duration::from_millis(300));
        assert_eq!(texts(&ui.tail()), ["", " ▸ 2 calls 0.6s"]);
        say(&mut ui, tool("one", exited(Some(0), Some(600)), "exit 0"));
        // Only the blank that sets the block apart lands: the header stays
        // live while a call runs.
        assert_eq!(took(&mut ui), [""]);
        assert_eq!(texts(&ui.tail()), [" ▸ 2 calls 0.9s"]);
        say(&mut ui, tool("two", exited(Some(0), Some(600)), "exit 0"));
        // The last call to land takes the header into the transcript.
        assert_eq!(took(&mut ui), [" ▸ 2 calls 1.2s"]);
        assert!(ui.tail().is_empty());
        say(&mut ui, text(Role::Assistant, "done"));
        assert_eq!(took(&mut ui), ["", "done"]);
        // A click on the live header opens the block while its calls run.
        say(&mut ui, calls(&[("three", "sleep")]));
        assert_eq!(texts(&ui.tail()), ["", " ▸ 1 call"]);
        assert_eq!(click_row(&mut ui, 60, " ▸ 1 call", 0), Action::Relay);
        assert_eq!(took(&mut ui), ["", " ▾ 1 call"]);
        assert_eq!(texts(&ui.tail()), [" └ ⢄ sleep  0s"]);
        let mut ui = wide(60);
        let reasoning = |output, answer| {
            let mut usage = usage(900, 40);
            usage.reasoning_tokens = Some(30);
            let (usage, output_ms, answer_ms) = (Some(usage), Some(output), Some(answer));
            tried(|it| (it.usage, it.output_ms, it.answer_ms) = (usage, output_ms, answer_ms))
        };
        say(&mut ui, text(Role::User, "go"));
        attempt(&mut ui, reasoning([120, 5_000], [4_120, 5_000]));
        assert_eq!(took(&mut ui), ["go", "", " ▸ 1 thought 4s · 30 tokens"]);
        // Reasoning that took under a second is a burst, not a section.
        attempt(&mut ui, reasoning([100, 900], [600, 900]));
        assert!(ui.take().is_empty(), "a burst of thinking says nothing");
        // Thinking between calls is part of their block, which counts both.
        say(&mut ui, calls(&[("one", "run")]));
        say(&mut ui, tool("one", exited(Some(0), Some(100)), "exit 0"));
        let header = " ▸ 1 call 0.1s · 1 thought 4s · 30 tokens";
        assert_eq!(took(&mut ui), [header]);
        attempt(&mut ui, reasoning([0, 2_000], [1_000, 2_000]));
        let header = " ▸ 1 call 0.1s · 2 thoughts 5s · 60 tokens";
        assert_eq!(took(&mut ui), [header]);
        say(&mut ui, text(Role::Assistant, "done"));
        assert_eq!(took(&mut ui), ["", "done"]);
        // Opened, the block shows each call and thought as a tree.
        let mut ui = wide(60);
        say(&mut ui, text(Role::User, "go"));
        ui.core.open_block("one");
        say(&mut ui, calls(&[("one", "run")]));
        say(&mut ui, tool("one", exited(Some(0), Some(100)), "exit 0"));
        attempt(&mut ui, reasoning([120, 5_000], [4_120, 5_000]));
        say(&mut ui, calls(&[("two", "run")]));
        say(&mut ui, tool("two", exited(Some(0), Some(100)), "exit 0"));
        let tree = [
            " ▾ 2 calls 0.2s · 1 thought 4s · 30 tokens",
            " ├ $ run  0.1s",
            " ├ thought 4s · 30 tokens",
            " └ $ run  0.1s",
        ];
        let body: Vec<_> = ui.core.body.iter().map(|row| row.text()).collect();
        assert_eq!(body[body.len() - 4..], tree);
    }

    #[test]
    fn only_running_calls_have_an_animated_spinner() {
        let mut ui = wide(60);
        ui.since = Some(ui.clock.moment());
        for (id, tool) in [("one", "shell"), ("two", "mcp"), ("three", "agent")] {
            let call = call(&ui, id, tool, "run", None);
            ui.calls.push(call);
        }
        // An agent turns as an agent does: a second set of frames.
        let running = [" ├ ⢄ run  0s", " ├ ⢄ mcp run  0s", " └ ⠋ agent run  0s"];
        assert_eq!(texts(&ui.tail())[..3], running);
        ui.clock.advance(Duration::from_millis(125));
        assert_eq!(ui.tick(), Some((0, 1)));
        let running = [" ├ ⢂ run  0s", " ├ ⢂ mcp run  0s", " └ ⠙ agent run  0s"];
        assert_eq!(texts(&ui.tail())[..3], running);
        say(&mut ui, tool("one", exited(Some(0), None), "exit 0"));
        assert_eq!(took(&mut ui), [" ▸ 1 call"]);
        assert_eq!(texts(&ui.tail())[..2], running[1..]);
        ui.unanswered();
        assert_eq!(took(&mut ui), [" ▸ 3 calls"]);
        assert!(ui.tail().is_empty());
    }

    #[test]
    fn call_lines_keep_tabs_wide_text_and_controls_safe_without_width_dependent_spacing() {
        let mut ui = state();
        say(&mut ui, calls(&[("one", "true")]));
        for text in ["run", "a\tb", "a中b", "a\x1bb", "a\u{202e}b"] {
            ui.calls[0].command = text.into();
            for width in 2..=24 {
                ui.local.width = width;
                for prefix in ["⢄ ", "$ "] {
                    let line = ui.call(&ui.calls[0], None, prefix).text();
                    assert_eq!(line, format!("{prefix}{}", safe(text)));
                    assert!(!line.contains(lh_core::text::moves));
                }
            }
        }
        ui.local.width = 60;
        ui.calls[0].command = "a\x1bb".into();
        assert_eq!(ui.call(&ui.calls[0], None, "⢄ ").text(), "⢄ a\\u{1b}b");
    }

    #[test]
    fn a_command_shows_its_first_line_and_a_wide_one_wraps_instead_of_being_cut() {
        let mut ui = wide(40);
        ui.core.open_block("one");
        say(&mut ui, calls(&[("one", "for w in top\ndo echo w\ndone")]));
        assert_eq!(
            texts(&ui.tail())[0],
            " └ ⢄ for w in top …  0s",
            "a command shows its first line"
        );
        say(&mut ui, tool("one", saved("tool-1.bin"), "exit 0\n\nw\n"));
        assert_eq!(took(&mut ui), [" ▾ 1 call", " └ $ for w in top …"]);
        let mut ui = wide(20);
        ui.core.open_block("one");
        let commit = calls(&[("one", "git commit -m 'fix the long thing'")]);
        say(&mut ui, commit);
        let rows = [
            " └ ⢄ git commit -m",
            "     'fix the long",
            "     thing'  0s",
        ];
        assert_eq!(
            texts(&ui.tail()),
            rows,
            "live screen rows break between words, hanging under the command"
        );
        let mut ui = wide(20);
        ui.core.open_block("one");
        say(
            &mut ui,
            calls(&[("one", "git commit -m 'fix the long thing'"), ("two", "ls")]),
        );
        let rows = [
            " ├ ⢄ git commit -m",
            " │   'fix the long",
            " │   thing'  0s",
            " └ ⢄ ls  0s",
        ];
        assert_eq!(
            texts(&ui.tail()),
            rows,
            "a branch's stem runs down its wrapped rows"
        );
    }

    #[test]
    fn finished_tool_logs_are_single_lines_at_every_screen_width() {
        let command = "Check phase-event transport compatibility and tool-output detection.";
        for width in [1, 2, 20, 40, 80] {
            for kind in ["shell", "mcp", "agent"] {
                let mut ui = wide(width);
                ui.core.open_block("one");
                let call = call(&ui, "one", kind, command, None);
                ui.result(&call, &tool("one", exited(Some(0), Some(100)), ""));
                let label = kind
                    .strip_prefix("shell")
                    .map_or(format!("{kind} "), String::from);
                let done = format!(" └ $ {label}{command}  0.1s");
                assert_eq!(took(&mut ui), [" ▾ 1 call 0.1s".into(), done.clone()]);
                ui.calls.push(call);
                ui.unanswered();
                let lost = format!(" └ $ {label}{command}  no result: it may have run");
                let header = " ▾ 2 calls 0.1s".into();
                assert_eq!(took(&mut ui), [header, done.replace('└', "├"), lost]);
            }
        }
    }

    fn shell_call(id: &str, command: &str, launcher: &[&str], input: Option<&str>) -> Request {
        Request::Shell(ShellCall {
            tool_call_id: id.into(),
            command: command.into(),
            shell: words(launcher),
            timeout: 1,
            load: input.map(Into::into),
            store: None,
            view: false,
        })
    }
    fn shell(command: &str) -> Request {
        shell_call("one", command, &["/bin/sh", "-c"], None)
    }
    fn yes() -> Input {
        input(Code::Char('y'))
    }

    #[test]
    fn a_question_takes_only_its_keys_and_v_shows_what_a_tall_one_hides() {
        let mut ui = state();
        let now = ui.clock.now();
        begin(&mut ui);
        let command: Vec<String> = (0..30).map(|n| format!("echo {n}")).collect();
        ui.ask(&shell(&command.join("\n")), None, WHY, now);
        let rows = texts(&ui.core.approval(80, 5, None));
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(
            rows[3].contains("more rows") && rows[3].ends_with("v shows the whole call"),
            "{rows:?}"
        );
        let paged = ui.press(&input(Code::Char('v')), now);
        assert!(
            matches!(&paged, Action::Page(text) if text.contains("echo 29")),
            "v pages the call: {paged:?}"
        );
        assert!(ui.asking(), "paging answers nothing");
        // Input the question does not take works as it would without one.
        let ctrl_p = Input::Key(Key::parse("ctrl+p").unwrap());
        assert_eq!(ui.press(&ctrl_p, now), Action::None);
        assert!(
            ui.local.pick.is_some(),
            "the palette opens over the question"
        );
        assert_eq!(ui.press(&input(Code::Esc), now), Action::None);
        assert!(ui.local.pick.is_none(), "esc closes the list first");
        assert!(ui.asking(), "and leaves the question waiting");
        ui.local.scroll_max = 40;
        assert_eq!(ui.press(&input(Code::PageUp), now), Action::None);
        assert!(ui.local.scroll > 0, "page up scrolls the transcript");
        assert_eq!(ui.press(&input(Code::Esc), now), Action::None);
        assert_eq!(ui.press(&input(Code::Esc), now), Action::Cancel);
    }

    #[test]
    fn native_input_requires_a_flushed_presentation_and_waits_for_resolution() {
        let mut ui = state();
        let now = ui.clock.now();
        let after = |ms| now + Duration::from_millis(ms);
        ui.ask(&shell("printf literal"), None, WHY, now);
        ui.frame(80, 24);
        let presentation = ui.view.presentation();
        assert!(
            presentation.is_some(),
            "layout alone is not a flush receipt"
        );
        assert_eq!(ui.press(&yes(), after(399)), Action::None);
        ui.view.presented(presentation);
        let answered = ui.press(&yes(), after(799));
        assert_eq!(Some(answered), answer(0, 0, Approval::AllowOnce));
        assert!(ui.asking());
        assert_eq!(ui.press(&yes(), after(1200)), Action::None);
        ui.resolved(0, 0, after(1200));
        assert!(!ui.asking());
        // A clipped question never becomes keyboard consent.
        let mut ui = state();
        ui.ask(&shell("printf must-be-shown"), None, WHY, now);
        ui.frame(80, 1);
        assert!(ui.view.presentation().is_none());
        ui.view.presented(ui.view.presentation());
        assert_eq!(ui.press(&yes(), now), Action::None);
        ui.frame(80, 24);
        assert!(ui.view.presentation().is_some());
        ui.view.presented(ui.view.presentation());
        assert!(matches!(ui.press(&yes(), now), Action::Answer { .. }));
    }

    #[test]
    fn reset_and_switch_reject_old_presentation_even_when_question_ids_repeat() {
        for switch in [false, true] {
            let mut ui = state();
            let now = ui.clock.now();
            ui.ask(&shell("first"), None, WHY, now);
            present(&mut ui, 80, 24);
            let old = ui.view.presentation();
            if switch {
                ui.select();
            } else {
                ui.update(Event::Reset);
            }
            ui.ask(&shell("second"), None, WHY, now);
            ui.frame(80, 24);
            assert!(ui.view.presentation().is_some());
            assert_ne!(old, ui.view.presentation(), "reset fences the old receipt");
            ui.view.presented(old);
            assert_eq!(ui.press(&yes(), now), Action::None);
            present(&mut ui, 80, 24);
            assert!(matches!(ui.press(&yes(), now), Action::Answer { .. }));
        }
    }

    /// A call whose command holds a secret, for the notification tests.
    fn secret_call() -> Request {
        shell("curl -H 'token: synthetic-secret'")
    }
    fn notifying(name: Option<&str>, notify: bool, tmux: bool) -> State {
        let mut ui = state();
        (ui.meta.notify, ui.meta.name) = (notify, name.map(Into::into));
        (ui.meta.id, ui.host.tmux) = ("abcd1234".into(), tmux);
        ui
    }

    #[test]
    fn each_approval_notifies_once_and_never_names_the_command() {
        let call = secret_call();
        let asked = |mut ui: State, times: usize| {
            let mut written = Vec::new();
            for _ in 0..times {
                ui.ask(&call, None, WHY, Instant::now());
                written.push(ui.take_notification());
                ui.answered();
            }
            assert_eq!(ui.take_notification(), "", "written once");
            written
        };
        let osc = "\x1b]777;notify;lh;approval waiting (abcd1234)\x07";
        let plain = |name| notifying(name, true, false);
        assert_eq!(asked(plain(None), 2), vec![format!("\x07{osc}"); 2]);
        // A named session is named; tmux passes the notification on only wrapped, with each escape
        // doubled.
        let named = "\x07\x1b]777;notify;lh;approval waiting (parser)\x07";
        assert_eq!(asked(plain(Some("parser")), 1), [named]);
        // A name cannot end the body early: no extra `;`, and ESC and BEL come out as escapes, so
        // the sequence has one BEL, its own.
        let escaped = "\x07\x1b]777;notify;lh;approval waiting (a,b\\u{1b}\\u{7}c)\x07";
        assert_eq!(asked(plain(Some("a;b\x1b\x07c")), 1), [escaped]);
        let tmux = "\x07\x1bPtmux;\x1b\x1b]777;notify;lh;approval waiting (abcd1234)\x07\x1b\\";
        assert_eq!(asked(notifying(None, true, true), 1), [tmux]);
        let all = asked(notifying(None, true, true), 1).concat() + &asked(plain(None), 1).concat();
        assert!(!all.contains("curl") && !all.contains("secret"));
        // Off: nothing at all, not even the bell.
        assert_eq!(asked(notifying(None, false, true), 2), ["", ""]);
    }

    #[test]
    fn only_a_long_live_turn_notifies_with_its_outcome_once() {
        let parser = |notify, tmux| notifying(Some("parser"), notify, tmux);
        for (result, outcome) in [
            (Ok(Outcome::Completed), "turn completed"),
            (Err(Error::new("Cancelled")), "turn cancelled"),
            (Err(Error::new("WorkerFailed")), "turn failed"),
            (Ok(Outcome::ApprovalRequired), "approval required"),
        ] {
            for ms in [0, 9_999, 10_000] {
                let mut ui = parser(true, false);
                finish(&mut ui, result.clone(), ms);
                let expected = if ms < 10_000 {
                    String::new()
                } else {
                    format!("\x07\x1b]777;notify;lh;{outcome} (parser)\x07")
                };
                assert_eq!(ui.take_notification(), expected);
                ui.finished(&result);
                let again = ui.take_notification();
                assert_eq!(again, "", "status/finalization never rings again");
            }
        }
        let mut ui = parser(true, true);
        finish(&mut ui, Ok(Outcome::Completed), 10_000);
        let tmux = "\x07\x1bPtmux;\x1b\x1b]777;notify;lh;turn completed (parser)\x07\x1b\\";
        assert_eq!(ui.take_notification(), tmux);
        let mut ui = parser(true, false);
        ui.ask(&secret_call(), None, WHY, ui.clock.now());
        assert!(ui.take_notification().contains("approval waiting"));
        finish(&mut ui, Ok(Outcome::ApprovalRequired), 10_000);
        let again = ui.take_notification();
        assert_eq!(again, "", "approval already announced itself");
        let mut ui = parser(false, false);
        finish(&mut ui, Ok(Outcome::Completed), 10_000);
        assert_eq!(ui.take_notification(), "", "disabled includes the bell");
    }

    #[test]
    fn a_long_approval_wraps_under_its_own_rows_and_keeps_its_text() {
        let mut ui = wide(20);
        // Plain text with a wide letter: kept as it is, never as escape bytes; a newline starts a
        // row that hangs under `? `.
        let command = "echo \u{4e16}\u{754c}\nsecond line that is long";
        ui.ask(&shell(command), None, WHY, Instant::now());
        let rows = pins(&ui, 40);
        let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
        // The command's rows: the newline's row hangs, and a row longer than
        // the width wraps, still hanging.
        let hung = ["? echo \u{4e16}\u{754c}", "  second line that", "  is long"];
        assert_eq!(rows[at..at + 3], hung);
        // Every row of the question, before the screen's height decides how many the strip shows:
        // nothing is lost but the width's breaks, and the keys are the last row of it.
        let all = texts(&ui.question_rows(19, None));
        assert_eq!(all[0], "? echo \u{4e16}\u{754c}");
        assert!(all.last().unwrap().starts_with("y runs it once"));
        let rebuilt: String = (all[..(all.len() - 1)].iter())
            .map(|row| {
                row.strip_prefix("? ")
                    .or_else(|| row.strip_prefix("  "))
                    .unwrap_or(row)
            })
            .collect();
        // The rows are the command's, but for the spaces the width broke at.
        let text = |text: &str| -> String { text.split_whitespace().collect() };
        assert!(text(&rebuilt).starts_with(&text("echo \u{4e16}\u{754c}second line that is long")));
        assert!(rebuilt.contains("timeout 1s"));
        assert!(text(&rebuilt).ends_with(&text(WHY)));
        assert_eq!(ui.core.approval_lines().last().unwrap().text(), WHY);
    }

    #[test]
    fn approvals_queue_in_order_and_name_the_child_that_asks() {
        let start = Instant::now();
        let mut ui = state();
        // Explicit authority targets: two questions in the same run.
        let first = lh_runtime::question(0, 0, &shell("first"), None, WHY.into());
        ui.ask_display(first, start);
        let child = Some("w".into());
        let second = lh_runtime::question(1, 0, &shell("second"), child, WHY.into());
        ui.ask_display(second, start);
        let shown = |ui: &State| {
            let rows = pins(ui, 10);
            let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
            rows[at..at + 2].to_vec()
        };
        assert_eq!(shown(&ui)[0], "? first");
        let later = start + Duration::from_secs(1);
        assert_eq!(ui.answer(&yes(), later), Action::None);
        present(&mut ui, 80, 10);
        let allowed = Some(ui.answer(&yes(), later));
        assert_eq!(allowed, answer(0, 0, Approval::AllowOnce));
        assert_eq!(
            shown(&ui)[0],
            "? first",
            "HTTP completion cannot remove the approval"
        );
        assert_eq!(
            ui.answer(&yes(), later),
            Action::None,
            "the answer is in flight"
        );
        ui.resolved(0, 0, later);
        // The successor needs its own flushed frame, and says which child asks.
        let successor = ["? second", "  child w · via /bin/sh -c · timeout 1s"];
        assert_eq!(shown(&ui), successor);
        assert!(matches!(ui.answer(&yes(), later), Action::None));
        let after = later + Duration::from_secs(1);
        present(&mut ui, 80, 10);
        let allowed = Some(ui.answer(&yes(), after));
        assert_eq!(allowed, answer(0, 1, Approval::AllowOnce));
        assert!(
            ui.asking(),
            "the successor remains in flight until Resolved"
        );
        ui.resolved(0, 0, after);
        assert!(
            ui.asking(),
            "an obsolete resolution cannot remove the successor"
        );
        assert_eq!(ui.answer(&yes(), after), Action::None);
        ui.resolved(0, 1, after);
        assert!(!ui.asking());
    }

    #[test]
    fn output_is_escaped_and_approval_shows_exact_bytes() {
        let mut ui = state();
        stream(&mut ui, "a\x1b[2J\u{202e}b\tc\n");
        let escaped = ["a\\u{1b}[2J\\u{202e}b    c"];
        let shown = took(&mut ui);
        assert_eq!(
            shown, escaped,
            "escaped pending text is already in the charged window"
        );
        ui.flush();
        assert_eq!(took(&mut ui), escaped);
        let echo = shell("echo \x1b[2J\u{200b}\n\t");
        ui.ask(&echo, None, WHY, Instant::now());
        assert!(
            ui.take().is_empty(),
            "the question stays out of the transcript"
        );
        let Pinned { rows, row, .. } = ui.pinned(10);
        // The command keeps its own newlines, escapes only what must be,
        // and its later rows hang under the `? `.
        let keys =
            "y runs it once · n declines · esc close choices → twice:cancels the turn → twice";
        let question = "? echo \\u{1b}[2J\u{200b}\n      \n  via /bin/sh -c · timeout 1s";
        let question = format!("{question}\n  no shell rule matches: ask\n{keys}");
        assert_eq!(texts(&rows[..5]).join("\n"), question);
        assert_eq!(row, 6, "the caret stays on the prompt");
        ui.answered();
        assert!(ui.take().is_empty());
        assert_eq!(
            pins(&ui, 10)[..2],
            ["", &*ui.rule()],
            "no hint while the turn runs"
        );
        // Too tall for half the terminal: the strip keeps its first row and
        // its keys, and the transcript is left as it was.
        ui.answered();
        ui.local.height = 6;
        let cat = shell_call("two", "cat", &["ssh", "-T", "box 1"], Some("list"));
        ui.ask(&cat, None, WHY, Instant::now());
        assert!(
            ui.take().is_empty(),
            "a question never joins the transcript"
        );
        let Pinned { rows, row, .. } = ui.pinned(6);
        let shown = texts(&rows);
        // The command, then the keys: the details between them are what a
        // screen this short gives up, and the command's row says so.
        assert!(shown[0].starts_with("? cat"), "{shown:?}");
        assert!(
            shown[0].ends_with("2 more rows · v shows the whole call"),
            "{shown:?}"
        );
        assert_eq!(shown[1], keys, "{shown:?}");
        assert_eq!(rows[row].text(), "", "and the prompt keeps its row");
    }

    #[test]
    fn the_banner_is_the_first_rows_of_the_log_and_a_small_screen_keeps_it_on_one_row() {
        // A screen with room opens on the logo, three rows tall, with the
        // program, the session and its launcher on the rows beside it.
        let mut ui = state();
        ui.meta.name = Some("parser".into());
        ui.meta.id = "k7m2x9qd".into();
        replay(&mut ui, &[text(Role::User, "go")]);
        let (a, b) = ("\u{2584}\u{2588}", "\u{2584}\u{2588}\u{2588}\u{2588}");
        let c = "\u{2584}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}";
        let head = [
            String::new(),
            format!("      {a}    {a}  lever harness v0.0.0"),
            format!("    {b}  {b}  session parser \u{b7} k7m2x9qd"),
            format!("  {c}{c}  shell bash -c"),
            String::new(),
        ];
        assert_eq!(texts(&ui.local.head), head);
        assert_eq!(took(&mut ui), ["go"]);
        // A small screen: the facts are the same; the name's glyphs are the logo, and one
        // row holds the program, the session and its launcher. Name and launcher need 43
        // cells with the logo, the gap and the two cells at each side; 42 keeps them on one
        // row at the left edge.
        ui.local.width = 42;
        replay(&mut ui, &[]);
        let row = format!("{} · parser · k7m2x9qd · shell bash -c", lh_host::NAME);
        assert_eq!(texts(&ui.local.head), [row.clone(), String::new()]);
        // A screen too short shows it too, however wide it is.
        (ui.local.width, ui.local.height) = (80, 11);
        ui.view.core.banner(&mut ui.view.local, &PROGRAM);
        assert_eq!(texts(&ui.local.head), [row, String::new()]);
        // An unnamed session shows its id alone, and the transcript's first
        // row is flush under the blank row the head carries.
        let mut ui = state();
        ui.meta.id = "k7m2x9qd".into();
        replay(&mut ui, &[]);
        assert_eq!(
            texts(&ui.local.head)[2],
            format!("    {b}  {b}  session k7m2x9qd")
        );
        ui.user("again");
        assert_eq!(took(&mut ui), ["again"], "one blank row, not two");
    }

    /// Each row the frame draws fits the width it is drawn at, at the widths a terminal is used
    /// at: the rules are never shorter than what they carry, and no row runs past the edge.
    #[test]
    fn every_row_fits_the_width_it_is_drawn_at() {
        let long = "a prompt long enough to wrap several times at forty columns, \
                    ending in one word that is far too long for any of them: \
                    supercalifragilisticexpialidocious-supercalifragilisticexpialidocious";
        for width in [40, 80, 120] {
            let mut ui = wide(width);
            ui.local.height = 24;
            ui.meta.name = Some("a session name long enough to ask for the badge's room".into());
            ui.meta.http = true;
            ui.meta.compact_at = Some(200_000);
            ui.message = "a status message that runs on, because an error's does".into();
            ui.usage.last = Some(usage(120_000, 3_000));
            let explore = child("explore-the-repository-for-the-flag-never-read", true);
            ui.agents = vec![explore];
            ui.local.scroll = 3;
            ui.prompt.text = long.into();
            ui.prompt.cursor = long.len();
            ui.user(long);
            ui.note("a note that is also long enough to need more than forty columns of room");
            ui.begin();
            ui.stream(Style::Plain, long);
            let list = "\n\n- a list row that runs on and on and on and on\n";
            ui.stream(Style::Plain, list);
            let fit = |rows: &[Line], what: &str| {
                for text in texts(rows) {
                    let cells = columns(&text);
                    assert!(
                        cells <= width,
                        "{what} row {text:?} is {cells} cells at {width}"
                    );
                }
            };
            fit(&ui.local.head, "head");
            fit(&ui.tail(), "tail");
            let limit = ui.local.limit();
            fit(&lh_front::grid::rows(ui.core.window(), limit), "body");
            // A rule fills the full terminal width; painting owns the
            // terminal's last-column behavior.
            assert_eq!(columns(&ui.rule()), limit, "top rule");
            let bottom = ui.view.core.bottom_rule(limit).text();
            assert_eq!(columns(&bottom), limit, "bottom rule");
            let (rows, row, column) = pin(&ui, 24);
            fit(&rows, "input");
            assert!(row < rows.len(), "the cursor's row is drawn");
            assert!(column < width, "the cursor is inside the frame");
            // The picker takes the same width, whatever it lists.
            let mut listed = wide(width);
            listed.local.height = 24;
            press(&mut listed, "/");
            fit(&listed.pinned(24).rows, "picker");
        }
    }

    #[test]
    fn live_area_fits_the_terminal_and_status_reports_usage() {
        let mut ui = wide(20);
        ui.prompt.set("line\n".repeat(30));
        let (rows, row, column) = pin(&ui, 8);
        assert_eq!(rows.len(), 8, "the cap, the rules, and the status line");
        assert_eq!((row, column), (5, 0), "the cursor's row is inside the cap");
        assert!(rows.iter().all(|line| columns(&line.text()) <= 20));
        ui.meta.compact_at = Some(10_000);
        ui.usage.add(Some(usage(1000, 100)), Some(0.0012));
        assert_eq!(status(&ui, 80), "fast · 1.1k/10k ctx · $0.002");
        // The name leaves the status line for the end of the bottom rule.
        ui.meta.name = Some("parser".into());
        assert_eq!(status(&ui, 80), "fast · 1.1k/10k ctx · $0.002");
        let bottom = ui.view.core.bottom_rule(ui.local.limit()).text();
        assert!(bottom.contains(" parser "), "{bottom}");
        assert!(
            bottom.ends_with("───") && bottom.starts_with('─'),
            "{bottom}"
        );
        assert_eq!(status(&ui, 9), "1.1k/10k ", "no name on the line");
        ui.meta.name = None;
        ui.meta.head = "work high".into();
        ui.activity = Some("working");
        ui.meta.http = true;
        let narrow = "1.1k/10k ctx · $0.002 · HTTP allowed";
        assert_eq!(
            status(&ui, 41),
            narrow,
            "a narrow line drops the cost before the facts"
        );
        let line = ui.view.core.status(30, ui.local.pick.is_some());
        assert!(spans(&line).ends_with("|Secondary: · |Accent:HTTP allowed"));
        assert_eq!(line.text(), "1.1k/10k ctx · HTTP allowed");
        assert_eq!(status(&ui, 4), "HTTP");
        ui.local.width = 80;
        ui.user("hi");
        let rate = |tokens, ms| {
            let measured = false;
            Some(Rate {
                tokens,
                ms,
                measured,
            })
        };
        let priced = |(prompt, completion), cost, encode, decode| Attempt {
            usage: Some(usage(prompt, completion)),
            cost_usd_estimate: Some(cost),
            timings: Some(Speed { encode, decode }),
            ..Attempt::default()
        };
        begin(&mut ui);
        // One decode rate measured over the stream, one the server's own.
        let first = priced((850, 5), 0.00085, rate(800, 1000), None);
        let output_ms = Some([0, 1000]);
        attempt(&mut ui, Attempt { output_ms, ..first });
        attempt(&mut ui, priced((0, 2495), 0.005, None, rate(4, 500)));
        say(&mut ui, text(Role::Assistant, "ok"));
        finish(&mut ui, Ok(Outcome::Completed), 3240);
        // No reply reported a cache read, so the part is left out entirely.
        let end = "3.2s · 850 in, 2.5k out · 800/s enc, ~5.3/s dec · $0.01";
        assert_eq!(took(&mut ui), ["hi", "", "ok", end]);
        // Only turns are set apart.
        ui.user("again");
        begin(&mut ui);
        finish(&mut ui, Err(Error::new("Timeout")), 75_000);
        assert_eq!(took(&mut ui), ["", "again", "failed: Timeout · 1m15s"]);
        // A reply's outer blank lines go; runs of them inside become one.
        stream(&mut ui, "\n\na\n\n\n\nb\n\n");
        // It reported no usage: context and cost are unknown. The durable
        // message, not an empty placeholder, is completion's text authority.
        attempt(&mut ui, Attempt::default());
        say(&mut ui, text(Role::Assistant, "\n\na\n\n\n\nb\n\n"));
        assert_eq!(took(&mut ui), ["a", "", "b"]);
        working(&mut ui);
        // A turn runs: the phase stays in the top rule. Missing usage hides
        // context, but preserves the known spend as a lower bound.
        assert_eq!(status(&ui, 80), "work high · ≥ $0.01 · HTTP allowed");
        ui.clock.advance(Duration::from_secs(75));
        ui.prompt.set(String::new());
        assert!(
            ui.tail().is_empty(),
            "the phase is the top rule's, not a row"
        );
        assert!(ui.rule().contains("⡠ requested 1m15s"));
        assert_eq!(pins(&ui, 10)[2], "", "the busy prompt is blank");
        // A reported cache read shows in the end of turn line, with the
        // prompt it breaks down.
        let mut ui = state();
        let (mut used, mut cached) = (usage(1000, 100), Attempt::default());
        used.cached_tokens = Some(700);
        cached.usage = Some(used);
        attempt(&mut ui, cached);
        say(&mut ui, text(Role::Assistant, "ok"));
        finish(&mut ui, Ok(Outcome::Completed), 1200);
        let end = ["ok", "1.2s · 1k in, 100 out, 70% cached"];
        assert_eq!(
            took(&mut ui),
            end,
            "the cached part sits with the prompt it breaks down"
        );
    }

    #[test]
    fn alt_up_and_alt_down_scroll_the_prompt_and_keep_the_cursor() {
        let mut ui = wide(20);
        ui.prompt.set("one\ntwo\nthree\nfour\nfive\nsix".into());
        // The prompt holds more rows than the three it is given: the window
        // follows the cursor, which sits at the end.
        let at = ui.prompt.text.len();
        let shown = |ui: &State| {
            let (rows, _, _, above, total) = ui.core.prompt_rows(ui.local.limit(), 3);
            format!("{} {above}/{total}", texts(&rows).join("|"))
        };
        assert_eq!(shown(&ui), "four|five|six 3/6");
        // Alt-Up walks it back a row at a time, and the cursor stays put.
        ui.key(alt(Code::Up));
        assert_eq!(shown(&ui), "three|four|five 2/6");
        assert_eq!(ui.prompt.cursor, at, "the cursor stays");
        // Alt-Down comes back, and never past the rows that fit.
        for _ in 0..8 {
            ui.key(alt(Code::Down));
        }
        assert_eq!(shown(&ui), "four|five|six 3/6");
    }

    #[test]
    fn ctrl_p_opens_the_commands_over_the_typed_text_where_tab_fills_and_enter_runs() {
        let mut ui = state();
        ui.prompt.set("look at this session".into());
        assert_eq!(control(&mut ui, 'p'), Action::None);
        // The text stays, and every command is listed: what is typed after
        // the key is what filters it, and nothing is typed yet.
        assert_eq!(ui.prompt.text, "look at this session");
        let rows = listed(&ui);
        // The count closes the list and says every command matches, and the
        // rows above it hold the ones its window fits.
        assert_eq!(rows.last().unwrap(), &format!("{0}/{0}", entries().count()));
        assert!(
            rows.iter().any(|row| row.contains("session [TEXT]")),
            "{rows:?}"
        );
        // Ctrl+P still steps a list that is open.
        let mut ui = state();
        ui.prompt.set("/".into());
        press(&mut ui, "n");
        assert!(ui.local.pick.is_some(), "typing the slash opens the list");
        let chosen = |ui: &State| listed(ui).iter().position(|row| row.starts_with("› "));
        control(&mut ui, 'n');
        control(&mut ui, 'n');
        let low = chosen(&ui).unwrap();
        // ctrl+p moves the choice up while a list is open, and does not
        // replace that list with the palette.
        assert_eq!(control(&mut ui, 'p'), Action::None);
        assert!(chosen(&ui).unwrap() < low, "ctrl+p steps the list up");
        assert_eq!(ui.local.pick.as_ref().unwrap().kind, Kind::Command);
        // Typing after the key filters the list; Tab fills the prompt where the cursor is
        // and runs nothing: the words are the user's to change before they run.
        let open = |ui: &mut State| {
            ui.prompt.set("look at ".into());
            control(ui, 'p');
            press(ui, "h")
        };
        let mut ui = state();
        open(&mut ui);
        assert!(listed(&ui).iter().any(|row| row.contains("help")));
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "look at /help");
        assert!(ui.local.pick.is_none());
        // Enter runs the command it names; the letters that filtered the
        // list leave with it.
        open(&mut ui);
        assert_eq!(press(&mut ui, "\r"), run("help", None));
        assert_eq!(
            ui.prompt.text, "look at ",
            "the draft is as it was before the palette opened"
        );
    }

    #[test]
    fn an_alias_runs_the_command_it_names_and_shows_in_the_palette() {
        let aliased = |set: &str, keys: &str| {
            let mut ui = state();
            ui.prompt.set(set.into());
            let map = BTreeMap::from([("s".to_owned(), "session".to_owned())]);
            ui.core.aliases = lh_core::command::Aliases::new(&map).unwrap();
            let action = press(&mut ui, keys);
            (ui, action)
        };
        // Typed, an alias runs the command it stands for.
        assert_eq!(aliased("/s plan", "\r").1, run("session", Some("plan")));
        // One canonical row groups the alias; there is no duplicate command row.
        let rows = listed(&aliased("", "/s").0);
        let row = |row: &String| row.contains("session [TEXT]") && row.contains("aliases: s");
        assert!(rows.iter().any(row), "{rows:?}");
        // Tab completes the alias, and gives it the space its argument takes.
        let (ui, action) = aliased("/s", "\t");
        assert_eq!((action, &*ui.prompt.text), (Action::None, "/s "));
    }

    #[test]
    fn help_has_effective_keys_and_wraps_only_in_the_frame() {
        let mut ui = wide(100);
        ui.help();
        let rows = took(&mut ui);
        let enter = concat!(
            "enter  list.pick: take and run choice → ",
            "prompt.send: send message or send queued messages now"
        );
        assert!(rows.iter().any(|row| row == enter));
        let stays =
            |row: &String| row.starts_with("/archive  ") && row.ends_with("their files stay");
        assert!(rows.iter().any(stays));
        let gone =
            |row: &String| row.starts_with("/delete  ") && row.ends_with("their files are gone");
        assert!(rows.iter().any(gone));
        let before = ui.core.window().to_vec();
        ui.frame(24, 24);
        assert_eq!(
            ui.core.window(),
            before.as_slice(),
            "resize does not rewrite logical help"
        );
    }

    #[test]
    fn a_commands_words_are_status_only_and_go_alone() {
        let mut ui = state();
        ui.said("name fixed");
        assert_eq!(ui.message, "name fixed");
        assert!(took(&mut ui).is_empty(), "the words are no history");
        // Saying more adds to the same words, which then go together.
        ui.said("and again");
        assert_eq!(ui.message, "name fixed; and again");
        ui.clock.advance(SAID);
        assert!(ui.expired());
        assert!(ui.message.is_empty());
        // Words said after a failure leave it on the line when they go.
        ui.fail(&Error::new("InputLimit"));
        ui.said("name fixed");
        assert_eq!(ui.message, "InputLimit; name fixed");
        ui.clock.advance(SAID);
        assert!(ui.expired());
        assert_eq!(ui.message, "InputLimit");
    }

    #[test]
    fn a_switch_clears_the_old_views_status_and_list() {
        let mut ui = state();
        ui.message = "FileNotFound".into();
        ui.compacting = true;
        ui.local.pick = Some(Pick::new(Kind::Command, "/he", items(&["/help"], ""), "he"));
        let help = parse("help", &lh_core::command::Aliases::default()).unwrap();
        ui.local.confirm("run it?".into(), help);
        ui.prompt.remember("a prompt of the old session");
        ui.prompt.set("a draft".into());
        ui.view.apply(lh_core::AuthorityEvent::Recorded {
            at: 1,
            record: lh_core::wire::Recorded::Started { at_ms: 0 },
        });
        assert!(ui.view.state().turn.busy, "the old view's turn is busy");
        ui.select();
        assert!(
            !ui.view.state().turn.busy
                && ui.activity.is_none()
                && ui.since.is_none()
                && !ui.following
        );
        // Nothing of the old session's view: its error, its compaction, its
        // list, and its question.
        assert_eq!(ui.message, "");
        assert!(!ui.compacting && ui.local.pick.is_none());
        assert!(ui.local.confirm.is_none());
        // The draft stays, and the old session's prompt is not history here.
        assert_eq!(ui.prompt.text, "a draft");
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "a draft");
    }

    #[test]
    fn a_done_ends_a_turn_this_view_was_not_following() {
        let mut ui = wide(60);
        ui.activity = Some("working");
        assert!(!ui.following);
        ui.followed(
            Event::Record(Record::done(&Ok(Outcome::Completed), 1000)),
            0,
        );
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn a_turn_another_view_runs_shows_as_running_until_it_ends() {
        let mut ui = wide(60);
        // A followed `Started` with no `Done` is a turn another view runs,
        // timed from the clock the record carries.
        let started = |ui: &State| Event::Record(begun(ui.clock.wall_ms()));
        let done = || Event::Record(Record::done(&Ok(Outcome::Completed), 1000));
        ui.followed(started(&ui), 0);
        assert_eq!(ui.activity, Some("working"));
        assert!(ui.following);
        ui.clock.advance(Duration::from_secs(75));
        // The turn shows as work in the top rule, timed from its own record:
        // this view never saw the request it made.
        assert_eq!(ui.phase().unwrap(), "⡠ working 1m15s");
        ui.update(Event::Requested);
        assert_eq!(ui.phase().unwrap(), "⡠ requested 1m15s");
        // A record that does not end it leaves it running.
        say(&mut ui, text(Role::Assistant, "hi"));
        assert!(ui.following);
        // Its own `Done` ends it, and so does a writer that died.
        ui.followed(done(), 0);
        assert_eq!((ui.activity, ui.following), (None, false));
        ui.followed(started(&ui), 0);
        assert!(ui.following);
        ui.unfollowed();
        assert_eq!(ui.activity, None);
        // A turn that ends in the same read never shows as running.
        ui.followed(started(&ui), 0);
        ui.followed(done(), 0);
        assert_eq!((ui.activity, ui.following), (None, false));
        // A log that ends in a `Started` shows it as running here too.
        let (now, records) = (ui.clock.moment(), [begun(ui.clock.wall_ms())]);
        seed_log(
            &mut ui.view.core,
            &mut ui.view.local,
            &records,
            now,
            Some(now),
        );
        assert_eq!((ui.activity, ui.following), (Some("working"), true));
        // A log that does not ends whatever was running.
        seed_log(&mut ui.view.core, &mut ui.view.local, &[], now, None);
        assert!(!ui.following);
    }

    #[test]
    fn durations_cut_to_their_unit() {
        let at = |ms| Duration::from_millis(ms);
        assert_eq!(duration(at(59_960), true), "59.9s");
        assert_eq!(duration(at(59_960), false), "59s");
        assert_eq!(duration(at(75_000), true), "1m15s");
        assert_eq!(duration(at(3_725_000), false), "1h02m05s");
    }

    #[test]
    fn a_dropped_reply_says_so_and_its_retry_shows_whole_and_left_out_thinking_is_noted_once() {
        let mut ui = wide(40);
        stream(&mut ui, "half\n");
        assert_eq!(took(&mut ui), ["half"]);
        ui.update(Event::Dropped);
        assert!(!holds(&ui, "half"));
        stream(&mut ui, "whole\n");
        say(&mut ui, text(Role::Assistant, "whole"));
        assert_eq!(took(&mut ui), ["dropped: the retry starts over", "whole"]);
        // Thinking left out is noted once per change.
        for (unsent_thinking, live) in [(0, true), (1, true), (1, true), (2, false), (3, true)] {
            // A replayed record sets the count without a note.
            ui.replaying = !live;
            attempt(&mut ui, tried(|it| it.unsent_thinking = unsent_thinking));
            ui.replaying = false;
        }
        let mut notes = took(&mut ui);
        notes.retain(|line| line.starts_with("thinking"));
        let sent = |replies: &str| format!("thinking from {replies} is no longer sent");
        assert_eq!(notes, [sent("1 reply"), sent("3 replies")]);
    }
    #[test]
    fn a_compaction_is_a_turn_with_its_own_activity_and_a_failed_one_ends_it() {
        let compacted = |ui: &mut State, removed, error: Option<&str>| {
            let failure = lh_core::record::Failure {
                error: error.map(Into::into),
                detail: error.map(|_| "File too large".into()),
                at: None,
            };
            ui.update(Event::Compacted { removed, failure });
        };
        let mut ui = state();
        ui.user("hi");
        ui.take();
        ui.begin();
        ui.update(Event::Compacting);
        stream(&mut ui, "summary\n");
        assert_eq!(ui.activity, Some("compacting"), "text keeps the activity");
        compacted(&mut ui, 1, None);
        assert_eq!(ui.activity, Some("working"));
        let shown = ["", COMPACTING, "summary", "compacted: 1 message removed"];
        assert_eq!(took(&mut ui), shown);
        // A failed compaction ends its activity without promising rollback.
        let mut ui = state();
        ui.begin();
        ui.update(Event::Compacting);
        compacted(&mut ui, 0, Some("IoError"));
        assert!(!ui.compacting);
        assert_eq!(ui.activity, Some("working"));
        let rows = took(&mut ui);
        assert!(has(&rows, "compaction failed: IoError") && has(&rows, "File too large"));
        assert!(!rows.iter().any(|row| row.contains("nothing changed")));
    }

    #[test]
    fn the_top_rule_counts_the_prompt_rows_out_of_sight_and_a_count_moves_only_the_cursor() {
        let mut ui = wide(60);
        ui.prompt.set("a\nb\nc\nd\ne\nf\ng\nh".into());
        let rows = pins(&ui, 10);
        let rule = &rows[1];
        assert_eq!(columns(rule), ui.local.limit());
        assert!(
            rule.contains("─ \u{2191} 3 more ─"),
            "three rows above: {rule}"
        );
        assert!(rule.ends_with('─'), "the rule still ends the row: {rule}");
        // No prompt row stands for another: only text and the cursor's row.
        assert!(rows[2..5].iter().all(|row| !row.contains('\u{2191}')));
        // A phase keeps a rule cell between it and the counts.
        working(&mut ui);
        let rule = &pins(&ui, 10)[1];
        let phase = ui.phase().expect("the turn's phase");
        assert!(
            rule.contains(&format!("─── {phase} ─")),
            "a rule cell stands between the phase and the count: {rule:?}"
        );
        assert!(rule.contains("↑ 3"), "{rule}");
        // A count moves the cursor in the prompt and never the transcript,
        // which is scrolled back.
        let mut ui = wide(60);
        ui.local.height = 10;
        ui.prompt
            .set((1..=12).map(|n| format!("line {n}\n")).collect());
        (ui.local.scroll, ui.local.scroll_max) = (2, 2);
        // The cursor at the end hides the rows above it: the top count is the
        // prompt's start, and the bottom count is its end.
        for (top, to) in [(true, 0), (false, ui.prompt.text.len())] {
            let count = at(&ui, Click::Jump(top));
            assert_eq!(click(&mut ui, count), None);
            assert_eq!(ui.prompt.cursor, to, "the count leaps to the prompt's edge");
            assert_eq!(ui.local.scroll, 2, "the transcript stays where it was");
        }
    }

    #[test]
    fn a_count_keeps_the_middle_and_gives_up_its_word_on_a_tight_row() {
        // The two rules of a frame whose prompt hides rows above and under
        // the cursor, with the counts on them, and the column of each count.
        let counts = |width, name: &str| {
            let mut ui = wide(width);
            ui.meta.name = Some(name.into());
            working(&mut ui);
            ui.prompt
                .set((1..=12).map(|n| format!("line {n}\n")).collect());
            // A cursor in the middle of the prompt hides rows on both sides.
            ui.prompt.cursor = ui.prompt.text.len() / 2;
            let rows = pins(&ui, 9);
            let find = |glyph: char| {
                let row = rows.iter().find(|row| row.contains(glyph)).cloned();
                let row = row.unwrap_or_else(|| panic!("no count {glyph}: {rows:?}"));
                let x = row.chars().position(|cell| cell == glyph).unwrap();
                (row, x)
            };
            let ((above, x), (below, y)) = (find('\u{2191}'), find('\u{2193}'));
            assert_eq!(x, y, "one column: {above:?} {below:?}");
            (ui.local.limit(), above, below, x)
        };
        // A roomy row: the word stays, and both counts stand on the middle.
        let (limit, above, _, x) = counts(80, "parser");
        assert!(above.contains("\u{2191} 3 more"), "{above:?}");
        // The glyph is one cell into ` ↑ N more `, whose middle is the row's.
        assert_eq!(x - 1 + 5, limit / 2, "on the middle: {above:?}");
        // A name that needs the cells the word would take: both counts drop
        // it, give the name every one of its cells, and stay in one column.
        let (_, above, below, _) = counts(60, "interface-vs8keh-abc");
        assert!(
            !above.contains("more") && !below.contains("more"),
            "{above:?} {below:?}"
        );
        assert!(below.contains("interface-vs8keh-abc"), "{below:?}");
    }

    #[test]
    fn a_press_on_a_row_with_no_target_holds_what_the_drag_crosses() {
        let mut ui = wide(40);
        ui.local.height = 10;
        let rows: String = (0..4).map(|n| format!("row {n}\n")).collect();
        stream(&mut ui, &rows);
        ui.take();
        // Nothing on a transcript row acts, so a drag there is the reader's;
        // the session's name does act, so a drag there is not.
        assert_eq!(ui.hit(2, 0, ui.local.height), None);
        // `at` gives the row first, then the column.
        let (row, column) = at(&ui, Click::Session);
        let hit = ui.hit(column, row, ui.local.height);
        assert_eq!(hit, Some(Click::Session), "the name acts");
        let mouse = |code, column, row| Mouse { code, column, row };
        let press = mouse(Code::Click, 0, 0);
        let drag = mouse(Code::Drag, 6, 2);
        let release = mouse(Code::Release, 6, 2);
        // A drag and a release act on no row of the frame.
        assert_eq!(ui.mouse(&drag, ui.clock.now()), None);
        assert_eq!(ui.mouse(&release, ui.clock.now()), None);
        assert!(ui.local.selection.is_none(), "a drag alone holds nothing");
        ui.local.hold(&press);
        ui.local.drag(&drag);
        let (start, end) = ((0, 0), (2, 6));
        let held = Some(Selection { start, end });
        assert_eq!(ui.local.selection, held);
        // A release ends it, and the frame draws none of it again.
        assert_eq!(ui.mouse(&release, ui.clock.now()), None);
        assert_eq!(ui.local.released(), held);
        assert!(ui.local.selection.is_none());
        assert_eq!(ui.local.released(), None, "the release is taken once");
    }

    #[test]
    fn the_empty_prompt_shows_no_placeholder_and_a_newline_row_has_no_indent() {
        let mut ui = state();
        let (rows, row, column) = pin(&ui, 10);
        assert_eq!(rows[2].text(), "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        let prompt = |ui: &State| ui.pinned(10).rows[2].text();
        press(&mut ui, "hi");
        assert_eq!(prompt(&ui), "hi");
        press(&mut ui, "\x08\x08");
        assert_eq!(prompt(&ui), "", "erasing brings the blank prompt back");
        press(&mut ui, "hi\r");
        assert_eq!(prompt(&ui), "", "a sent prompt is blank again");
        ui.note("a note");
        assert_eq!(took(&mut ui), ["a note"]);
        let rows = pins(&ui, 10);
        let rule = ui.rule();
        // The bottom rule sets the status off from the input, and carries the
        // session's name.
        let bottom = &rows[3];
        assert!(
            bottom.ends_with("───") && bottom.starts_with('─'),
            "{bottom}"
        );
        assert_eq!(rows[..4], ["", rule.as_str(), "", bottom.as_str()]);
        assert!(rows[4].starts_with("fast"), "{}", rows[4]);
        // A newline row has no indent.
        let mut ui = state();
        ui.prompt.set("ab\ncd".into());
        let (rows, row, column) = pin(&ui, 10);
        assert_eq!(texts(&rows[2..4]), ["ab", "cd"]);
        assert_eq!((row, column), (3, 2), "the cursor is on the unindented row");
        ui.user("ab\ncd");
        assert_eq!(
            took(&mut ui),
            ["ab", "cd"],
            "the sent rows match the live rows"
        );
    }

    #[test]
    fn rewind_returns_the_prompt_and_keeps_the_draft() {
        let mut ui = state();
        press(&mut ui, "draft");
        ui.rewound(2, "earlier".into());
        assert_eq!(ui.prompt.text, "earlier");
        let note = "rewound 2 prompts; the model no longer sees them";
        assert_eq!(ui.message, note);
        assert!(took(&mut ui).is_empty(), "a command is no history row");
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "draft");
    }

    #[test]
    fn a_view_call_shows_its_file_or_why_it_has_none() {
        let mut ui = state();
        let mut reply = text(Role::Assistant, "");
        for id in ["a", "b", "c"] {
            let arguments = format!(r#"{{"command":"{id}","view":true}}"#);
            reply.tool_calls.push(ToolCall::shell(id.into(), arguments));
        }
        let result = |id: &str, error: Option<&str>| {
            let result = ToolResult {
                error: error.map(Into::into),
                ..exited(Some(0), None)
            };
            tool(id, result, "exit 0")
        };
        let mut viewed = result("a", None);
        viewed.files = vec![lh_core::media::Media {
            kind: lh_core::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "a".repeat(64),
            name: None,
        }];
        // The last lost its file to the user: it shows no reason.
        let messages = [
            text(Role::User, "q"),
            reply,
            viewed,
            result("b", Some("stdout was empty")),
            result("c", None),
        ];
        replay(&mut ui, &messages[..1]);
        ui.core.open_block("a");
        for message in &messages[1..] {
            say(&mut ui, message.clone());
        }
        let lines = took(&mut ui);
        let line = |command: &str| lines.iter().find(|l| l.starts_with(command)).unwrap();
        assert!(
            line(" ├ $ a").contains("image/png 1x1, 10 bytes"),
            "{lines:?}"
        );
        assert!(line(" ├ $ b").contains("no file: stdout was empty"));
        assert!(!line(" └ $ c").contains("no file"));
        // A refusal in a conversation that holds files says how to fix it.
        let refused = Error::new("HttpStatus").with(Fact::Status(400));
        finish(&mut ui, Err(refused.clone()), 0);
        let hint = "the conversation holds files: ctrl-g removes them";
        assert!(!took(&mut ui).iter().any(|l| l == hint));
        finish(&mut ui, Err(refused.with(Fact::Files("/s".into()))), 0);
        assert!(took(&mut ui).iter().any(|l| l == hint));
    }

    fn framed(ui: &State) -> (Vec<Line>, Vec<String>, usize, usize) {
        let rows = ui.pinned(24).rows;
        let shown = texts(&rows);
        let top = shown.iter().position(|row| row.starts_with('\u{2500}'));
        let bottom = shown.iter().rposition(|row| row.ends_with("───"));
        let (top, bottom) = (top.expect("the top rule"), bottom.expect("the bottom rule"));
        (rows, shown, top, bottom)
    }

    /// The input's frame is the accent: both rules, the phase in the top one, and the session's
    /// name in its own style at the bottom rule's end. The words between keep the foreground
    /// color, however loud the frame around them.
    #[test]
    fn every_input_frame_row_is_accent_and_the_typed_text_keeps_the_foreground() {
        let mut ui = wide(60);
        ui.meta.name = Some("parser".into());
        requested(&mut ui);
        ui.prompt.set("typed".into());
        let (rows, shown, top, bottom) = framed(&ui);
        // One blank row sets the block off, then the frame: rule, prompt,
        // rule, status line.
        assert_eq!((top, bottom), (1, 3), "{shown:?}");
        assert_eq!(spans(&rows[top]), format!("Accent:{}", shown[top]));
        let phase = ui.phase().expect("the turn's phase");
        assert!(shown[top].contains(&phase), "the phase is the rule's");
        // The bottom rule's badge keeps the name's own style; the cells
        // around it are the frame's.
        let badge: Vec<_> = rows[bottom].0[..3]
            .iter()
            .map(|(style, _)| *style)
            .collect();
        assert_eq!(badge, [Style::Accent, Style::Name, Style::Accent]);
        assert_eq!(rows[bottom].0[1].1, " parser ");
        // The accent stops at the frame: the status line is not part of it.
        assert_ne!(rows[bottom + 1].0[0].0, Style::Accent);
        ui.local.width = 40;
        ui.prompt.set("two\nlines".into());
        let (rows, shown, _, _) = framed(&ui);
        for row in ["two", "lines"] {
            let at = shown.iter().position(|text| text == row);
            let at = at.unwrap_or_else(|| panic!("no {row:?} row: {shown:?}"));
            assert_eq!(
                spans(&rows[at]),
                format!("Plain:{row}"),
                "the prompt is not the frame's: {shown:?}"
            );
        }
    }

    /// Only the prompt's own rows stand between the two rules: the question, the children and
    /// the way back from a scroll are the strip above them. The picker opens under the bottom
    /// rule, and the status line stays the last row.
    #[test]
    fn only_input_is_between_the_rules_and_the_picker_renders_under_them() {
        let mut ui = wide(60);
        ui.local.height = 24;
        ui.agents = vec![child("parent/review", true)];
        (ui.local.scroll, ui.local.scroll_max) = (2, 2);
        requested(&mut ui);
        ui.prompt.set("two\nlines".into());
        let (rows, shown, top, bottom) = framed(&ui);
        assert_eq!(shown[top + 1..bottom], ["two", "lines"], "{shown:?}");
        let prompt = (top + 1..bottom).all(|at| quiet_in(&rows[at], Style::Plain));
        assert!(
            prompt,
            "the rows between the rules are the prompt's: {shown:?}"
        );
        // The strip sits above the top rule, the status line under the bottom.
        assert_eq!(top, 2, "{shown:?}");
        assert_eq!(
            shown[0], "\u{280b} review \u{b7} generating",
            "the child's row"
        );
        assert_eq!(
            shown[top - 1],
            "↓ latest message · ctrl+down",
            "the way back is a piece of its own, not a row of the frame"
        );
        assert!(
            quiet_in(&rows[top - 1], Style::Badge),
            "the piece fills its own background behind the foreground's words"
        );
        assert_eq!(bottom + 1, shown.len() - 1, "the status line is last");
        assert!(shown[bottom + 1].starts_with("fast"), "{shown:?}");
        let mut ui = wide(60);
        ui.local.height = 24;
        press(&mut ui, "/");
        let (_, shown, _, bottom) = framed(&ui);
        let under = shown[bottom + 1].starts_with('\u{203a}');
        assert!(under, "the list opens under the rule: {shown:?}");
        let last = shown.len() - 1;
        assert!(bottom + 1 < last, "the picker has rows: {shown:?}");
        assert!(shown[last].starts_with("fast"), "the status line is last");
        // The count that closes the list is the row above the status line.
        let digits = |text: &str| text.chars().all(|ch| ch.is_ascii_digit());
        let count = shown[last - 1].split_once('/');
        let count = count.is_some_and(|(a, b)| digits(a) && digits(b));
        assert!(count, "the list ends with its count: {shown:?}");
    }

    /// A running turn says so in the top rule's phase: the status line keeps
    /// the facts and no key hint of its own.
    #[test]
    fn the_status_line_names_no_key_and_no_price_without_rates() {
        let mut ui = state();
        ui.meta.http = true;
        assert_eq!(status(&ui, 80), "fast \u{b7} HTTP allowed");
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        assert_eq!(status(&ui, 80), "fast \u{b7} HTTP allowed");
        assert!(!status(&ui, 80).contains("ctrl-c"));
        finish(&mut ui, Ok(Outcome::Completed), 10);
        assert_eq!(status(&ui, 80), "fast \u{b7} HTTP allowed");
        // A profile with no rates shows no price, even when the provider
        // reported one.
        ui.meta.cost = false;
        let mut used = usage(1000, 100);
        used.cost_usd = Some(0.42);
        ui.usage.add(Some(used), None);
        let line = status(&ui, 80);
        let unpriced = "fast \u{b7} 1.1k ctx \u{b7} HTTP allowed";
        assert_eq!(line, unpriced, "no price line without the profile's rates");
        ui.meta.cost = true;
        let priced = "fast \u{b7} 1.1k ctx \u{b7} $0.42 \u{b7} HTTP allowed";
        assert_eq!(status(&ui, 80), priced);
    }
    /// A host-timed probe of the portable projection, since the portable crate cannot read a
    /// clock: the measured frame must paint the rows, not an empty state.
    #[test]
    #[ignore = "measurement, not a gate"]
    fn ten_megabytes_fold_and_grid_frame() {
        use lh_core::time::Moment;
        let text = "word ".repeat(200);
        let records: Vec<_> = (0..5_000)
            .flat_map(|_| [rec(Role::User, &text), rec(Role::Assistant, &text)])
            .collect();
        let mut core = Core::default();
        let start = std::time::Instant::now();
        let chunk = folded(&core, &records);
        let fold = start.elapsed();
        core.prepend(chunk, 0);
        let mut local = Local::default();
        (local.width, local.height) = (160, 50);
        let start = std::time::Instant::now();
        let frame = core.frame(&mut local, Moment::default(), &Program::default());
        assert!(
            frame.rows.iter().any(|line| line.text().contains("word")),
            "measurement must paint content"
        );
        let grid = grid_frame(frame);
        std::hint::black_box(&grid);
        let frame = start.elapsed();
        let rows = core.body.len();
        eprintln!("10 MB input: fold {fold:?}, grid frame {frame:?}, {rows} retained rows");
        assert!(frame < std::time::Duration::from_millis(16));
    }
}
