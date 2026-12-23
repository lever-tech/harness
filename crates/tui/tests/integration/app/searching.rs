//! Search lists the session's lines in the one menu, and goes to the one
//! chosen while the keys stay in the draft.
use super::*;
use serde_json::json;

#[test]
fn a_line_is_found_by_its_words_and_gone_to() {
    let mut app = talked();

    assert!(press(&mut app, control('r')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ search ─"));

    // The latest block against the query, a block's lines in their order,
    // and the ones before climbing away above.
    assert_eq!(
        listed(&mut app),
        [
            "you     one",
            "answer  first",
            "you     lines",
            "you     two",
            "answer  second",
        ]
    );

    // Who said it is a word like any other.
    kind(&mut app, "you li");
    assert_eq!(listed(&mut app), ["you  lines"]);

    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(read_here(&mut app).as_deref(), Some("two\nlines"));

    // The palette copies the last answer and no other block.
    press(&mut app, control('p'));
    kind(&mut app, "copy");
    assert_eq!(enter(&mut app), [Intent::Copy("second".into())]);
}

#[test]
fn what_was_searched_for_can_be_searched_again() {
    let mut app = talked();

    press(&mut app, control('r'));
    kind(&mut app, "you");
    enter(&mut app);
    assert_eq!(read_here(&mut app).as_deref(), Some("two\nlines"));

    // The same words again list the same lines turned around, the best
    // against the query, and another of them is one step up the list.
    press(&mut app, control('r'));
    kind(&mut app, "you");
    assert_eq!(listed(&mut app), ["you  one", "you  lines", "you  two"]);
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    enter(&mut app);
    assert_eq!(read_here(&mut app).as_deref(), Some("one"));
}

#[test]
fn what_is_found_in_a_closed_list_is_opened_to() {
    let mut app = following();
    let call = |id: &str, command: &str| {
        let arguments = json!({ "command": command }).to_string();

        json!({"id": id, "type": "function", "function": {"name": "shell", "arguments": arguments}})
    };
    let calls = message(json!({
        "role": "assistant",
        "tool_calls": [call("a", "cargo test"), call("b", "ls target")],
    }));
    let records = [
        started(1),
        user("go"),
        calls,
        result("a"),
        result("b"),
        answer("all green"),
        done(1),
    ];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    // A client opens at the story, where what the turn did is one closed line.
    assert!(!text(&mut app).contains("cargo test"));

    press(&mut app, control('r'));
    kind(&mut app, "cargo");
    assert_eq!(listed(&mut app), ["call  cargo test"]);
    enter(&mut app);

    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("cargo test"));
    assert!(
        read_here(&mut app).is_some_and(|read| read.contains("cargo test")),
        "the call gone to is the one read"
    );
}

/// A call whose output runs past the screen is gone to at the line chosen
/// in the list, not at the first row holding a word of what was typed; rows
/// that wrap do not move it.
#[test]
fn the_line_chosen_is_the_one_gone_to() {
    let mut app = following();
    let mut output = Vec::new();
    for n in 1..=60 {
        let row = match n {
            // Two rows' worth of words at this width.
            20 => format!("row{n:03} {}", "wide".repeat(18)),
            _ => format!("row{n:03}"),
        };

        output.push(row);
    }
    let call = json!({"id": "a", "type": "function", "function": {
        "name": "shell", "arguments": json!({ "command": "seq 60" }).to_string(),
    }});
    let records = [
        started(1),
        user("go"),
        message(json!({"role": "assistant", "tool_calls": [call]})),
        message(json!({
            "role": "tool",
            "tool_call_id": "a",
            "content": output.join("\n"),
            "result": {"status": "exited", "exit_code": 0},
        })),
        answer("done"),
        done(1),
    ];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    // The screen comes before the keys, as it does from a surface.
    text(&mut app);

    // "row0" is in every line of the output: what is typed narrows the
    // list, and what is chosen is the one line that says `47`.
    press(&mut app, control('r'));
    kind(&mut app, "row0 47");
    assert_eq!(listed(&mut app), ["call  row047"]);
    enter(&mut app);

    let screen = text(&mut app);
    assert!(screen.contains("row047"), "{screen}");
    assert!(!screen.contains("row001"), "{screen}");

    // The block is open at the line that was chosen: the call above it is
    // one screen up, where a second page brings it.
    assert!(!screen.contains("seq 60"), "{screen}");
}

/// A heading is a line of the session like another: the marks around it are
/// no words of its own, and the row it shows in is the one gone to.
#[test]
fn a_line_of_a_heading_is_gone_to_without_its_marks() {
    let mut app = following();
    let mut said = String::from("notes, at the start\n");
    for n in 1..=40 {
        said.push_str(&format!("filler {n}\n"));
    }
    said.push_str("### notes on the end\n");

    let records = [started(1), user("go"), answer(&said), done(1)];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);

    press(&mut app, control('r'));
    kind(&mut app, "notes");
    assert_eq!(
        listed(&mut app),
        [
            "answer  ### notes on the end",
            "answer  notes, at the start"
        ]
    );

    // The last line of the answer, forty rows below the first, and one step
    // up from the match standing against the query.
    press(&mut app, Key::new(Code::Up));
    enter(&mut app);

    let screen = text(&mut app);
    assert!(screen.contains("notes on the end"), "{screen}");
    assert!(!screen.contains("notes, at the start"), "{screen}");
}

