//! The controller, driven the way a surface drives it: occurrences in,
//! intents and screens out.
use super::common::*;
use lh_client::{
    protocol::{Down, Event, Glance, Launch, Live, Offer, Runtime, Up},
    record::Record,
    roster::Brief,
};
use lh_core::time::Wall;
use lh_core::{
    argv::{InputMode, Shell},
    model::Effort,
    policy::Approval,
    status::{Phase, Status},
};
use lh_front::Line;
use lh_front::keys::{Code, Key, MouseKind};
use lh_tui::{
    app::{App, Intent, Occurrence, Origin},
    keys::{Keymap, PENDING_MS},
};
use lh_view::{
    command::{Focus, Way},
    page::lines::Env,
};
use std::collections::BTreeMap;
use std::sync::Arc;

const ME: &str = "00000000000000aa";
const DAY_MS: u64 = 86_400_000;

fn origin() -> Origin {
    Origin {
        directory: "/work".into(),
        shells: Vec::new(),
        auto: false,
        program: String::new(),
        status: {
            use lh_front::border::{Part::*, Status};

            Status {
                left: vec![Cost, Context, Agents, Asks, Running, Plan],
                right: vec![Phase, Profile, Model, Effort, Cache, Zoom],
            }
        },
        picks: Default::default(),
        started_unix_ms: Wall::from_millis(10 * DAY_MS),
        remote: false,
    }
}

fn app() -> App {
    App::new("root".into(), ME.into(), origin(), Env::default(), 60, 18).unwrap()
}

fn event(event: Event) -> Occurrence {
    Occurrence::Down(Down::Event {
        session: "root".into(),
        event,
    })
}

fn head(next: u64) -> Occurrence {
    event(Event::Head {
        next,
        glance: Box::new(Glance::default()),
        status: None,
        // What an owner of this build says of a session at rest: neither can
        // warm nor a shell that takes a target.
        runtime: Runtime {
            can_warm: Some(false),
            moving_shells: Some(Vec::new()),
            ..Runtime::default()
        },
        catchup: Vec::new(),
    })
}

/// What a client asks once it follows a session: the files that session's
/// profile gives to send along.
fn files(tag: u64) -> Intent {
    Intent::Send(Up::Loadable {
        tag,
        profile: String::new(),
    })
}

/// A shell as a profile names it: what its commands run through, and the
/// directory and the reader the profile leaves as they are.
fn shell(name: &str, words: &[&str]) -> Shell {
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();

    Shell {
        name: name.into(),
        launcher: words.try_into().unwrap(),
        cwd: None,
        input: InputMode::Arg,
        env: BTreeMap::new(),
    }
}

/// An app that follows an empty session.
fn following() -> App {
    let mut app = app();

    app.open();
    app.handle(head(0), 0);
    app
}

/// A key as a binding names it.
fn key(binding: &str) -> Key {
    Key::read(binding).unwrap()
}

/// A map that binds a key sequence no default table spends.
fn overridden(binding: &str, command: &str) -> Keymap {
    let overrides = BTreeMap::from([(binding.to_owned(), command.to_owned())]);

    Keymap::with_overrides(&overrides).unwrap()
}

/// What a key asks of the surface at `now_ms`. That the person pressed it
/// is told too, and is its own test's matter.
fn press_at(app: &mut App, key: Key, now_ms: u64) -> Vec<Intent> {
    asked(app.handle(Occurrence::Key(key), now_ms))
}

/// What a key asks of the surface, at the start of the clock. A gesture
/// whose meaning is its timing is given its own moment with `press_at`.
fn press(app: &mut App, key: Key) -> Vec<Intent> {
    press_at(app, key, 0)
}

/// A pointer click on a surface cell: the button down and up in the same
/// place, as a terminal reports one.
fn click_at(app: &mut App, column: u16, row: u16, now: u64) -> Vec<Intent> {
    let down = app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column,
            row,
        },
        now,
    );
    let up = app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Release,
            column,
            row,
        },
        now,
    );

    asked(down.into_iter().chain(up).collect())
}

