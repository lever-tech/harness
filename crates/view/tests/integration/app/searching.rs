//! Search lists the session's lines in the one menu, and goes to the one chosen.
use super::*;
use serde_json::json;

/// The rows of a menu's list that hold anything.
fn listed(app: &mut App) -> Vec<String> {
    let screen = text(app);
    let rows = screen.lines().skip(2).map(str::trim_end);

    rows.filter(|row| !row.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_line_is_found_by_its_words_and_gone_to() {
    let mut app = talked();

    assert!(press(&mut app, control('r')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).starts_with("─ search ─"));

    // The latest block first, and a block's lines in their order.
    assert_eq!(
        listed(&mut app),
        [
            "answer  second",
            "you     two",
            "you     lines",
            "answer  first",
            "you     one",
        ]
    );

    // Who said it is a word like any other.
    kind(&mut app, "you li");
    assert_eq!(listed(&mut app), ["you  lines"]);

    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::History);
    assert_eq!(
        press(&mut app, char('y')),
        [Intent::Copy("two\nlines".into())]
    );
}

#[test]
fn what_was_searched_for_is_gone_to_again_up_and_down() {
    let mut app = talked();
    let copied = |app: &mut App| match &press(app, char('y'))[..] {
        [Intent::Copy(text)] => text.clone(),
        other => panic!("{other:?}"),
    };

    // With nothing searched for yet, the key asks for it.
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "n");
    assert!(text(&mut app).starts_with("─ search ─"));

    kind(&mut app, "you");
    enter(&mut app);
    assert_eq!(copied(&mut app), "two\nlines");

    kind(&mut app, "N");
    assert_eq!(copied(&mut app), "one");
    kind(&mut app, "N");
    assert!(text(&mut app).contains("no more above"));
    assert_eq!(copied(&mut app), "one");

    kind(&mut app, "n");
    assert_eq!(copied(&mut app), "two\nlines");
    kind(&mut app, "n");
    assert!(text(&mut app).contains("no more below"));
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

    // In the story, what the turn did is one closed line.
    press(&mut app, control('t'));
    press(&mut app, control('t'));
    assert!(!text(&mut app).contains("cargo test"));

    press(&mut app, control('r'));
    kind(&mut app, "cargo");
    assert_eq!(listed(&mut app), ["call  cargo test"]);
    enter(&mut app);

    assert_eq!(app.focus(), Focus::History);
    assert!(text(&mut app).contains("cargo test"));

    let copied = press(&mut app, char('y'));
    assert!(
        matches!(&copied[..], [Intent::Copy(text)] if text.contains("cargo test")),
        "{copied:?}"
    );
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
            Intent::Send(Up::Read { tag, from, .. }) => Some((*tag, *from)),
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
    let (tag, from) = read(&app.handle(head(8), 0)).expect("a turn is asked for");
    assert_eq!(from, 4);
    assert_eq!(
        read(&page(&mut app, tag, 4, turn(2, "two", "second"))),
        None
    );

    // Opening the search asks for what is before that.
    let (tag, from) = read(&press(&mut app, control('r'))).expect("the rest is asked for");
    assert_eq!(from, 0);
    assert!(text(&mut app).starts_with("─ search · reading back, at record 4 ─"));
    assert_eq!(listed(&mut app), ["answer  second", "you     two"]);

    // What is typed meanwhile stays, and the list grows under it.
    kind(&mut app, "you");
    assert_eq!(read(&page(&mut app, tag, 0, turn(1, "one", "first"))), None);
    assert!(text(&mut app).starts_with("─ search ─"));
    assert_eq!(listed(&mut app), ["you  two", "you  one"]);
}
