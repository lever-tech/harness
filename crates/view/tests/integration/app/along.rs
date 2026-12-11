//! Files sent along with a prompt: named in the draft, listed by the
//! owner, and shown apart from what the person wrote.
use super::*;
use lh_session::protocol::Loadable;
use serde_json::json;

/// A click on the row of a block's head, as the person would give it.
fn press_head(app: &mut App, row: u16) {
    click(app, 4, row);
}

fn rewind(key: u64, to: u64) -> Vec<Intent> {
    vec![Intent::Send(Up::Rewind {
        tag: key + 2,
        session: "root".into(),
        to,
    })]
}

fn file(name: &str, about: &str) -> Loadable {
    Loadable {
        name: name.into(),
        about: about.into(),
    }
}

/// An app whose owner has listed two files for the session's profile.
fn offered() -> App {
    let mut app = following();
    let listed = Down::Loadable {
        tag: 2,
        files: vec![
            file("prompts/fix.md", ""),
            file("skill/review/SKILL.md", "How a change is reviewed."),
        ],
    };

    assert!(app.handle(Occurrence::Down(listed), 0).is_empty());
    app
}

fn sent(tag: u64, key: u64, text: &str, load: &[&str]) -> Vec<Intent> {
    vec![Intent::Send(Up::Prompt {
        tag,
        session: "root".into(),
        key,
        text: text.into(),
        load: load.iter().map(|name| (*name).to_owned()).collect(),
        files: Vec::new(),
    })]
}

#[test]
fn a_prompt_of_the_way_in_that_names_a_file_waits_for_the_list() {
    let mut app = super::app();
    app.open();

    let asked = app.begin("as @prompts/fix.md says".into());
    assert!(asked.is_empty());
    assert_eq!(app.handle(head(0), 0), [files(2)]);

    let listed = Down::Loadable {
        tag: 2,
        files: vec![file("prompts/fix.md", "")],
    };
    assert_eq!(
        app.handle(Occurrence::Down(listed), 0),
        sent(3, 1, "as @prompts/fix.md says", &["prompts/fix.md"])
    );

    // Where the files cannot be listed, it goes as it was written.
    let mut other = super::app();
    other.open();
    other.begin("mail @max about it".into());
    other.handle(head(0), 0);

    let error = lh_session::protocol::WireError::from(&lh_core::Error::new("UnknownProfile"));
    let failed = Down::Failed { tag: 2, error };
    assert_eq!(
        other.handle(Occurrence::Down(failed), 0),
        sent(3, 1, "mail @max about it", &[])
    );
}

#[test]
fn an_at_where_a_word_begins_names_a_file_and_the_prompt_goes_with_it() {
    let mut app = offered();

    // The list is as the owner last gave it, and is asked for again.
    kind(&mut app, "as ");
    assert_eq!(press(&mut app, char('@')), [files(3)]);
    assert_eq!(app.focus(), Focus::Menu);

    assert!(border(&mut app).starts_with("─ send along · a file of a mount ─"));

    let screen = text(&mut app);
    assert!(screen.contains("prompts/fix.md"));
    assert!(screen.contains("skill/review/SKILL.md  How a change is reviewed."));

    // What is typed chooses, by the name or by what the file is for.
    kind(&mut app, "reviewed");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);

    kind(&mut app, "says");
    let screen = text(&mut app);
    assert!(screen.contains("as @skill/review/SKILL.md says"));
    assert!(border(&mut app).ends_with("sends 1 file along ─"));

    let text = "as @skill/review/SKILL.md says";
    assert_eq!(
        enter(&mut app),
        sent(4, 1, text, &["skill/review/SKILL.md"])
    );

    // The command does the same from anywhere in a draft.
    kind(&mut app, "do");
    press(&mut app, control('p'));
    kind(&mut app, "load");
    enter(&mut app);
    kind(&mut app, "fix");
    enter(&mut app);
    assert_eq!(
        enter(&mut app),
        sent(5, 2, "do @prompts/fix.md ", &["prompts/fix.md"])
    );
}

#[test]
fn what_names_no_file_stays_the_text_it_was_typed_as() {
    let mut app = offered();

    // Inside a word the sign is a letter like any other.
    kind(&mut app, "a@b ");
    assert_eq!(app.focus(), Focus::Composer);

    // Inline `@` stays open on zero-match letters so Backspace can fix typos,
    // and falls back to literal draft text on Space (or Enter with no match).
    press(&mut app, char('@'));
    kind(&mut app, "max");
    assert_eq!(app.focus(), Focus::Menu);
    kind(&mut app, " ");
    assert_eq!(app.focus(), Focus::Composer);

    press(&mut app, char('@'));
    kind(&mut app, " ");
    assert_eq!(app.focus(), Focus::Composer);

    // Only a name the owner listed goes along, once, and a sentence may
    // end at it.
    app.handle(
        Occurrence::Paste("@nosuch/file @prompts/fix.md, @prompts/fix.md.".into()),
        0,
    );

    let text = "a@b @max @ @nosuch/file @prompts/fix.md, @prompts/fix.md.";
    assert_eq!(enter(&mut app), sent(4, 1, text, &["prompts/fix.md"]));

    // Leaving the list leaves the draft as it was.
    press(&mut app, char('@'));
    kind(&mut app, "fix");
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(enter(&mut app).is_empty());

    // Where no mount gives a file, the sign is text.
    let mut bare = following();
    kind(&mut bare, "@prompts/fix.md");
    assert_eq!(enter(&mut bare), sent(3, 1, "@prompts/fix.md", &[]));

    kind(&mut bare, "/load");
    enter(&mut bare);
    assert!(super::text(&mut bare).contains("no mount of the profile holds a file"));
}