/// A pointer click on the clock the tests share.
fn click(app: &mut App, column: u16, row: u16) -> Vec<Intent> {
    click_at(app, column, row, 0)
}

/// Intents without what only tells the owner's journal.
fn asked(mut intents: Vec<Intent>) -> Vec<Intent> {
    intents.retain(|intent| !matches!(intent, Intent::Send(Up::Did { .. })));
    intents
}

/// What the journal was told by `intents`.
fn did(intents: &[Intent]) -> Vec<(&str, &str)> {
    let told = intents.iter().filter_map(|intent| match intent {
        Intent::Send(Up::Did { session, what }) => Some((session.as_str(), what.as_str())),
        _ => None,
    });

    told.collect()
}

#[test]
fn what_the_person_does_here_is_told_and_how_they_read_and_type_is_not() {
    let mut app = following();
    let key = |app: &mut App, key| app.handle(Occurrence::Key(key), 0);

    // Typing, a line break, a clear and moving about are not told.
    for typed in [
        char('a'),
        control('j'),
        control('u'),
        Key::new(Code::PageUp),
    ] {
        assert!(did(&key(&mut app, typed)).is_empty());
    }

    // A command is, by its name or by what the help calls it, from a key
    // and from the palette alike.
    assert_eq!(did(&key(&mut app, control('t'))), [("root", "zoom")]);

    // A lone `esc` is how a person reads; twice it opens the timeline, and
    // that is told.
    assert!(did(&key(&mut app, Key::new(Code::Esc))).is_empty());
    assert_eq!(
        did(&key(&mut app, Key::new(Code::Esc))),
        [("root", "timeline")]
    );

    assert_eq!(did(&key(&mut app, char('/'))), [("root", "every command")]);
    for typed in "zoom".chars() {
        assert!(did(&key(&mut app, char(typed))).is_empty());
    }
    assert_eq!(
        did(&key(&mut app, Key::new(Code::Enter))),
        [("root", "zoom")]
    );

    // And so is another session coming on screen.
    sessions::known(
        &mut app,
        vec![sessions::brief("root", 2), sessions::brief("other", 1)],
        0,
    );
    key(&mut app, control('s'));
    for typed in "other".chars() {
        key(&mut app, char(typed));
    }
    assert_eq!(
        did(&key(&mut app, Key::new(Code::Enter))),
        [("other", "shown")]
    );
}

/// A second `esc` opens the timeline only when it follows the first closely:
/// the gesture is timing, and nothing else begins it.
#[test]
fn a_second_esc_goes_back_only_when_it_follows_the_first() {
    let esc = |app: &mut App, at: u64| app.handle(Occurrence::Key(Key::new(Code::Esc)), at);
    let other = |app: &mut App, key: Key, at: u64| app.handle(Occurrence::Key(key), at);

    // 400ms apart is still the gesture.
    let mut app = following();
    esc(&mut app, 1_000);
    assert_eq!(did(&esc(&mut app, 1_400)), [("root", "timeline")]);

    // One millisecond more, and the first is over: this one begins afresh.
    let mut app = following();
    esc(&mut app, 1_000);
    assert!(did(&esc(&mut app, 1_401)).is_empty());

    // Any key between them ends it, and so does a clock that went back.
    let mut app = following();
    esc(&mut app, 1_000);
    other(&mut app, Key::new(Code::PageUp), 1_050);
    assert!(did(&esc(&mut app, 1_100)).is_empty());

    let mut app = following();
    esc(&mut app, 1_000);
    assert!(did(&esc(&mut app, 900)).is_empty());

    // An `esc` that closes a menu is no first `esc` either.
    let mut app = following();
    other(&mut app, control('p'), 1_000);
    assert_eq!(app.focus(), Focus::Menu);
    esc(&mut app, 1_100);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(
        did(&esc(&mut app, 1_200)).is_empty(),
        "the menu's own esc began nothing"
    );
}

