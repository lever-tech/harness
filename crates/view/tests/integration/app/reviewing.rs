//! Reading the whole of a request that waits: the keys it keeps, the rows
//! it takes, and what reading never does.
use super::*;
use lh_core::value::{Id, Kind as ValueKind, Load, Ref};
use lh_front::keys::MouseKind;

/// An app following its session on a screen wide enough for a full line.
pub(super) fn wide() -> App {
    let origin = origin();
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 100, 18).unwrap();

    app.open();
    app.handle(head(0), 0);
    app
}

/// What the screen says at `now_ms`, on the clock it is given.
fn shown(app: &mut App, now_ms: u64) -> String {
    let lines: Vec<String> = app.screen(now_ms).lines.iter().map(Line::text).collect();

    lines.join("\n")
}

/// The row the pane's own first row stands on: an eighteen-row screen gives
/// the draft its border and its line, so sixteen rows stand over it, and the
/// pane takes half of the screen's height at the bound.
const PANE: usize = 7;

/// How many rows the pane reads in, over the draft's border.
const PANE_ROWS: usize = 9;

/// What the pane shows, a row an entry: what the request reads in, from the
/// row it begins on over the draft.
fn pane(app: &mut App) -> Vec<String> {
    let lines = app.screen(0).lines;

    (lines.iter().skip(PANE).take(PANE_ROWS))
        .map(Line::text)
        .collect()
}

/// The key that reads a request whole, as a person presses it.
pub(super) fn reading() -> Key {
    Key::parse("alt+a").expect("a binding")
}

/// One input a call would be given, frozen as the question holds it.
fn given(slot: &str, name: &str, bytes: u64) -> Load {
    Load {
        slot: slot.into(),
        name: name.into(),
        value: Ref {
            id: Id::of(&[7; 32]),
            kind: ValueKind::Bytes,
            bytes,
            media: Some("text/markdown".into()),
            partial: false,
            lines: Some(120),
        },
    }
}

/// The session is asked about the call `id`, which its record holds as the
/// model wrote it, with `arguments` as they were written.
pub(super) fn ask_call(app: &mut App, id: &str, arguments: &str, why: &str, loads: Vec<Load>) {
    let call = serde_json::json!({
        "role": "assistant",
        "tool_calls": [{
            "id": id,
            "type": "function",
            "function": {"name": "shell", "arguments": arguments},
        }],
    });

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, message(call)), 0);
    app.handle(
        event(Event::Live(Live::Asked {
            call: id.into(),
            why: why.into(),
            loads,
        })),
        0,
    );
}