#[test]
fn a_prompt_sent_again_goes_with_its_files_again() {
    let mut app = offered();

    app.handle(Occurrence::Paste("@prompts/fix.md".into()), 0);
    let prompt = sent(3, 1, "@prompts/fix.md", &["prompts/fix.md"]);
    assert_eq!(enter(&mut app), prompt);

    app.handle(Occurrence::Lost(None), 0);
    app.handle(Occurrence::Found, 10);

    // Followed again, it goes again; and the files are asked for again: the
    // owner may be another.
    let mut again = sent(5, 1, "@prompts/fix.md", &["prompts/fix.md"]);
    again.push(files(6));
    assert_eq!(app.handle(head(0), 20), again);
}

#[test]
fn what_went_along_is_the_detail_of_a_prompt_and_only_the_person_s_part_comes_back() {
    let mut app = following();
    let whole = "as @prompts/fix.md says\n\nFix it.\nThen test it.";
    let prompt = json!({
        "type": "message", "input": 1,
        "message": {"role": "user", "content": whole, "own": 23},
    });
    let input = json!({
        "type": "input", "id": 1, "client": ME, "key": 1,
        "text": whole, "own": 23, "at_ms": 1,
    });

    // While it waits, it is what the person wrote.
    app.handle(recorded(0, input), 0);
    let screen = text(&mut app);
    assert!(screen.contains("queued · as @prompts/fix.md says"));
    assert!(!screen.contains("Fix it."));

    let records = [started(1), prompt, answer("done"), done(1)];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64 + 1, record), 0);
    }

    // In the history it folds what went with it.
    let screen = text(&mut app);
    assert!(screen.contains("▸ as @prompts/fix.md says"));
    assert!(screen.contains("sent along · 2 lines"));
    assert!(!screen.contains("Fix it."));

    // A press on its head opens what went with it.
    let row = text(&mut app)
        .lines()
        .position(|line| line.contains("▸ as @prompts/fix.md says"))
        .unwrap() as u16;
    press_head(&mut app, row);

    let screen = text(&mut app);
    assert!(screen.contains("▾ as @prompts/fix.md says"));
    assert!(screen.contains("Then test it."));

    // Going back to before it gives back what is sent again, to be sent
    // with the file as it then is.
    kind(&mut app, "/timeline");
    enter(&mut app);
    // The end the conversation is in comes first: the prompt before it is
    // the one to go back to.
    press(&mut app, Key::new(Code::Up));
    assert_eq!(enter(&mut app), rewind(1, 1));
    app.handle(recorded(5, json!({"type": "rewind", "to": 1})), 0);
    assert_eq!(app.focus(), Focus::Composer);

    let listed = Down::Loadable {
        tag: 2,
        files: vec![file("prompts/fix.md", "")],
    };
    app.handle(Occurrence::Down(listed), 0);
    assert_eq!(
        enter(&mut app),
        sent(4, 1, "as @prompts/fix.md says", &["prompts/fix.md"])
    );
}

#[test]
fn inline_at_keeps_typos_editable_and_explicit_load_never_auto_ejects() {
    let mut app = offered();

    // Typo during inline `@`: stays open, Backspace fixes it, Enter picks the file.
    press(&mut app, char('@'));
    kind(&mut app, "fxz");
    assert_eq!(app.focus(), Focus::Menu);
    press(&mut app, Key::new(Code::Backspace));
    press(&mut app, Key::new(Code::Backspace));
    kind(&mut app, "ix");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("@prompts/fix.md "));

    // Enter with zero matches on inline `@` falls back to literal draft text.
    press(&mut app, char('@'));
    kind(&mut app, "someone");
    assert_eq!(app.focus(), Focus::Menu);
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("@prompts/fix.md @someone"));

    // Explicit `/load` never auto-ejects on typo or Space, and comes back to
    // the draft once a file is chosen.
    press(&mut app, control('p'));
    kind(&mut app, "load");
    enter(&mut app);
    assert_eq!(app.focus(), Focus::Menu);

    kind(&mut app, "nope ");
    assert_eq!(app.focus(), Focus::Menu);
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    press(&mut app, control('u'));
    kind(&mut app, "review");
    enter(&mut app);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("@skill/review/SKILL.md"));
}

#[test]
fn sends_files_along_badge_is_muted_and_keeps_runs_visible() {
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
    app.handle(
        Occurrence::Down(Down::Loadable {
            tag: 2,
            files: vec![file("prompts/fix.md", "")],
        }),
        0,
    );
    app.handle(Occurrence::Paste("@prompts/fix.md".into()), 0);

    let screen = app.screen(0);
    let border_line = screen
        .lines
        .iter()
        .find(|line| line.text().contains("sends 1 file along"))
        .expect("border line");
    assert!(
        border_line.text().contains("main"),
        "{}",
        border_line.text()
    );
    assert!(
        border_line
            .spans
            .iter()
            .filter(|span| span.text.contains("sends 1 file along"))
            .all(|span| span.style == Style::Muted),
        "{:?}",
        border_line.spans
    );
}