fn char(ch: char) -> Key {
    Key::new(Code::Char(ch))
}

fn control(ch: char) -> Key {
    Key {
        control: true,
        ..char(ch)
    }
}

fn alt(ch: char) -> Key {
    Key {
        alt: true,
        ..char(ch)
    }
}

/// The next session that needs the person.
fn next_waiting() -> Key {
    Key::parse("alt+.").unwrap()
}

fn kind(app: &mut App, text: &str) {
    for ch in text.chars() {
        assert!(press(app, char(ch)).is_empty());
    }
}

fn text(app: &mut App) -> String {
    let lines: Vec<String> = app.screen(0).lines.iter().map(Line::text).collect();

    lines.join("\n")
}

/// The row a block closes on, as an index into `rows`: the last one the
/// border's rule is drawn on. A menu's border leads with it, and the draft's
/// border is the fill that runs to its right.
fn closes(rows: &[&str]) -> usize {
    rows.iter()
        .rposition(|row| row.contains('─'))
        .expect("a border runs")
}

/// That row: the border of a menu, or of the draft when no menu stands.
fn border(app: &mut App) -> String {
    let screen = text(app);
    let rows: Vec<&str> = screen.lines().collect();

    rows[closes(&rows)].trim_end().to_owned()
}

/// The draft's border at `now_ms`, where what stands on it is timing.
fn border_at(app: &mut App, now_ms: u64) -> String {
    let lines: Vec<String> = app.screen(now_ms).lines.iter().map(Line::text).collect();
    let rows: Vec<&str> = lines.iter().map(String::as_str).collect();

    rows[closes(&rows)].trim_end().to_owned()
}

/// What a menu lists: the rows over its border, without the empty ones.
fn listed(app: &mut App) -> Vec<String> {
    let screen = text(app);
    let rows: Vec<&str> = screen.lines().collect();
    let at = rows.iter().rposition(|row| row.starts_with('─')).unwrap();
    let above = rows[..at].iter().map(|row| row.trim_end().to_owned());

    above.filter(|row| !row.is_empty()).collect()
}

fn asking(call: &str) -> [Occurrence; 2] {
    let status = Status {
        run: 1,
        phase: Phase::Approval,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: Wall::from_millis(0),
        turn_elapsed_ms: 0,
        attempt: 1,
        retry: None,
        call: None,
    };
    let asked = Live::Asked {
        call: call.into(),
        why: "shell asks".into(),
        loads: Vec::new(),
    };

    [
        event(Event::Status {
            status: Some(status),
            runtime: lh_client::protocol::Runtime {
                defers_settings: true,
                ..Default::default()
            },
        }),
        event(Event::Live(asked)),
    ]
}

fn ask(app: &mut App, call: &str) -> Vec<Intent> {
    let mut intents = Vec::new();

    for occurrence in asking(call) {
        intents.extend(app.handle(occurrence, 0));
    }
    intents
}

/// The session is in `phase`, at `call` if any.
fn status(app: &mut App, phase: Phase, call: Option<&str>) {
    let status = Status {
        run: 1,
        phase,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: Wall::from_millis(0),
        turn_elapsed_ms: 0,
        attempt: 1,
        retry: None,
        call: call.map(str::to_owned),
    };

    app.handle(
        event(Event::Status {
            status: Some(status),
            runtime: Default::default(),
        }),
        0,
    );
}

/// What the session states of its own runtime: what it can do, and which of
/// its shells a where moves.
fn states(app: &mut App, runtime: Runtime) {
    states_with(app, None, runtime);
}

/// What the session states of its runtime and of the turn it runs, if any.
fn states_with(app: &mut App, status: Option<Status>, runtime: Runtime) {
    app.handle(event(Event::Status { status, runtime }), 0);
}