/// Reading the whole request asks for nothing: the keys stay the question's,
/// and only an answer is an answer.
#[test]
fn reading_the_whole_request_answers_nothing() {
    let mut app = following();
    let arguments = r#"{"command":"rm -rf build","store":"out"}"#;
    ask_call(
        &mut app,
        "c1",
        arguments,
        "it writes outside the mount",
        Vec::new(),
    );
    assert_eq!(app.focus(), Focus::Question);

    // Nothing is asked of the owner by opening it, nor by closing it.
    let read = press(&mut app, reading());
    assert!(read.is_empty(), "{read:?}");
    assert_eq!(app.focus(), Focus::Question);

    // The call as it was recorded, its arguments as they were written, and
    // why it is asked: all of it, in the rows the question had.
    let screen = text(&mut app);
    assert_eq!(
        screen.matches("it writes outside the mount").count(),
        1,
        "{screen}"
    );
    assert!(screen.contains("tool · shell"), "{screen}");
    assert!(screen.contains(r#"rm -rf build → "out""#), "{screen}");

    // The keys are still the question's: a letter is its answer.
    let answered = press(&mut app, char('y'));
    assert!(
        matches!(
            answered.first(),
            Some(Intent::Send(Up::Answer {
                approval: Approval::AllowOnce,
                ..
            }))
        ),
        "{answered:?}"
    );

    // And it goes with the question it was reading.
    assert!(!text(&mut app).contains("tool · shell"));
}

/// What a call would be given is frozen in the question, and shows whatever
/// the record holds.
#[test]
fn what_a_request_would_be_given_is_read_with_it() {
    let mut app = wide();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists a mount",
        vec![given("stdin", "notes.md", 4096)],
    );

    assert!(press(&mut app, reading()).is_empty());

    let screen = text(&mut app);
    assert!(
        screen.contains("given · stdin ← notes.md · 4096 bytes · text/markdown · 120 lines"),
        "{screen}"
    );
}

/// A call whose record is not here yet says so rather than nothing: what is
/// not read is not what was asked.
#[test]
fn a_request_whose_record_is_not_here_yet_says_so() {
    let mut app = following();
    app.handle(
        event(Event::Live(Live::Asked {
            call: "c9".into(),
            why: "the policy asks".into(),
            loads: vec![given("stdin", "notes.md", 4096)],
        })),
        0,
    );

    assert!(press(&mut app, reading()).is_empty());

    let screen = text(&mut app);
    assert!(
        screen.contains("the request is not in the session's records yet"),
        "{screen}"
    );
    assert!(!screen.contains("tool · "), "{screen}");
    assert!(screen.contains("given · stdin ← notes.md"), "{screen}");
}

/// The whole request is reachable: a page is the rows that show, and the
/// marks say how much stands beyond them either way.
#[test]
fn a_long_request_and_what_it_would_be_given_are_read_a_page_at_a_time() {
    let mut app = wide();
    let fields: Vec<String> = (1..=40).map(|n| format!("  \"note{n}\": \"x\",")).collect();
    let arguments = format!("{{\n{}\n  \"command\": \"ls\"\n}}", fields.join("\n"));

    ask_call(
        &mut app,
        "c1",
        &arguments,
        "it runs a long one",
        vec![given("stdin", "notes.md", 4096)],
    );

    assert!(press(&mut app, reading()).is_empty());

    let first = text(&mut app);
    assert!(first.contains("\"note1\":"), "{first}");
    assert!(!first.contains("\"note40\":"), "{first}");
    assert!(first.contains("… +"), "more stands beyond: {first}");

    // A page at a time to the end of it: every row of the request is
    // reachable, the last of its arguments too.
    let mut reached = first.clone();
    let mut last = first;
    for _ in 0..12 {
        press(&mut app, Key::new(Code::PageDown));

        let screen = text(&mut app);
        reached.push_str(&screen);
        last = screen;
    }

    assert!(reached.contains("\"command\": \"ls\""), "the last of it");
    assert!(
        last.contains("given · stdin ← notes.md · 4096 bytes · text/markdown · 120 lines"),
        "{last}"
    );
    assert!(last.contains("↑ "), "and how far in it is: {last}");
}

/// A menu takes the query and the list; a question that waits is said under
/// them, with the key that reads it, and neither is taken from the person.
#[test]
fn a_menu_says_what_waits_without_taking_the_query_or_hiding_a_notice() {
    let mut app = following();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );

    press(&mut app, control('p'));
    let screen = text(&mut app);
    assert!(screen.contains("approval waits"), "{screen}");
    assert!(!screen.contains("alt+a review"), "{screen}");

    // What is typed is the query's: it narrows the list, and the question
    // is still said under it. The row this watches stands at the foot,
    // where the list opens.
    assert!(
        text(&mut app).contains("write the draft in your editor"),
        "{}",
        text(&mut app)
    );

    kind(&mut app, "zoom");
    let screen = text(&mut app);
    assert!(screen.contains("zoom"), "{screen}");
    assert!(
        !screen.contains("write the draft in your editor"),
        "{screen}"
    );
    assert!(screen.contains("approval waits"), "{screen}");

    // What the person should read comes before it, and leaves on its own
    // time while the question does not.
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: lh_session::protocol::WireError {
                code: "Error".into(),
                summary: "not done: nope".into(),
                detail: None,
            },
        }),
        1_000,
    );

    let screen = shown(&mut app, 1_000);
    assert!(screen.contains("not done: nope"), "{screen}");
    assert!(screen.contains("approval waits"), "{screen}");

    let screen = shown(&mut app, 7_000);
    assert!(!screen.contains("not done: nope"), "{screen}");
    assert!(screen.contains("approval waits"), "{screen}");

    // The key is the menu's too, and it reads the request: no key reaches
    // an answer from beyond the menu it was typed in.
    let read = press(&mut app, reading());
    assert_eq!(read, [Intent::DiscardInput], "{read:?}");
    assert_eq!(app.focus(), Focus::Question);

    let screen = text(&mut app);
    assert!(screen.contains("tool · shell"), "{screen}");
}

