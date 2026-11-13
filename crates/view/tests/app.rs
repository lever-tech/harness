//! The controller, driven the way a surface drives it: occurrences in,
//! intents and screens out.
mod common;
use common::*;
use lh_core::{
    policy::Approval,
    status::{Phase, Status},
};
use lh_front::Line;
use lh_front::keys::{Code, Key};
use lh_session::{
    machine::Live,
    protocol::{Down, Event, Glance, Up},
    record::Record,
    roster::Brief,
};
use lh_view::{
    app::{App, Intent, Occurrence},
    command::Focus,
    page::lines::Env,
};
use std::sync::Arc;

const ME: &str = "00000000000000aa";

fn app() -> App {
    App::new("root".into(), ME.into(), Env::default(), 60, 18).unwrap()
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
    })
}

/// An app that follows an empty session.
fn following() -> App {
    let mut app = app();

    app.open();
    app.handle(head(0), 0);
    app
}

fn press(app: &mut App, key: Key) -> Vec<Intent> {
    app.handle(Occurrence::Key(key), 0)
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

fn kind(app: &mut App, text: &str) {
    for ch in text.chars() {
        assert!(press(app, char(ch)).is_empty());
    }
}

fn text(app: &mut App) -> String {
    let lines: Vec<String> = app.screen(0).lines.iter().map(Line::text).collect();

    lines.join("\n")
}

fn asking(call: &str) -> [Occurrence; 2] {
    let status = Status {
        run: 1,
        phase: Phase::Approval,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: 0,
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
        event(Event::Status(Some(status))),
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

#[test]
fn it_opens_by_watching_and_following_once() {
    let mut app = app();
    let session = || "root".to_owned();

    assert_eq!(
        app.open(),
        [
            Intent::Send(Up::Watch),
            Intent::Send(Up::Subscribe { session: session() })
        ]
    );

    // Nothing is asked twice while the first answer is on its way.
    assert!(press(&mut app, char('x')).is_empty());
}

#[test]
fn enter_sends_the_draft_under_a_key_that_only_grows() {
    let mut app = following();

    assert!(press(&mut app, Key::new(Code::Enter)).is_empty());

    kind(&mut app, "one");
    let prompt = |key, text: &str| {
        vec![Intent::Send(Up::Prompt {
            session: "root".into(),
            key,
            text: text.into(),
        })]
    };
    assert_eq!(press(&mut app, Key::new(Code::Enter)), prompt(1, "one"));
    assert!(!text(&mut app).contains("one"));

    kind(&mut app, "two");
    assert_eq!(press(&mut app, Key::new(Code::Enter)), prompt(2, "two"));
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
fn a_refused_prompt_comes_back_unless_another_was_begun() {
    let refused = |client: &str, key| {
        event(Event::Refused {
            client: client.into(),
            key,
            error: "QueueFull".into(),
        })
    };

    let mut app = following();
    kind(&mut app, "first");
    press(&mut app, Key::new(Code::Enter));

    // Somebody else's refusal is not ours.
    app.handle(refused("00000000000000bb", 1), 0);
    assert!(!text(&mut app).contains("first"));

    app.handle(refused(ME, 1), 0);
    let shown = text(&mut app);
    assert!(shown.contains("first"));
    assert!(shown.contains("not sent: QueueFull"));

    // A draft begun meanwhile is kept, and the refusal still shows.
    let mut app = following();
    kind(&mut app, "first");
    press(&mut app, Key::new(Code::Enter));
    kind(&mut app, "next");
    app.handle(refused(ME, 1), 0);
    let shown = text(&mut app);
    assert!(shown.contains("next") && !shown.contains("first"));
    assert!(shown.contains("not sent: QueueFull"));
}

#[test]
fn a_new_question_takes_the_keys_and_none_typed_before_it() {
    let mut app = following();
    kind(&mut app, "y");

    assert_eq!(ask(&mut app, "c1"), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert!(text(&mut app).contains("y allow · n deny · esc later"));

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
    press(&mut app, Key::parse("alt+]").unwrap());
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
fn a_question_put_off_is_come_back_to_from_the_draft_and_the_history() {
    let mut app = following();
    let waiting = Key::parse("alt+]").unwrap();

    // With nothing asked there is nothing to come back to.
    press(&mut app, waiting);
    assert_eq!(app.focus(), Focus::Composer);

    ask(&mut app, "c1");
    press(&mut app, Key::new(Code::Esc));
    assert!(text(&mut app).contains("alt+] answer"));

    press(&mut app, waiting);
    assert_eq!(app.focus(), Focus::Question);

    // Put off again, it gives the keys back to where they were.
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::History);
    assert!(text(&mut app).contains("] a answer"));

    press(&mut app, char(']'));
    press(&mut app, char('a'));
    assert_eq!(app.focus(), Focus::Question);

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::History);
}

#[test]
fn a_question_that_goes_away_gives_the_keys_back() {
    let mut app = following();
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::History);

    ask(&mut app, "c1");
    assert_eq!(app.focus(), Focus::Question);

    app.handle(event(Event::Status(None)), 0);
    assert_eq!(app.focus(), Focus::History);
}

#[test]
fn stop_and_quit_are_reachable_from_the_draft_and_the_history() {
    let mut app = following();
    let stop = vec![Intent::Send(Up::Stop {
        session: "root".into(),
    })];

    assert_eq!(press(&mut app, control('c')), stop);
    assert_eq!(press(&mut app, control('q')), [Intent::Quit]);

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(press(&mut app, control('c')), stop);
    assert_eq!(press(&mut app, char('q')), [Intent::Quit]);
}

#[test]
fn a_lost_connection_says_so_and_the_next_key_leaves() {
    let mut app = following();

    assert!(app.handle(Occurrence::Lost, 0).is_empty());
    assert!(text(&mut app).contains("the connection to lh is gone"));
    assert_eq!(press(&mut app, char('x')), [Intent::Quit]);
}

#[test]
fn what_is_before_the_window_is_read_one_page_at_a_time() {
    let record = |value| Arc::new(serde_json::from_value::<Record>(value).unwrap());
    let read = |tag| {
        vec![Intent::Send(Up::Read {
            tag,
            session: "root".into(),
            from: 0,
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
    assert_eq!(app.handle(head(4), 0), read(1));
    assert!(press(&mut app, char('x')).is_empty());

    // An answer to a question not asked changes nothing.
    assert!(app.handle(page(7), 0).is_empty());
    assert!(!text(&mut app).contains("general kenobi"));

    assert!(app.handle(page(1), 0).is_empty());
    assert!(text(&mut app).contains("general kenobi"));
}

#[test]
fn the_screen_is_as_tall_as_asked_with_the_caret_in_the_draft() {
    let mut app = following();
    kind(&mut app, "hi");

    let screen = app.screen(0);
    assert_eq!(screen.lines.len(), 18);
    assert_eq!(screen.caret, Some((17, 2)));

    // In the history there is no caret.
    press(&mut app, Key::new(Code::Esc));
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
fn the_sessions_beneath_stand_in_one_line() {
    let brief = |id: &str, phase| Brief {
        id: id.into(),
        name: None,
        profile: "p".into(),
        model: "m".into(),
        turns: 1,
        usage: Default::default(),
        active_ms: 0,
        phase,
        ended: None,
        seen: None,
        fault: None,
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

    assert!(text(&mut app).contains("agents: dev requested · dev/test idle"));
    assert!(!text(&mut app).contains("other"));
}
