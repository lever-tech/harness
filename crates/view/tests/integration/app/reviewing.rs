//! Reading the whole of a request that waits: the keys it keeps, the rows
//! it takes, and what reading never does.
use super::*;
use lh_core::value::{Id, Kind as ValueKind, Load, Ref};

/// An app following its session on a screen wide enough for a full line.
fn wide() -> App {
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

/// The key that reads a request whole, as a person presses it.
fn reading() -> Key {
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
fn ask_call(app: &mut App, id: &str, arguments: &str, why: &str, loads: Vec<Load>) {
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
    assert!(screen.contains("approval waits · alt+a review"), "{screen}");

    // What is typed is the query's: it narrows the list, and the question
    // is still said under it.
    assert!(text(&mut app).contains("compact"), "{}", text(&mut app));

    kind(&mut app, "zoom");
    let screen = text(&mut app);
    assert!(screen.contains("zoom"), "{screen}");
    assert!(!screen.contains("compact"), "{screen}");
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
    assert!(paged.starts_with('↑'), "a page in, and it says so: {paged}");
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

    // And put off, the reading ends with the keys it gives back.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    let screen = text(&mut app);
    assert!(!screen.contains("tool · shell"), "{screen}");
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
    assert!(
        screen
            .lines()
            .next()
            .is_some_and(|row| row.starts_with("tool · shell")),
        "back at its first rows: {screen}"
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
    assert!(line.contains("alt+a review"), "{line}");

    // The person writes, which no key of this draft answers.
    kind(&mut app, "yy");

    let read = press(&mut app, reading());
    assert_eq!(read, [Intent::DiscardInput], "{read:?}");
    assert_eq!(app.focus(), Focus::Question);

    let screen = text(&mut app);
    assert!(screen.contains("tool · shell"), "{screen}");
    assert!(screen.contains("yy"), "the draft is as it was: {screen}");

    // Put off again, the reading is over with the keys it gave back.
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

/// Review scrolls by line (`j`/`k`/`down`/`up`), half-page (`ctrl+d`/`ctrl+u`),
/// full page (`pagedown`/`pageup`), and mouse wheel over the review header,
/// while keeping `y`/`n`/`e`/`esc` untouched.
#[test]
fn review_scrolls_by_line_half_page_and_mouse_wheel() {
    use lh_front::keys::MouseKind;

    let mut app = wide();
    let script: Vec<String> = (1..=30).map(|n| format!("echo line-{n}")).collect();
    let args = serde_json::json!({ "command": script.join("\n") }).to_string();
    ask_tool(&mut app, "c1", "shell", &args, "long script");

    press(&mut app, reading());
    let initial = text(&mut app);
    assert!(initial.contains("tool · shell"), "{initial}");
    assert!(initial.contains("echo line-1\n"), "{initial}");

    // `j` and `down` scroll down one line each.
    press(&mut app, char('j'));
    let after_j = text(&mut app);
    assert!(after_j.starts_with("↑ 1\n"), "{after_j}");

    press(&mut app, Key::new(Code::Down));
    let after_down = text(&mut app);
    assert!(after_down.starts_with("↑ 2\n"), "{after_down}");

    // `k` and `up` scroll back up one line each.
    press(&mut app, char('k'));
    assert!(text(&mut app).starts_with("↑ 1\n"));

    press(&mut app, Key::new(Code::Up));
    assert!(text(&mut app).starts_with("tool · shell\n"));

    // `ctrl+d` scrolls half a review screen down, `ctrl+u` back up.
    press(&mut app, control('d'));
    let half = text(&mut app);
    assert!(half.starts_with("↑ "), "{half}");
    assert!(!half.contains("tool · shell"), "{half}");

    press(&mut app, control('u'));
    press(&mut app, control('u'));
    assert!(text(&mut app).starts_with("tool · shell\n"));

    // Mouse wheel over the review region (`row < top_rows`) scrolls the review.
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::WheelDown,
            column: 5,
            row: 1,
        },
        0,
    );
    let wheeled = text(&mut app);
    assert!(wheeled.starts_with("↑ 3\n"), "{wheeled}");

    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::WheelUp,
            column: 5,
            row: 1,
        },
        0,
    );
    assert!(text(&mut app).starts_with("tool · shell\n"));

    // `ctrl+g` sends the formatted review text to `$EDITOR` via `Intent::Read`.
    let read_intents = press(&mut app, control('g'));
    assert!(
        matches!(
            read_intents.as_slice(),
            [Intent::Read(body)] if body.contains("tool · shell") && body.contains("echo line-30")
        ),
        "{read_intents:?}"
    );

    // `e` still opens the deny-with-explanation prompt (consent muscle memory).
    press(&mut app, char('e'));
    assert_eq!(app.focus(), Focus::Menu);
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Question);
}