/// The profiles the owner lists a person may choose from.
fn profiles(app: &mut App, offers: Vec<Offer>) {
    app.handle(
        Occurrence::Down(Down::Profiles {
            tag: 0,
            profiles: offers,
        }),
        0,
    );
}

/// A session with a frame and a conversation behind it: it can compact, go
/// on and warm, and its shells take a target.
fn can_act(app: &mut App) {
    states(
        app,
        Runtime {
            can_compact: true,
            can_continue: true,
            can_warm: Some(true),
            moving_shells: Some(vec!["shell".into(), "box".into()]),
            ..Runtime::default()
        },
    );
}

/// The owner asks whether `command` may run.
fn ask_to_run(app: &mut App, command: &str) {
    let [_, asked] = asking("c1");

    status(app, Phase::Approval, Some(command));
    app.handle(asked, 0);
}

#[test]
fn it_opens_by_watching_and_following_once() {
    let mut app = app();
    let session = || "root".to_owned();

    assert_eq!(
        app.open(),
        [
            Intent::Send(Up::Watch),
            Intent::Send(Up::Profiles { tag: 0 }),
            Intent::Send(Up::Recall { tag: 1 }),
            Intent::Send(Up::Subscribe {
                session: session(),
                after: None
            })
        ]
    );

    // Nothing is asked twice while the first answer is on its way.
    assert!(press(&mut app, char('x')).is_empty());
}

#[test]
fn a_prompt_of_the_way_in_is_sent_as_if_from_here() {
    let mut app = app();
    app.open();

    let asked = app.begin("go on".into());
    let (session, text) = ("root".to_owned(), "go on".to_owned());

    assert_eq!(
        asked,
        [Intent::Send(Up::Prompt {
            tag: 2,
            session,
            key: 1,
            text,
            load: Vec::new(),
            files: Vec::new(),
        })]
    );
}

#[test]
fn enter_sends_the_draft_under_a_key_that_only_grows() {
    let mut app = following();

    assert!(press(&mut app, Key::new(Code::Enter)).is_empty());

    kind(&mut app, "one");
    let prompt = |tag, key, text: &str| {
        vec![Intent::Send(Up::Prompt {
            tag,
            session: "root".into(),
            key,
            text: text.into(),
            load: Vec::new(),
            files: Vec::new(),
        })]
    };
    assert_eq!(press(&mut app, Key::new(Code::Enter)), prompt(3, 1, "one"));
    assert!(!text(&mut app).contains("one"));

    kind(&mut app, "two");
    assert_eq!(press(&mut app, Key::new(Code::Enter)), prompt(4, 2, "two"));
}

#[test]
fn a_paste_is_text_and_never_sends() {
    let mut app = following();

    let intents = app.handle(Occurrence::Paste("ls\nrm -rf x\n".into()), 0);

    assert!(intents.is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("rm -rf x"));
}

#[test]
fn a_refused_prompt_comes_back_after_what_is_typed_now() {
    let refused = |tag| {
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_client::protocol::WireError::from(&lh_core::Error::new("QueueFull")),
        })
    };

    let mut app = following();
    kind(&mut app, "first");
    press(&mut app, Key::new(Code::Enter));

    // A refusal for another tag is not ours.
    app.handle(refused(99), 0);
    assert!(!text(&mut app).contains("first"));

    app.handle(refused(3), 0);
    let shown = text(&mut app);
    assert!(shown.contains("first"));
    assert!(shown.contains("not sent: QueueFull"));

    // A draft begun meanwhile is kept, and what was refused follows it a
    // blank line below, as one step of the draft's own undo.
    let mut app = following();
    kind(&mut app, "first");
    press(&mut app, Key::new(Code::Enter));
    kind(&mut app, "next");
    app.handle(refused(3), 0);
    let shown = text(&mut app);
    assert!(shown.contains("next") && shown.contains("first"));
    assert!(shown.contains("next\n"));
    assert!(shown.contains("not sent: QueueFull: added after the draft"));

    // Undo takes it back whole, and leaves what was typed.
    press(&mut app, control('z'));
    let shown = text(&mut app);
    assert!(
        shown.contains("next") && !shown.contains("first"),
        "{shown}"
    );
}

