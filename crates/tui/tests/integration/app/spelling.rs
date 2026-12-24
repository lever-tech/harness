//! The misspelled words of the draft: marked as it is written, corrected from
//! a menu, and taken for words.
use super::*;
use lh_front::line::Style;
use lh_spell::{Dictionary, Speller};

/// An app that knows these words.
fn checked(words: &[&str]) -> App {
    let dic = format!("{}\n{}\n", words.len(), words.join("\n"));
    let dictionary = Dictionary::read(b"SET UTF-8\n", dic.as_bytes()).unwrap();
    let mut app = following();
    let ready = Occurrence::Speller {
        speller: Some(Speller::new(vec![dictionary], [])),
        problem: None,
    };

    assert!(app.handle(ready, 0).is_empty());
    app
}

/// What the screen marks as misspelled, in order.
fn marked(app: &mut App) -> Vec<String> {
    (app.screen(0).lines.iter())
        .flat_map(|line| &line.spans)
        .filter(|span| span.style == Style::Misspelled)
        .map(|span| span.text.clone())
        .collect()
}

fn ask(app: &mut App) {
    press(app, key("alt+g"));
    press(app, char('z'));
}

fn shown_draft(app: &mut App) -> String {
    let screen = text(app);

    screen.lines().last().unwrap().trim_end().to_owned()
}

#[test]
fn a_word_is_marked_once_it_is_written() {
    let mut app = checked(&["fix", "the", "line"]);

    kind(&mut app, "fix teh");
    assert!(marked(&mut app).is_empty(), "it is still being typed");

    kind(&mut app, " line");
    assert_eq!(marked(&mut app), ["teh"]);

    // The query of a menu is no draft.
    press(&mut app, control('p'));
    kind(&mut app, "teh line");
    assert!(marked(&mut app).is_empty());
}

#[test]
fn the_word_nearest_the_caret_is_corrected_and_undo_brings_it_back() {
    let mut app = checked(&["fix", "the", "line"]);

    kind(&mut app, "fxi teh line");
    ask(&mut app);
    assert!(
        border(&mut app).starts_with("─ spell · teh"),
        "{}",
        border(&mut app)
    );

    assert!(enter(&mut app).is_empty());
    assert_eq!(shown_draft(&mut app), "fxi the line");
    assert_eq!(marked(&mut app), ["fxi"]);

    // The caret stayed at the end: what is typed goes on from there.
    kind(&mut app, " fix");
    assert_eq!(shown_draft(&mut app), "fxi the line fix");

    press(&mut app, control('z'));
    press(&mut app, control('z'));
    assert_eq!(shown_draft(&mut app), "fxi teh line");
}

#[test]
fn a_word_added_is_marked_no_more_and_is_given_to_keep() {
    let mut app = checked(&["ask", "now"]);

    kind(&mut app, "ask axseem now");
    assert_eq!(marked(&mut app), ["axseem"]);

    ask(&mut app);
    kind(&mut app, "add");
    assert_eq!(enter(&mut app), [Intent::Learn("axseem".into())]);
    assert!(marked(&mut app).is_empty());
    assert_eq!(shown_draft(&mut app), "ask axseem now");
}

#[test]
fn with_nothing_to_correct_it_says_so_and_with_no_dictionary_it_is_not_offered() {
    let mut app = checked(&["fix"]);
    kind(&mut app, "fix");
    ask(&mut app);
    assert!(border(&mut app).contains("no misspelled word here"));

    let mut app = following();
    kind(&mut app, "teh teh");
    assert!(marked(&mut app).is_empty());
    press(&mut app, control('p'));
    kind(&mut app, "spell");
    assert!(!text(&mut app).contains("correct a misspelled word"));
}

#[test]
fn a_word_broken_over_two_rows_is_marked_in_both() {
    let mut app = checked(&["fix"]);
    let long = "q".repeat(120);

    kind(&mut app, &format!("{long} fix"));
    assert_eq!(marked(&mut app).concat(), long);
    assert!(marked(&mut app).len() > 1);
}

#[test]
fn a_dictionary_that_is_missing_is_said() {
    let mut app = following();
    let failed = Occurrence::Speller {
        speller: None,
        problem: Some("spelling: no dictionary xx can be read".into()),
    };

    app.handle(failed, 0);
    assert!(border(&mut app).contains("no dictionary xx"));
}