/// The rows of a request being read are one screen's, and a menu opened over
/// them covers them: what is read, and where in it, is there again when the
/// menu closes, and no key of the menu answers anything.
#[test]
fn a_request_being_read_outlasts_a_menu_over_it() {
    let mut app = wide();
    let fields: Vec<String> = (1..=40).map(|n| format!("  \"note{n}\": \"x\",")).collect();
    let arguments = format!("{{\n{}\n  \"command\": \"ls\"\n}}", fields.join("\n"));

    ask_call(&mut app, "c1", &arguments, "it runs a long one", Vec::new());

    assert!(press(&mut app, reading()).is_empty());
    assert!(text(&mut app).contains(r#""note1":"#));
    press(&mut app, Key::new(Code::PageDown));

    let paged = text(&mut app);
    let read = pane(&mut app).join("\n");
    assert!(
        read.starts_with("↑ "),
        "a page in, and it says so: {read:?}"
    );
    assert!(paged.contains(r#""note9":"#), "{paged}");

    // A menu takes the screen and nothing else: the question is not shown,
    // and none of its keys is the menu's.
    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);
    assert!(!text(&mut app).contains("tool · shell"));

    // What is typed narrows the list; the keys come back to the question
    // with the reading where it was, and nothing typed in between counts.
    kind(&mut app, "zzz");
    assert_eq!(press(&mut app, Key::new(Code::Esc)), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert_eq!(text(&mut app), paged);

    // First Esc closes the review while keeping the approval prompt active;
    // second Esc defers the approval.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Question);
    assert!(!text(&mut app).contains("tool · shell"));

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(border(&mut app).contains("approval deferred"));
}

/// Pressing the review key again while reading toggles the review off without
/// answering or deferring the question; opening it a third time starts at row 0.
#[test]
fn reading_it_again_toggles_the_review_off() {
    let mut app = wide();
    let fields: Vec<String> = (1..=40).map(|n| format!("  \"note{n}\": \"x\",")).collect();
    let arguments = format!("{{\n{}\n  \"command\": \"ls\"\n}}", fields.join("\n"));

    ask_call(&mut app, "c1", &arguments, "it runs a long one", Vec::new());

    assert!(press(&mut app, reading()).is_empty());
    assert!(text(&mut app).contains(r#""note1":"#));
    press(&mut app, Key::new(Code::PageDown));
    assert!(!text(&mut app).contains(r#""note1":"#));

    // Repeated alt+a closes the review while keeping the question focused.
    let closed = press(&mut app, reading());
    assert!(closed.is_empty(), "{closed:?}");
    assert_eq!(app.focus(), Focus::Question);

    let screen = text(&mut app);
    assert!(!screen.contains("tool · shell"), "{screen}");
    assert!(screen.contains("allow? shell"), "{screen}");

    // Opening it again starts from its first rows.
    assert!(press(&mut app, reading()).is_empty());
    let screen = text(&mut app);
    assert!(screen.contains(r#""note1":"#), "{screen}");
    let read = pane(&mut app).join("\n");
    assert!(
        read.starts_with("tool · shell\nit runs a long one\n{\n"),
        "back at its first rows: {read:?}"
    );
}

/// The reading ends with what it reads: the question answered, another
/// session shown, or the connection gone. Put off, it ends with the keys it
/// gives back, as a question put off is come back to by reading it again.
#[test]
fn the_reading_ends_with_the_question_it_reads() {
    // Answered: the call's rows are the history's again.
    let mut app = following();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );
    assert!(press(&mut app, reading()).is_empty());
    assert!(text(&mut app).contains("tool · shell"));

    let answered = press(&mut app, char('y'));
    assert!(
        matches!(answered.first(), Some(Intent::Send(Up::Answer { .. }))),
        "{answered:?}"
    );
    assert!(!text(&mut app).contains("tool · shell"));

    // Another session: what is read is the session's it was opened in.
    let mut app = following();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );
    assert!(press(&mut app, reading()).is_empty());
    sessions::known(
        &mut app,
        vec![sessions::brief("root", 2), sessions::brief("other", 1)],
        0,
    );
    sessions::choose(&mut app, "other");
    assert_eq!(app.session(), "other");
    assert!(!text(&mut app).contains("tool · shell"));

    // Gone with the connection: what the owner held is not read from here.
    let mut app = following();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );
    assert!(press(&mut app, reading()).is_empty());
    app.handle(Occurrence::Lost(None), 0);

    let screen = text(&mut app);
    assert!(!screen.contains("tool · shell"), "{screen}");
    assert!(screen.contains("the connection to lh is gone"), "{screen}");
}

/// A request being read stands over the question's rows, not over the end of
/// the turn: what the person can still see there is seen, and no need of
/// theirs goes unanswered.
#[test]
fn a_request_being_read_does_not_hide_the_end_of_the_turn() {
    let mut app = wide();
    app.handle(head(5), 0);

    let loads: Vec<Load> = (1..=40)
        .map(|n| given("stdin", &format!("note{n}.md"), 4096))
        .collect();
    app.handle(
        event(Event::Live(Live::Asked {
            call: "c1".into(),
            why: "it reads a lot".into(),
            loads,
        })),
        0,
    );
    assert!(press(&mut app, reading()).is_empty());
    assert!(
        text(&mut app).contains("the request is not in the session's records yet"),
        "the request is being read"
    );

    let seen = |intents: Vec<Intent>| -> Vec<String> {
        intents
            .into_iter()
            .filter_map(|intent| match intent {
                Intent::Send(Up::Seen { session, seq }) => Some(format!("{session} {seq}")),
                _ => None,
            })
            .collect()
    };

    let ended = sessions::done(sessions::brief("root", 1), 4);
    assert!(sessions::known(&mut app, vec![ended], 100).is_empty());
    assert_eq!(app.due(100), Some(1_100));
    assert_eq!(seen(app.handle(Occurrence::Due, 1_100)), ["root 4"]);
}

/// A question put off is come back to by reading it, and none of the keys
/// typed before it is taken for an answer.
#[test]
fn a_question_put_off_is_come_back_to_by_reading_it() {
    let mut app = following();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"git push --force"}"#,
        "it pushes",
        Vec::new(),
    );

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    let line = border(&mut app);
    assert!(line.contains("approval deferred"), "{line}");
    assert!(!line.contains("alt+a review"), "{line}");

    // The person writes, which no key of this draft answers.
    kind(&mut app, "yy");

    let read = press(&mut app, reading());
    assert_eq!(read, [Intent::DiscardInput], "{read:?}");
    assert_eq!(app.focus(), Focus::Question);

    let screen = text(&mut app);
    assert!(screen.contains("tool · shell"), "{screen}");
    assert!(screen.contains("yy"), "the draft is as it was: {screen}");

    // First Esc closes review without deferring; second Esc defers again.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Question);
    assert!(!text(&mut app).contains("tool · shell"));

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    let screen = text(&mut app);
    assert!(!screen.contains("tool · shell"), "{screen}");
    assert!(screen.contains("approval deferred"), "{screen}");
}

/// A review reads one question: another one, or none, is not what it shows.
#[test]
fn a_review_is_not_shown_for_another_question() {
    let mut app = following();
    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );
    press(&mut app, reading());
    assert!(text(&mut app).contains("tool · shell"));

    // The question answered and another asked: the rows are the new one's.
    app.handle(
        event(Event::Live(Live::Asked {
            call: "c2".into(),
            why: "it asks again".into(),
            loads: Vec::new(),
        })),
        0,
    );

    let screen = text(&mut app);
    assert!(screen.contains("allow? c2"), "{screen}");
    assert!(!screen.contains("tool · shell"), "{screen}");

    // And with no question at all, nothing is read.
    app.handle(
        event(Event::Status {
            status: None,
            runtime: Default::default(),
        }),
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert!(!text(&mut app).contains("allow? "));
}

/// The key says so where there is nothing to read, and reads nothing then.
#[test]
fn reading_with_nothing_asked_says_so() {
    let mut app = following();

    assert!(press(&mut app, reading()).is_empty());
    assert!(text(&mut app).contains("no approval waits"));
}

/// Helper to ask about any named tool call with raw arguments.
fn ask_tool(app: &mut App, id: &str, name: &str, arguments: &str, why: &str) {
    let call = serde_json::json!({
        "role": "assistant",
        "tool_calls": [{
            "id": id,
            "type": "function",
            "function": {"name": name, "arguments": arguments},
        }],
    });

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, message(call)), 0);
    app.handle(
        event(Event::Live(Live::Asked {
            call: id.into(),
            why: why.into(),
            loads: Vec::new(),
        })),
        0,
    );
}

/// Review formats shell commands with real newlines, MCP arguments as pretty
/// JSON, and falls back to raw arguments on parse failure.
#[test]
fn review_formats_shell_newlines_pretty_mcp_json_and_raw_fallback() {
    // Multi-line shell command renders real line breaks, not escaped \n.
    let mut app = wide();
    let args = serde_json::json!({
        "command": "set -e\necho hello\nrm -rf build",
        "store": "out",
    })
    .to_string();
    ask_tool(&mut app, "c1", "shell", &args, "runs a script");
    press(&mut app, reading());

    let screen = text(&mut app);
    assert!(
        screen.contains("set -e\necho hello\nrm -rf build\n→ \"out\""),
        "{screen}"
    );
    assert!(!screen.contains(r#"\n"#), "{screen}");

    // MCP call renders pretty-printed JSON arguments across multiple lines.
    let mut app = wide();
    let args = serde_json::json!({
        "server": "github",
        "tool": "create_issue",
        "arguments": {"title": "bug", "body": "details"},
    })
    .to_string();
    ask_tool(&mut app, "c2", "mcp", &args, "calls github");
    press(&mut app, reading());

    let screen = text(&mut app);
    assert!(screen.contains("tool · mcp"), "{screen}");
    assert!(screen.contains("github create_issue"), "{screen}");
    assert!(screen.contains("  \"body\": \"details\""), "{screen}");
    assert!(screen.contains("  \"title\": \"bug\""), "{screen}");

    // Unparseable arguments fall back to the raw string.
    let mut app = wide();
    ask_tool(&mut app, "c3", "shell", "{not valid json", "bad json");
    press(&mut app, reading());

    let screen = text(&mut app);
    assert!(screen.contains("{not valid json"), "{screen}");
}

/// `calls::review()` formats each agent action (including full prompt and
/// wait timeout), a shell's read-alone call, and escapes control/ANSI/bidi bytes.
#[test]
fn review_formats_agent_read_only_and_escapes_control_sequences() {
    // Agent Send with profile, attach, and a >200-char multiline prompt
    // shows the whole prompt without truncation.
    let mut app = wide();
    let long_tail = "z".repeat(220);
    let prompt = format!("line one\n{long_tail}");
    let args = serde_json::json!({
        "action": "send",
        "name": "worker",
        "profile": "fast",
        "prompt": prompt,
        "attach": "brief.md",
    })
    .to_string();
    ask_tool(&mut app, "c1", "agent", &args, "delegates work");
    press(&mut app, reading());

    let read = press(&mut app, control('g'));
    let body = match read.as_slice() {
        [Intent::Read(body)] => body.clone(),
        other => panic!("expected Intent::Read, got {other:?}"),
    };
    assert!(body.contains("worker (fast) < \"brief.md\""), "{body}");
    assert!(body.contains("line one\n"), "{body}");
    assert!(
        body.contains(&long_tail),
        "full prompt must not be truncated: {body}"
    );

    // Agent Wait preserves timeout (both 0s and 30s) and store.
    let mut app = wide();
    let args = serde_json::json!({
        "action": "status",
        "names": ["worker"],
        "store": "res",
    })
    .to_string();
    ask_tool(&mut app, "c2", "agent", &args, "polls worker");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(screen.contains("status of worker → \"res\""), "{screen}");

    let mut app = wide();
    let args = serde_json::json!({
        "action": "wait",
        "names": ["worker"],
        "timeout": 30,
    })
    .to_string();
    ask_tool(&mut app, "c3", "agent", &args, "waits for worker");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(screen.contains("wait for worker · timeout 30s"), "{screen}");

    // Agent Stop formats cleanly.
    let mut app = wide();
    let args = serde_json::json!({
        "action": "stop",
        "name": "worker",
    })
    .to_string();
    ask_tool(&mut app, "c4", "agent", &args, "stops worker");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(screen.contains("stop worker"), "{screen}");

    // A shell read alone (`command: None`) shows `read "notes.md"`.
    let mut app = wide();
    let args = serde_json::json!({
        "read": "notes.md",
    })
    .to_string();
    ask_tool(&mut app, "c5", "shell", &args, "reads mount");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(screen.contains("read \"notes.md\""), "{screen}");

    // Control chars, ANSI escapes, and bidi overrides are escaped in review.
    let mut app = wide();
    let args = serde_json::json!({
        "command": "echo \u{001b}[31mred\u{202e}evil",
    })
    .to_string();
    ask_tool(&mut app, "c6", "shell", &args, "has escapes");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(!screen.contains('\u{001b}'), "raw ESC leaked: {screen:?}");
    assert!(!screen.contains('\u{202e}'), "raw bidi leaked: {screen:?}");
}

/// A key or a wheel step over `row`.
enum Input {
    Key(Key),
    Wheel(MouseKind, u16),
}

fn give(app: &mut App, input: Input) {
    match input {
        Input::Key(key) => drop(press(app, key)),
        Input::Wheel(kind, row) => drop(app.handle(
            Occurrence::Mouse {
                kind,
                column: 5,
                row,
            },
            0,
        )),
    }
}

/// A shell call of `lines` lines asked about and read whole.
fn reviewed(lines: usize) -> App {
    let mut app = wide();
    let script: Vec<String> = (1..=lines).map(|n| format!("echo line-{n}")).collect();
    let args = serde_json::json!({ "command": script.join("\n") }).to_string();
    ask_tool(&mut app, "c1", "shell", &args, "long script");
    press(&mut app, reading());
    app
}

/// A request read whole scrolls by line, a screen and the wheel over it,
/// within a full pane that refills on resize; what does not fit nothing
/// scrolls. `y`/`n`/`e`/`esc` stay the question's.
#[test]
fn a_request_read_whole_scrolls_by_key_and_wheel_within_its_bounds() {
    use Input::{Key as K, Wheel};
    use MouseKind::{WheelDown, WheelUp};
    const TOP: &str = "tool · shell\n";

    let mut app = reviewed(30);
    assert!(text(&mut app).contains("echo line-1\n"));
    // The pane stands over the draft now: its first row is where the marks
    // and the request's own head stand, not the screen's.
    for (input, begins) in [
        (K(char('j')), "↑ 1\n"),
        (K(Key::new(Code::Down)), "↑ 2\n"),
        (K(char('k')), "↑ 1\n"),
        (K(Key::new(Code::Up)), TOP),
        (K(Key::new(Code::PageDown)), "↑ "),
        // A page back is the rows that fit, and a mark is a row of them.
        (K(Key::new(Code::PageUp)), "↑ "),
        (K(Key::new(Code::PageUp)), TOP),
        // The pane stands over the draft, so the wheel over it is too.
        (Wheel(WheelDown, 12), "↑ 3\n"),
        (Wheel(WheelUp, 12), TOP),
    ] {
        give(&mut app, input);
        let read = pane(&mut app).join("\n");
        assert!(read.starts_with(begins), "{begins:?}: {read:?}");
    }

    // `ctrl+g` sends the formatted review text to `$EDITOR`.
    let read = press(&mut app, control('g'));
    assert!(
        matches!(read.as_slice(), [Intent::Read(body)] if body.contains("echo line-30")),
        "{read:?}"
    );
    press(&mut app, char('e'));
    assert_eq!(app.focus(), Focus::Menu);
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Question);

    // Far past the bottom the pane stays full; taller, it refills.
    let mut app = reviewed(30);
    for _ in 0..40 {
        press(&mut app, Key::new(Code::PageDown));
    }
    let at_end = text(&mut app);
    assert!(
        at_end.contains("echo line-24") && !at_end.contains("… +"),
        "{at_end}"
    );
    let resize = Occurrence::Resize {
        width: 100,
        height: 30,
    };
    app.handle(resize, 0);
    assert!(text(&mut app).contains("echo line-18"));

    // A request that fits does not scroll.
    let mut app = reviewed(1);
    let before = text(&mut app);
    for input in [
        K(char('j')),
        K(Key::new(Code::PageDown)),
        Wheel(WheelDown, 0),
    ] {
        give(&mut app, input);
    }
    assert_eq!(text(&mut app), before);
}

/// While review is closed at an approval prompt, j/k/up/down/ctrl+u/ctrl+d do
/// not scroll history underneath, while PageUp/PageDown and mouse wheel still do.
/// When review is open, wheel over rows below the review scrolls history instead.
#[test]
fn question_scroll_keys_and_mouse_wheel_respect_review_state() {
    use Input::{Key as K, Wheel};
    use MouseKind::{WheelDown, WheelUp};

    let mut app = wide();
    let tall: Vec<String> = (1..=30).map(|n| format!("hist-{n}")).collect();
    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("prompt")), 0);
    app.handle(recorded(2, answer(&tall.join("\n"))), 0);
    app.handle(recorded(3, done(1)), 0);
    let script: Vec<String> = (1..=25).map(|n| format!("cmd-{n}")).collect();
    let args = serde_json::json!({ "command": script.join("\n") }).to_string();
    let call = serde_json::json!({
        "role": "assistant",
        "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "shell", "arguments": args}}],
    });
    app.handle(recorded(4, started(2)), 0);
    app.handle(recorded(5, message(call)), 0);
    let asked = Live::Asked {
        call: "c1".into(),
        why: "needs approval".into(),
        loads: Vec::new(),
    };
    app.handle(event(Event::Live(asked)), 0);
    assert_eq!(app.focus(), Focus::Question);

    // Closed, each input moves the history or does not, and is undone.
    for (input, back, moves) in [
        (K(char('k')), K(char('j')), false),
        (K(Key::new(Code::Up)), K(Key::new(Code::Down)), false),
        (K(control('u')), K(control('d')), false),
        (K(Key::new(Code::PageUp)), K(Key::new(Code::PageDown)), true),
        (Wheel(WheelUp, 0), Wheel(WheelDown, 0), true),
    ] {
        let before = text(&mut app);
        give(&mut app, input);
        assert_eq!(text(&mut app) != before, moves, "{before}");
        give(&mut app, back);
    }

    // Open, the wheel over the pane reads the request — the pane stands over
    // the draft now — and the wheel over the history above it scrolls that:
    // each is wherever the pointer is.
    press(&mut app, reading());
    let open = text(&mut app);
    give(&mut app, Wheel(WheelDown, 14));
    let read = pane(&mut app).join("\n");
    assert!(
        read.starts_with("↑ 3\n") && text(&mut app) != open,
        "{read:?}"
    );

    give(&mut app, Wheel(WheelUp, 14));
    let back = text(&mut app);
    let top = pane(&mut app).join("\n");
    assert!(
        top.starts_with("tool · shell\n"),
        "back at its top: {top:?}"
    );

    give(&mut app, Wheel(WheelUp, 1));
    let history = text(&mut app);
    assert_ne!(history, back, "the wheel over the history scrolls it");
    assert_eq!(
        pane(&mut app).join("\n"),
        top,
        "and the pane is where it was left"
    );
}

/// Deferred-approval border states the condition without repeating key teaching,
/// and keeps muted profile/model runs visible when width allows.
#[test]
fn deferred_approval_border_omits_key_teaching_and_keeps_muted_runs() {
    use lh_front::line::Style;
    use lh_session::protocol::Glance;

    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 100, 18).unwrap();
    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "main".into(),
                model: "m1".into(),
                ..Glance::default()
            }),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    let screen = app.screen(0);
    let border_line = screen
        .lines
        .iter()
        .find(|line| line.text().contains("approval deferred"))
        .expect("border line");
    let text = border_line.text();
    assert!(text.contains("approval deferred"), "{text}");
    assert!(!text.contains("review"), "{text}");
    assert!(text.contains("main") && text.contains("m1"), "{text}");

    // Approval badge stays Ask while profile/model runs remain Muted.
    assert!(
        border_line
            .spans
            .iter()
            .any(|span| span.style == Style::Ask && span.text.contains("approval deferred")),
        "{:?}",
        border_line.spans
    );
    assert!(
        border_line
            .spans
            .iter()
            .any(|span| span.style == Style::Muted && span.text.contains("main")),
        "{:?}",
        border_line.spans
    );
}