#[test]
fn a_prompt_given_back_returns_to_the_draft_after_what_is_typed_now() {
    let input = |id: u64, client: &str, text: &str| {
        let input = serde_json::json!({
            "type": "input", "id": id, "client": client, "key": id, "text": text, "at_ms": 1,
        });

        recorded(id - 1, input)
    };
    let waited = |app: &mut App| {
        app.handle(input(1, ME, "mine"), 0);
        app.handle(input(2, "00000000000000bb", "theirs"), 0);
    };
    let given_back = || {
        recorded(
            2,
            serde_json::json!({"type": "withdrawn", "inputs": [1, 2]}),
        )
    };

    // Only what this client wrote is its to send again.
    let mut app = following();
    waited(&mut app);
    app.handle(given_back(), 0);

    let shown = text(&mut app);
    assert!(shown.contains("mine") && !shown.contains("theirs"));
    // On the draft's border, the notice replaces everything on its right:
    // the session's name does not crowd it off the row.
    let said = shown
        .lines()
        .find(|row| row.contains("not sent"))
        .expect("the word stands on the border");
    assert!(
        said.trim_end()
            .ends_with("not sent, the turn did not end well: back in the draft ─"),
        "{shown}"
    );
    assert!(!said.contains("root"), "{shown}");

    // A draft begun meanwhile is kept, and the prompt follows it: no word
    // typed here is ever taken away.
    let mut app = following();
    waited(&mut app);
    kind(&mut app, "next");
    app.handle(given_back(), 0);

    let shown = text(&mut app);
    assert!(shown.contains("next") && shown.contains("mine"));
    // Said on the draft's border, as much of it as the row holds.
    assert!(shown.contains("added after the"), "{shown}");
}