/// `calls::review()` formats agent send/wait/stop (including full prompt and
/// wait timeout), shell load-only calls, and escapes control/ANSI/bidi bytes.
#[test]
fn review_formats_agent_load_only_and_escapes_control_sequences() {
    // Agent Send with profile, load, store, and a >200-char multiline prompt
    // shows the whole prompt without truncation.
    let mut app = wide();
    let long_tail = "z".repeat(220);
    let prompt = format!("line one\n{long_tail}");
    let args = serde_json::json!({
        "name": "worker",
        "profile": "fast",
        "prompt": prompt,
        "load": "brief.md",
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
        "wait": ["worker"],
        "timeout": 0,
        "store": "res",
    })
    .to_string();
    ask_tool(&mut app, "c2", "agent", &args, "polls worker");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(
        screen.contains("wait for worker → \"res\" · timeout 0s"),
        "{screen}"
    );

    let mut app = wide();
    let args = serde_json::json!({
        "wait": ["worker"],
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
        "name": "worker",
        "stop": true,
    })
    .to_string();
    ask_tool(&mut app, "c4", "agent", &args, "stops worker");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(screen.contains("stop worker"), "{screen}");

    // Shell load-only call (`command: None`) shows `load "notes.md"`.
    let mut app = wide();
    let args = serde_json::json!({
        "load": "notes.md",
    })
    .to_string();
    ask_tool(&mut app, "c5", "shell", &args, "reads mount");
    press(&mut app, reading());
    let screen = text(&mut app);
    assert!(screen.contains("load \"notes.md\""), "{screen}");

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

/// Short requests that fit in the review region cannot be over-scrolled, and
/// long requests clamp to the last full page and refill on terminal resize.
#[test]
fn review_clamps_short_and_bottom_scroll_and_refills_on_resize() {
    use lh_front::keys::MouseKind;

    // Short request fits completely: j / ctrl+d / wheel-down keep top at 0.
    let mut app = wide();
    ask_tool(&mut app, "c1", "shell", r#"{"command":"ls"}"#, "lists");
    press(&mut app, reading());
    let before = text(&mut app);
    assert!(before.starts_with("tool · shell\n"), "{before}");

    press(&mut app, char('j'));
    press(&mut app, control('d'));
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::WheelDown,
            column: 5,
            row: 0,
        },
        0,
    );
    let after = text(&mut app);
    assert_eq!(after, before);
    assert!(!after.starts_with('↑'), "{after}");

    // Long request scrolled far past the bottom stays clamped to a full pane,
    // and resizing taller refills the pane and lowers `↑`.
    let mut app = wide();
    let script: Vec<String> = (1..=30).map(|n| format!("echo line-{n}")).collect();
    let args = serde_json::json!({ "command": script.join("\n") }).to_string();
    ask_tool(&mut app, "c2", "shell", &args, "long script");
    press(&mut app, reading());
    text(&mut app);

    for _ in 0..40 {
        press(&mut app, Key::new(Code::PageDown));
    }
    let at_end = text(&mut app);
    assert!(at_end.contains("echo line-30"), "{at_end}");
    assert!(
        at_end.contains("echo line-24"),
        "pane stayed full: {at_end}"
    );
    assert!(!at_end.contains("… +"), "at bottom: {at_end}");

    // Resize taller (18 -> 30): more rows fit, so top moves up to keep pane full.
    app.handle(
        Occurrence::Resize {
            width: 100,
            height: 30,
        },
        0,
    );
    let resized = text(&mut app);
    assert!(resized.contains("echo line-30"), "{resized}");
    assert!(
        resized.contains("echo line-18"),
        "refilled on resize: {resized}"
    );
}