/// A fault says its piece in the status slot of the draft's border, in the
/// theme's fault: it takes no row of the history, a notice says its own over
/// it for as long as it lives before the slot goes back to the fault, and a
/// turn beginning is the session running again, which ends it.
#[test]
fn a_fault_stands_on_the_border_and_a_notice_says_its_piece_over_it() {
    use lh_front::line::Style;

    /// What the draft's border says at `now_ms`.
    fn slot(app: &mut App, now_ms: u64) -> Line {
        let screen = app.screen(now_ms);

        screen.lines[screen.lines.len() - 2].clone()
    }

    let mut app = reviewed(10);
    app.handle(
        event(Event::Fault(lh_session::protocol::WireError {
            code: "Error".into(),
            summary: "provider unreachable".into(),
            detail: None,
        })),
        0,
    );

    // The fault stands in the slot, and the history above it is whole.
    let border = slot(&mut app, 0);
    assert!(
        border.text().contains("provider unreachable"),
        "{:?}",
        border.text()
    );
    assert!(
        border
            .spans
            .iter()
            .any(|span| span.style == Style::Fault && span.text.contains("provider unreachable")),
        "{:?}",
        border.spans
    );
    let screen = app.screen(0);
    let rows: Vec<String> = (screen.lines[..screen.lines.len() - 2].iter())
        .map(Line::text)
        .collect();
    assert!(rows.iter().all(|row| !row.contains("fault")), "{rows:?}");
    assert!(
        rows.iter().any(|row| row.contains("tool · shell")),
        "{rows:?}"
    );

    // A notice says its own piece over it, then gives the slot back: the
    // fault is not resolved, only quiet for a moment.
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: lh_session::protocol::WireError {
                code: "Error".into(),
                summary: "not done: something went wrong".into(),
                detail: None,
            },
        }),
        10,
    );
    let said = slot(&mut app, 10).text();
    assert!(said.contains("not done: something went wrong"), "{said}");

    let quiet = slot(&mut app, 10 + 3_000).text();
    assert!(quiet.contains("provider unreachable"), "{quiet}");

    // A turn beginning is the session running again: the fault it faulted
    // with is over, and the slot says what it otherwise would.
    app.handle(recorded(2, started(2)), 11);
    let running = slot(&mut app, 11).text();
    assert!(!running.contains("provider unreachable"), "{running}");
}

/// While review is open on an approval question, the border labels Esc as
/// `close` and returns it to `later` once the review closes.
#[test]
fn review_border_labels_esc_as_close_while_open() {
    let mut app = wide();
    ask_call(&mut app, "c1", r#"{"command":"ls"}"#, "ask", Vec::new());

    let before = shown(&mut app, 0);
    assert!(before.contains("esc later"), "{before}");

    press(&mut app, reading());
    let reviewing = shown(&mut app, 0);
    assert!(reviewing.contains("esc close"), "{reviewing}");
    assert!(!reviewing.contains("esc later"), "{reviewing}");

    press(&mut app, Key::new(Code::Esc));
    let closed = shown(&mut app, 0);
    assert!(closed.contains("esc later"), "{closed}");
}