#[test]
fn a_new_question_takes_the_keys_and_none_typed_before_it() {
    let mut app = following();
    kind(&mut app, "y");

    assert_eq!(ask(&mut app, "c1"), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert!(text(&mut app).contains("y allow n deny esc later"));

    // The same question told again is not a new one.
    assert!(ask(&mut app, "c1").is_empty());

    let answer = |call: &str, approval| {
        vec![Intent::Send(Up::Answer {
            session: "root".into(),
            call: call.into(),
            approval,
            note: None,
        })]
    };
    assert_eq!(
        press(&mut app, char('y')),
        answer("c1", Approval::AllowOnce)
    );
    assert_eq!(app.focus(), Focus::Composer);

    // Answered, it is not come back to while the owner still shows it.
    assert!(!text(&mut app).contains("answer"));
    press(&mut app, next_waiting());
    assert_eq!(app.focus(), Focus::Composer);

    assert_eq!(ask(&mut app, "c2"), [Intent::DiscardInput]);
    assert_eq!(press(&mut app, char('n')), answer("c2", Approval::Deny));
}

#[test]
fn later_answers_nothing_and_a_paste_cannot_answer() {
    let mut app = following();
    ask(&mut app, "c1");

    assert!(app.handle(Occurrence::Paste("y".into()), 0).is_empty());
    assert_eq!(app.focus(), Focus::Question);

    assert!(press(&mut app, Key::new(Code::Esc)).is_empty());
    assert_eq!(app.focus(), Focus::Composer);

    // Outside a question the letter is text again.
    assert!(press(&mut app, char('y')).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_question_put_off_is_come_back_to_from_the_draft() {
    let mut app = following();
    let waiting = next_waiting();

    // With nothing asked there is nothing to come back to.
    press(&mut app, waiting);
    assert_eq!(app.focus(), Focus::Composer);

    ask(&mut app, "c1");
    press(&mut app, Key::new(Code::Esc));
    assert!(text(&mut app).contains("approval deferred"));

    press(&mut app, waiting);
    assert_eq!(app.focus(), Focus::Question);

    // Put off again, it gives the keys back to the draft, where a lone
    // `esc` only begins a gesture.
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("approval deferred"));

    // And the key that waits brings it back once more.
    press(&mut app, waiting);
    assert_eq!(app.focus(), Focus::Question);

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_question_that_goes_away_gives_the_keys_back() {
    let mut app = following();
    assert_eq!(app.focus(), Focus::Composer);

    ask(&mut app, "c1");
    assert_eq!(app.focus(), Focus::Question);

    app.handle(
        event(Event::Status {
            status: None,
            runtime: Default::default(),
        }),
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn stop_and_quit_are_reachable_from_the_draft() {
    let mut app = following();
    let [status, _] = asking("pending");
    app.handle(status, 0);
    let stop = vec![Intent::Send(Up::Stop {
        session: "root".into(),
        children: false,
    })];

    assert_eq!(press(&mut app, control('c')), stop);
    assert_eq!(press(&mut app, control('q')), [Intent::Quit]);

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(press(&mut app, control('c')), stop);
    assert!(press(&mut app, char('q')).is_empty(), "a letter is text");
}

#[test]
fn a_lost_connection_is_asked_for_again_ever_later_and_the_draft_stays() {
    let mut app = following();

    assert_eq!(app.handle(Occurrence::Lost(None), 0), [Intent::Connect]);
    assert!(text(&mut app).contains("the connection to lh is gone: connecting again"));

    // Nothing leaves the draft while nobody would take it.
    kind(&mut app, "keep me");
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("keep me"));
    assert!(text(&mut app).contains("not sent: there is no connection to lh"));

    // Each failed attempt waits twice as long, up to eight seconds.
    let mut now = 10_000;
    for wait in [500, 1_000, 2_000, 4_000, 8_000, 8_000] {
        let failed = Occurrence::Lost(Some("ConnectFailed".into()));
        assert!(app.handle(failed, now).is_empty());
        assert_eq!(app.due(now), Some(now + wait));

        now += wait;
        assert_eq!(app.handle(Occurrence::Due, now), [Intent::Connect]);
    }
    let shown = app
        .screen(now)
        .lines
        .iter()
        .map(Line::text)
        .collect::<Vec<_>>();
    assert!(
        shown
            .join("\n")
            .contains("no connection to lh (ConnectFailed): trying again")
    );
}

#[test]
fn a_connection_found_again_follows_anew_and_sends_the_unanswered_prompt_again() {
    let mut app = following();
    kind(&mut app, "did it arrive");
    let prompt = |tag| {
        Intent::Send(Up::Prompt {
            tag,
            session: "root".into(),
            key: 1,
            text: "did it arrive".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
    };
    assert_eq!(enter(&mut app), [prompt(3)]);

    app.handle(Occurrence::Lost(None), 0);
    let found = app.handle(Occurrence::Found, 10);
    assert_eq!(
        found,
        [
            Intent::Send(Up::Watch),
            Intent::Send(Up::Recall { tag: 4 }),
            Intent::Send(Up::Subscribe {
                session: "root".into(),
                after: Some(0)
            }),
        ]
    );
    assert!(!text(&mut app).contains("connection"));
    assert_eq!(app.handle(head(0), 10)[0], prompt(5));

    // Once the session has the prompt, another loss sends nothing again.
    let input = serde_json::json!({"type":"input","id":1,"client":ME,"key":1,"text":"did it arrive","at_ms":0});
    app.handle(recorded(0, input), 10);
    app.handle(Occurrence::Lost(None), 20);
    assert_eq!(
        app.handle(Occurrence::Found, 30),
        [
            Intent::Send(Up::Watch),
            Intent::Send(Up::Recall { tag: 7 }),
            Intent::Send(Up::Subscribe {
                session: "root".into(),
                after: Some(1)
            }),
        ]
    );
}

#[test]
fn what_is_before_the_window_is_read_one_page_at_a_time() {
    let record = |value| Arc::new(serde_json::from_value::<Record>(value).unwrap());
    let read = |tag| {
        vec![Intent::Send(Up::Read {
            tag,
            session: "root".into(),
            before: 4,
            limit: 4,
        })]
    };
    let page = |tag| {
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 0,
            records: vec![
                record(started(1)),
                record(user("hello there")),
                record(answer("general kenobi")),
                record(done(1)),
            ],
        })
    };

    let mut app = app();
    app.open();

    // The window begins at 4 and shows no turn: the page before it is asked for.
    let mut asked = read(2);
    asked.push(files(3));
    assert_eq!(app.handle(head(4), 0), asked);
    assert!(press(&mut app, char('x')).is_empty());

    // An answer to a question not asked changes nothing.
    assert!(app.handle(page(7), 0).is_empty());
    assert!(!text(&mut app).contains("general kenobi"));

    assert!(app.handle(page(2), 0).is_empty());
    assert!(text(&mut app).contains("general kenobi"));
}

#[test]
fn the_screen_is_as_tall_as_asked_with_the_caret_in_the_draft() {
    let mut app = following();
    kind(&mut app, "hi");

    let screen = app.screen(0);
    assert_eq!(screen.lines.len(), 18);
    assert_eq!(screen.caret, Some((17, 2)));

    // The caret is where the keys are typed: in a menu, in its query.
    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);
    assert_eq!(app.screen(0).caret, Some((17, 0)));

    // At a question nothing is typed, and no caret shows.
    press(&mut app, Key::new(Code::Esc));
    ask(&mut app, "c1");
    assert_eq!(app.focus(), Focus::Question);
    assert_eq!(app.screen(0).caret, None);

    app.handle(
        Occurrence::Resize {
            width: 30,
            height: 6,
        },
        0,
    );
    assert_eq!(app.screen(0).lines.len(), 6);
}

#[test]
fn the_border_counts_the_agents_at_work_and_the_history_names_none_of_them() {
    let brief = |id: &str, phase| Brief {
        phase,
        ..sessions::brief(id, 0)
    };
    let mut app = following();

    app.handle(
        Occurrence::Down(Down::Briefs {
            briefs: vec![
                brief("root", Some(Phase::Requested)),
                brief("root/dev", Some(Phase::Requested)),
                brief("root/dev/test", None),
                brief("other/dev", Some(Phase::Requested)),
            ],
        }),
        0,
    );

    // The border counts those at work; nothing of them is a block of the
    // history.
    let shown = text(&mut app);
    let row = border(&mut app);
    assert!(
        row.starts_with("─ 1 agent at work ") && row.ends_with(" root ─"),
        "{row}"
    );
    assert!(!shown.contains("agents:"));
    assert!(!shown.contains("dev"));
    assert!(!shown.contains("other"));
}

#[test]
fn done_settles_replayed_prompt_so_it_is_not_sent_again() {
    let mut app = following();
    kind(&mut app, "replay me");
    let first = enter(&mut app);
    assert!(
        first
            .iter()
            .any(|intent| matches!(intent, Intent::Send(Up::Prompt { key: 1, .. })))
    );

    // Lose the connection before the input record arrives, then follow the
    // session again.
    app.handle(Occurrence::Lost(None), 1);
    app.handle(Occurrence::Found, 2);
    let replayed = asked(app.handle(head(0), 3));
    let replay_tag = replayed
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Prompt { tag, key: 1, .. }) => Some(*tag),
            _ => None,
        })
        .expect("replayed prompt after reconnect");

    // Daemon deduplicates the replay and replies Down::Done { tag }.
    app.handle(Occurrence::Down(Down::Done { tag: replay_tag }), 4);

    // A subsequent disconnect + reconnect must not replay the settled prompt.
    app.handle(Occurrence::Lost(None), 5);
    app.handle(Occurrence::Found, 6);
    let second = asked(app.handle(head(0), 7));
    assert!(
        !second
            .iter()
            .any(|intent| matches!(intent, Intent::Send(Up::Prompt { .. }))),
        "settled prompt must not be re-sent: {second:?}"
    );
}

