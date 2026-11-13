//! The controller, driven the way a surface drives it: occurrences in,
//! intents and screens out.
use super::common::*;
use lh_core::{
    model::Effort,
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
    app::{App, Intent, Occurrence, Origin},
    command::Focus,
    page::lines::Env,
};
use std::sync::Arc;

const ME: &str = "00000000000000aa";
const DAY_MS: u64 = 86_400_000;

fn origin() -> Origin {
    Origin {
        directory: "/work".into(),
        auto: false,
        started_unix_ms: 10 * DAY_MS,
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
    let [status, _] = asking("pending");
    app.handle(status, 0);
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
fn a_lost_connection_is_asked_for_again_ever_later_and_the_draft_stays() {
    let mut app = following();

    assert_eq!(app.handle(Occurrence::Lost(None), 0), [Intent::Connect]);
    assert!(text(&mut app).contains("the connection to lh is gone: connecting again"));

    // Nothing leaves the draft while nobody would take it.
    kind(&mut app, "keep me");
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("keep me"));
    assert!(text(&mut app).contains("not sent: there is no connection to lh yet"));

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
    let prompt = || {
        Intent::Send(Up::Prompt {
            session: "root".into(),
            key: 1,
            text: "did it arrive".into(),
        })
    };
    assert_eq!(enter(&mut app), [prompt()]);

    app.handle(Occurrence::Lost(None), 0);
    let found = app.handle(Occurrence::Found, 10);
    assert_eq!(
        found,
        [
            Intent::Send(Up::Watch),
            Intent::Send(Up::Subscribe {
                session: "root".into()
            }),
            prompt(),
        ]
    );
    assert!(!text(&mut app).contains("connection"));

    // Once the session has the prompt, another loss sends nothing again.
    app.handle(head(0), 10);
    let input = serde_json::json!({"type":"input","id":1,"client":ME,"key":1,"text":"did it arrive","at_ms":0});
    app.handle(recorded(0, input), 10);
    app.handle(Occurrence::Lost(None), 20);
    assert_eq!(
        app.handle(Occurrence::Found, 30),
        [
            Intent::Send(Up::Watch),
            Intent::Send(Up::Subscribe {
                session: "root".into()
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

fn set(key: u64, name: Option<&str>, effort: Option<Effort>) -> Vec<Intent> {
    vec![Intent::Send(Up::Set {
        session: "root".into(),
        key,
        name: name.map(str::to_owned),
        effort,
    })]
}

fn rewind(key: u64, to: u64) -> Vec<Intent> {
    vec![Intent::Send(Up::Rewind {
        session: "root".into(),
        key,
        to,
    })]
}

#[test]
fn a_slash_on_an_empty_draft_is_a_command_and_its_name_and_a_space_ask_its_argument() {
    let mut app = following();

    kind(&mut app, "/");
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).starts_with("─ commands ─"));

    kind(&mut app, "compact ");
    assert!(text(&mut app).starts_with("─ compact · summarize the context now"));

    kind(&mut app, "the tests");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Compact {
            session: "root".into(),
            key: 1,
            focus: Some("the tests".into()),
        })]
    );
    assert_eq!(app.focus(), Focus::Composer);

    // In a draft that has begun, a slash is text.
    kind(&mut app, "a/");
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(enter(&mut app).len(), 1);

    // The palette is one chord away from there too, and no focus is none.
    kind(&mut app, "kept");
    press(&mut app, control('p'));
    kind(&mut app, "compact");
    enter(&mut app);
    let compact = |key| {
        vec![Intent::Send(Up::Compact {
            session: "root".into(),
            key,
            focus: None,
        })]
    };
    assert_eq!(enter(&mut app), compact(3));

    // The draft was never touched.
    assert!(text(&mut app).contains("kept"));
}

#[test]
fn escape_goes_back_one_stage_and_then_closes() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "name");
    press(&mut app, Key::new(Code::Tab));
    assert!(text(&mut app).starts_with("─ name ─"));

    press(&mut app, Key::new(Code::Esc));
    assert!(text(&mut app).starts_with("─ commands ─"));

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    // A paste in the menu is typed there, and a command that is not
    // there is not run.
    press(&mut app, control('p'));
    app.handle(Occurrence::Paste("nothing like it".into()), 0);
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
}

#[test]
fn a_name_and_an_effort_are_set_from_the_palette() {
    let mut app = following();

    kind(&mut app, "/name ");
    kind(&mut app, "review");
    assert_eq!(enter(&mut app), set(1, Some("review"), None));

    // The name it has is there to change, and none takes it away.
    let glance = Glance {
        name: Some("review".into()),
        profile: "p".into(),
        model: "m".into(),
        effort: Some(Effort::Low),
        ..Glance::default()
    };
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
        }),
        0,
    );
    kind(&mut app, "/name ");
    assert!(text(&mut app).contains("\nreview"));
    for _ in 0..6 {
        press(&mut app, Key::new(Code::Backspace));
    }
    assert_eq!(enter(&mut app), set(2, Some(""), None));

    kind(&mut app, "/effort ");
    let low = text(&mut app);
    let low = low.lines().find(|line| line.starts_with("low")).unwrap();
    assert!(low.ends_with("now"));

    kind(&mut app, "hi");
    assert_eq!(enter(&mut app), set(3, None, Some(Effort::High)));
    assert_eq!(app.focus(), Focus::Composer);

    // The border says the effort that is in force.
    assert!(text(&mut app).contains(" p · m · low ─"));
}