#[test]
fn all_of_the_session_is_searched_as_it_is_read_back() {
    let turn = |turn: u64, asked: &str, said: &str| {
        let records = [started(turn), user(asked), answer(said), done(turn)];

        records
            .map(|record| Arc::new(serde_json::from_value::<Record>(record).unwrap()))
            .to_vec()
    };
    let read = |intents: &[Intent]| {
        intents.iter().find_map(|intent| match intent {
            Intent::Send(Up::Read { tag, before, .. }) => Some((*tag, *before)),
            _ => None,
        })
    };
    let page = |app: &mut App, tag, from, records| {
        let page = Down::Page {
            tag,
            session: "root".into(),
            from,
            records,
        };

        app.handle(Occurrence::Down(page), 0)
    };

    // The window begins at the third turn, and is read back until it
    // shows one whole: the second.
    let mut app = app();
    app.open();
    let (tag, before) = read(&app.handle(head(8), 0)).expect("a turn is asked for");
    assert_eq!(before, 8);
    assert_eq!(
        read(&page(&mut app, tag, 4, turn(2, "two", "second"))),
        None
    );

    // Opening the search asks for what is before that.
    let (tag, before) = read(&press(&mut app, control('r'))).expect("the rest is asked for");
    assert_eq!(before, 4);
    assert!(border(&mut app).starts_with("─ search · reading back, at record 4 ─"));
    assert_eq!(listed(&mut app), ["you     two", "answer  second"]);

    // What is typed meanwhile stays, and the list grows under it.
    kind(&mut app, "you");
    assert_eq!(read(&page(&mut app, tag, 0, turn(1, "one", "first"))), None);
    assert!(border(&mut app).starts_with("─ search ─"));
    assert_eq!(listed(&mut app), ["you  one", "you  two"]);
}

#[test]
fn a_block_is_found_by_its_kind_and_its_words_in_any_case() {
    let mut app = talked();

    // A word of the list names the kind: both answers are found, in mixed
    // case, the latest against the query.
    press(&mut app, control('r'));
    kind(&mut app, "ANSWER");
    assert_eq!(listed(&mut app), ["answer  first", "answer  second"]);

    enter(&mut app);
    assert_eq!(read_here(&mut app).as_deref(), Some("second"));

    // The same words again, and the other one chosen.
    press(&mut app, control('r'));
    kind(&mut app, "ANSWER");
    press(&mut app, Key::new(Code::Up));
    enter(&mut app);
    assert_eq!(read_here(&mut app).as_deref(), Some("first"));
}

/// A search made after the level changes goes to what the new level lays out:
/// the call a hit stands in is what is opened, and what is read.
#[test]
fn what_is_found_after_a_zoom_change_is_gone_to_at_the_new_level() {
    let mut app = following();
    let call = |id: &str, command: &str| {
        let arguments = json!({ "command": command }).to_string();

        json!({"id": id, "type": "function", "function": {"name": "shell", "arguments": arguments}})
    };
    let records = [
        started(1),
        user("go"),
        message(json!({
            "role": "assistant",
            "tool_calls": [call("a", "cargo test"), call("b", "ls target")],
        })),
        message(json!({
            "role": "tool",
            "tool_call_id": "a",
            "content": "6 tests passed",
            "result": {"status": "exited", "exit_code": 0},
        })),
        result("b"),
        answer("all green"),
        done(1),
    ];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);

    // Off the level this client opened at: what the turn did is a line for
    // each call, every one of them still folded.
    press(&mut app, control('t'));
    let at_steps = text(&mut app);
    assert!(
        at_steps.contains("steps: a line for each call"),
        "{at_steps}"
    );
    assert!(!at_steps.contains("6 tests passed"), "{at_steps}");

    press(&mut app, control('r'));
    kind(&mut app, "cargo");
    assert_eq!(listed(&mut app), ["call  cargo test"]);
    enter(&mut app);

    assert_eq!(app.focus(), Focus::Composer);
    let gone_to = text(&mut app);
    assert!(gone_to.contains("▾ cargo test"), "{gone_to}");
    assert!(gone_to.contains("6 tests passed"), "{gone_to}");
    assert!(
        read_here(&mut app).is_some_and(|read| read.contains("6 tests passed")),
        "the call gone to is the one read"
    );
}