/// An app that follows a session of two turns: records 0 to 7.
fn talked() -> App {
    let mut app = following();
    let records = [
        started(1),
        user("one"),
        answer("first"),
        done(1),
        started(2),
        user("two\nlines"),
        answer("second"),
        done(2),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    app
}

fn recorded(seq: u64, record: serde_json::Value) -> Occurrence {
    event(Event::Record {
        seq,
        record: Arc::new(serde_json::from_value::<Record>(record).unwrap()),
    })
}

fn enter(app: &mut App) -> Vec<Intent> {
    press(app, Key::new(Code::Enter))
}

/// What the surface reads as the block at the top of the screen: the
/// palette's `read`, which names it in what it hands the editor.
fn read_here(app: &mut App) -> Option<String> {
    // A key is given the rows of the last screen: it is read once before
    // the menu covers them.
    let _ = app.screen(0);
    press(app, control('p'));
    kind(app, "read");
    let intents = enter(app);

    intents.into_iter().find_map(|intent| match intent {
        Intent::Read(text) => Some(text),
        _ => None,
    })
}

/// A reply is shown a little of it at a time, at the speed it arrives at.
mod reveal;

/// The palette and what a command asks for run through the one menu.
mod menus;

/// A waiting approval is read whole, and reading it answers nothing.
mod reviewing;

/// Stop cancels the turn the owner runs, and leaves the draft alone.
mod stopping;

/// The history scrolls by lines, screens, ends and prompts, and every
/// jump leaves the block it landed on as the one being read.
mod navigation;

/// A fold belongs to its block: zoom and new details do not lose it.
mod folding;

/// Feedback expires on the same clock the surface uses to paint.
mod notices;

/// One screen shows one session, and the others stay as they were left.
mod sessions;

/// A session put away leaves the screen, the list and what was kept of it.
mod archiving;

/// A session deleted leaves the screen, the list, and the disk.
mod deleting;

/// Session transitions notify only when the person is looking away.
mod notifying;

/// Screen titles name the shown session and the same needs as the border.
mod titles;

/// Mouse reports act on the last screen without stealing approval keys.
mod mouse;

/// The last answer is copied as recorded, and read whole in the editor.
mod copying;

/// A drag over the history copies what it crossed, as it was written.
mod select;

/// The draft leaves for the person's editor and comes back whole or not at all.
mod editing;

/// The session's lines in the one menu, read back in full, and the way to one.
mod searching;

/// A draft names files of the owner's mounts, and they go with the prompt.
mod along;

/// Files attached from the clipboard or local disk.
mod attachments;

/// A screen of few rows and columns keeps whole what must be read.
mod tiny;

/// The border says the tree's cost and how full the context is.
mod cost;

/// The prompts of every session, recalled in a draft.
mod recalling;

mod spelling;

/// Warming the provider's cache from the palette.
mod warming;

/// Taking queued prompts back into the draft.
mod withdrawing;

/// Descendant approvals surface in every ancestor's approval queue.
mod approvals;

/// The border says where things are with space, not with marks.
mod border;

/// What stands where: the history's rows are its own, and what waits on the
/// person stands over the draft.
mod layout;

mod drafts;
/// The screen stands on the terminal's own ground; only the person's own
/// selection paints a background, and it is a low-glare palette gray.
mod grounds;

/// Two keys make one command: the first waits on the border for the second.
mod prefix;

/// What the screen's motion asks of the clock: a wake for each time a row
/// that moves paints something else, and none for a row that does not.
mod motion;