#[test]
fn a_rewind_from_the_history_is_confirmed_and_gives_a_prompt_back() {
    let mut app = talked();
    press(&mut app, Key::new(Code::Esc));

    // The cursor moves on what was drawn. On a reply: it is the last
    // thing kept.
    text(&mut app);
    kind(&mut app, "ggj");
    assert!(press(&mut app, char('r')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).contains("back to here"));

    // Escape leaves everything as it was.
    assert!(press(&mut app, Key::new(Code::Esc)).is_empty());
    assert_eq!(app.focus(), Focus::History);

    press(&mut app, char('r'));
    assert_eq!(enter(&mut app), rewind(1, 2));

    // On a prompt: to before it.
    kind(&mut app, "gg");
    press(&mut app, char('r'));
    assert!(text(&mut app).contains("back to before this prompt"));
    assert_eq!(enter(&mut app), rewind(2, 0));

    // The prompt comes back when the session has gone back, not before.
    assert_eq!(app.focus(), Focus::History);
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 0})),
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(enter(&mut app).len(), 1, "the draft holds the prompt");

    // From the rewind itself: forward again, to the last of what it left.
    press(&mut app, Key::new(Code::Esc));
    text(&mut app);
    kind(&mut app, "gg");
    press(&mut app, char('r'));
    assert_eq!(enter(&mut app), rewind(4, 6));
}

#[test]
fn a_rewind_from_the_palette_lists_the_prompts_and_a_refusal_gives_nothing_back() {
    let mut app = talked();

    kind(&mut app, "/rewind ");
    let listed = text(&mut app);
    let listed: Vec<&str> = listed.lines().skip(2).take(2).collect();
    assert_eq!(listed, ["two", "one"]);

    press(&mut app, Key::new(Code::Down));
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("back to before this prompt"));
    assert_eq!(enter(&mut app), rewind(1, 0));

    let refused = Event::Refused {
        client: ME.into(),
        key: 1,
        error: "SessionBusy".into(),
    };
    app.handle(event(refused), 0);
    assert!(text(&mut app).contains("not done: SessionBusy"));

    // Somebody else's rewind is not this person's prompt.
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 0})),
        0,
    );
    assert!(enter(&mut app).is_empty(), "the draft is empty");

    // With no prompt to go back to, no menu is offered.
    let mut empty = following();
    kind(&mut empty, "/rewind ");
    assert_eq!(empty.focus(), Focus::Composer);
    assert!(text(&mut empty).contains("there is no prompt to go back to yet"));
}

#[test]
fn a_denial_may_say_what_to_do_instead() {
    let mut app = following();
    let deny = |call: &str, note: Option<&str>| {
        vec![Intent::Send(Up::Answer {
            session: "root".into(),
            call: call.into(),
            approval: Approval::Deny,
            note: note.map(str::to_owned),
        })]
    };

    ask(&mut app, "c1");
    assert!(press(&mut app, char('e')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    kind(&mut app, "use rg");
    assert_eq!(enter(&mut app), deny("c1", Some("use rg")));
    assert_eq!(app.focus(), Focus::Composer);

    // Without words it is a plain denial.
    ask(&mut app, "c2");
    press(&mut app, char('e'));
    assert_eq!(enter(&mut app), deny("c2", None));

    // A question that goes away takes the words for it along.
    ask(&mut app, "c3");
    press(&mut app, char('e'));
    kind(&mut app, "too late");
    app.handle(event(Event::Status(None)), 0);
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_question_waits_for_an_open_menu_and_then_takes_no_key_typed_before_it() {
    let mut app = following();
    press(&mut app, control('p'));

    assert!(ask(&mut app, "c1").is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    // The keys typed into the menu are the menu's.
    kind(&mut app, "y");
    assert_eq!(app.focus(), Focus::Menu);

    assert_eq!(press(&mut app, Key::new(Code::Esc)), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
}

#[test]
fn help_lists_every_key_by_where_it_is_one() {
    let mut app = following();
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, char('?'));

    let all = text(&mut app);
    assert!(all.starts_with("─ keys ─"));
    assert!(all.contains("send the draft") && all.contains("in the draft"));

    kind(&mut app, "question deny");
    let left = text(&mut app);
    let left: Vec<&str> = left.lines().skip(2).filter(|row| !row.is_empty()).collect();
    assert_eq!(left.len(), 2);
    assert!(left[0].starts_with("deny") && left[0].ends_with('n'));
    assert!(left[1].ends_with('e'));

    // What is chosen there runs, when it can: nothing is asked now.
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::History);
}

/// Stop means clear, cancel, or ask to leave, depending on what is here.
mod stopping;

/// History commands select prompts, not wrapped lines or call details.
mod navigation;

/// All-fold commands keep a usable selection while details change.
mod folding;

/// Feedback expires on the same clock the surface uses to paint.
mod notices;

/// One screen shows one session, and the others stay as they were left.
mod sessions;

/// Session transitions notify only when the person is looking away.
mod notifying;

/// Screen titles name the shown session and the same needs as the border.
mod titles;

/// Mouse reports act on the last screen without stealing approval keys.
mod mouse;

/// Copying opens only a temporary layout and bounds the resulting clipboard text.
mod copying;
