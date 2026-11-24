//! Files sent along with a prompt: named in the draft, listed by the
//! owner, and shown apart from what the person wrote.
use super::*;
use lh_session::protocol::Loadable;
use serde_json::json;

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
    assert!(screen.contains(" sends 1 file along ─"));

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

    // What leaves no file to choose was never a name, nor is a lone sign.
    press(&mut app, char('@'));
    kind(&mut app, "max");
    assert_eq!(app.focus(), Focus::Composer);
    kind(&mut app, " ");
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

    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    enter(&mut app);
    let screen = text(&mut app);
    assert!(screen.contains("▾ as @prompts/fix.md says"));
    assert!(screen.contains("Then test it."));

    // Going back to before it gives back what is sent again, to be sent
    // with the file as it then is.
    press(&mut app, char('r'));
    enter(&mut app);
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