/// While review is closed at an approval prompt, j/k/up/down/ctrl+u/ctrl+d do
/// not scroll history underneath, while PageUp/PageDown and mouse wheel still do.
/// When review is open, wheel over rows below the review scrolls history instead.
#[test]
fn question_scroll_keys_and_mouse_wheel_respect_review_state_and_bounds() {
    use lh_front::keys::MouseKind;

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
        "tool_calls": [{
            "id": "c1",
            "type": "function",
            "function": {"name": "shell", "arguments": args},
        }],
    });
    app.handle(recorded(4, started(2)), 0);
    app.handle(recorded(5, message(call)), 0);
    app.handle(
        event(Event::Live(Live::Asked {
            call: "c1".into(),
            why: "needs approval".into(),
            loads: Vec::new(),
        })),
        0,
    );
    assert_eq!(app.focus(), Focus::Question);

    // Review is CLOSED: j/k/up/down/ctrl+u/ctrl+d leave the screen unchanged.
    let before = text(&mut app);
    for key in [
        char('k'),
        char('j'),
        Key::new(Code::Up),
        Key::new(Code::Down),
        control('u'),
        control('d'),
    ] {
        press(&mut app, key);
    }
    assert_eq!(text(&mut app), before);

    // PageUp still scrolls history when review is closed.
    press(&mut app, Key::new(Code::PageUp));
    assert_ne!(text(&mut app), before);
    press(&mut app, Key::new(Code::PageDown));

    // Wheel over top rows while review is closed scrolls history.
    let baseline = text(&mut app);
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::WheelUp,
            column: 5,
            row: 0,
        },
        0,
    );
    assert_ne!(text(&mut app), baseline);
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::WheelDown,
            column: 5,
            row: 0,
        },
        0,
    );

    // Open review: wheel over history rows (`row >= review_rows`) scrolls
    // history without moving the review header.
    press(&mut app, reading());
    let open = text(&mut app);
    assert!(open.starts_with("tool · shell\n"), "{open}");

    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::WheelUp,
            column: 5,
            row: 12,
        },
        0,
    );
    let after_hist_wheel = text(&mut app);
    assert!(
        after_hist_wheel.starts_with("tool · shell\n"),
        "review did not scroll: {after_hist_wheel}"
    );
    assert_ne!(
        after_hist_wheel, open,
        "history underneath scrolled on wheel below review"
    );
}

/// Deferred-approval border looks up the review chord for the current focus.
#[test]
fn deferred_approval_border_uses_current_focus_binding() {
    use lh_view::keys::Keymap;

    let mut app = following();
    let overrides = BTreeMap::from([
        ("alt+a".to_owned(), "zoom".to_owned()),
        ("alt+r".to_owned(), "review approval".to_owned()),
    ]);
    app.set_keymap(Keymap::with_overrides(&overrides).unwrap());

    ask_call(
        &mut app,
        "c1",
        r#"{"command":"ls"}"#,
        "it lists",
        Vec::new(),
    );
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(
        border(&mut app).contains("alt+r review"),
        "{}",
        border(&mut app)
    );

    // Switch to History focus: border still reflects the History focus binding.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::History);
    assert!(
        border(&mut app).contains("alt+r review"),
        "{}",
        border(&mut app)
    );
}
