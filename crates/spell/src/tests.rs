#![expect(
    clippy::single_range_in_vec_init,
    reason = "one marked word is a list of one range"
)]
use super::*;

/// The marked words of `text`, with no caret in it.
fn marked<'a>(speller: &mut Speller, text: &'a str) -> Vec<&'a str> {
    (speller.misspelled(text, 0..text.len(), None).into_iter())
        .map(|range| &text[range])
        .collect()
}

fn english() -> Speller {
    Speller::new(vec![Dictionary::bundled().unwrap()], [])
}

/// A dictionary of just these words.
fn of(words: &[&str]) -> Dictionary {
    let dic = format!("{}\n{}\n", words.len(), words.join("\n"));

    Dictionary::read(b"SET UTF-8\n", dic.as_bytes()).unwrap()
}

#[test]
fn a_misspelled_word_is_marked_and_the_right_one_offered() {
    let mut speller = english();

    assert_eq!(
        marked(&mut speller, "fix teh parser, pleese."),
        ["teh", "pleese"]
    );
    assert_eq!(marked(&mut speller, "the tunr's end"), ["tunr's"]);
    assert!(speller.suggest("teh").contains(&"the".to_owned()));
    assert!(speller.suggest("teh").len() <= SUGGESTIONS);
}

#[test]
fn what_is_no_prose_is_passed_over() {
    let mut speller = english();

    for text in [
        "run `carggo tset --lokced` now",
        "run ``a ` tset`` now",
        "see crates/spel/lbi.rs and foo.rs and std::fmt",
        "ask @smbody, htps://exmple.com, me@exmple.com",
        "set FOO_BRA=bza $HMOE --lokced -vrebose #isue",
        "call frobnciate() and prntln!(x)",
        "the HTTPX getElmentById JSNO v2beta 3rdd",
        "```\ntset teh\n```",
        "~~~sh\ntset ``` teh\n~~~",
        "Don't, don\u{2019}t, i'm, we're, 'quoted' and (bracketed) - \"so\"",
        "refactor the config repo's worktrees in the TUI",
        "ok, the turn's reply is the call's",
    ] {
        assert!(marked(&mut speller, text).is_empty(), "{text}");
    }

    // A block that ended is over, and a backtick with no other opens nothing.
    assert_eq!(marked(&mut speller, "```\ntset\n```\nteh end"), ["teh"]);
    assert_eq!(marked(&mut speller, "teh ` alone"), ["teh"]);
}

#[test]
fn the_word_behind_the_caret_is_still_being_typed() {
    let mut speller = english();
    let text = "fix teh";

    assert!(speller.misspelled(text, 0..7, Some(7)).is_empty());
    assert_eq!(speller.misspelled(text, 0..7, Some(5)), [4..7]);
    assert_eq!(speller.misspelled("fix teh ", 0..8, Some(8)), [4..7]);
}

#[test]
fn only_the_words_in_sight_are_read_and_each_whole() {
    let mut speller = english();
    let text = "teh one\nteh two\nteh three";

    assert_eq!(speller.misspelled(text, 10..12, None), [8..11]);
    assert_eq!(speller.misspelled(text, 12..13, None), []);
    assert_eq!(speller.misspelled(text, 0..0, None), []);
    // The range may end inside a character's word, and never splits it.
    assert_eq!(speller.misspelled("naïvve", 0..3, None), [0..7]);
}

#[test]
fn a_line_in_a_language_not_held_is_not_marked() {
    let mut speller = english();

    let german = "bitte prüfe die Zeile und korrigiere den Fehler";
    let mixed = format!("{german}\nfix teh line");

    assert!(marked(&mut speller, german).is_empty());
    assert_eq!(marked(&mut speller, &mixed), ["teh"]);
    // An alphabet with no dictionary is never wrong, one word or many.
    assert!(marked(&mut speller, "виправ це").is_empty());
    assert!(marked(&mut speller, "修正 これ").is_empty());
}

#[test]
fn a_word_of_any_dictionary_is_right() {
    let mut speller = Speller::new(
        vec![
            of(&["виправ", "п'ять", "рядок"]),
            Dictionary::bundled().unwrap(),
        ],
        [],
    );

    assert_eq!(
        marked(&mut speller, "виправ п\u{2019}ять рядкк and teh line"),
        ["рядкк", "teh"]
    );
    // What is offered is of the alphabet the word is in.
    assert!(speller.suggest("рядкк").contains(&"рядок".to_owned()));
}

#[test]
fn a_word_taught_is_right_from_then_on_in_any_case() {
    let mut speller = english();

    assert_eq!(marked(&mut speller, "ask axseem"), ["axseem"]);
    assert!(speller.learn("Axseem"));
    assert!(!speller.learn("axseem"));
    assert!(marked(&mut speller, "ask axseem, Axseem's").is_empty());

    assert!(!speller.learn(""));
    assert!(!speller.learn(&"a".repeat(WORD_BYTES + 1)));
}

#[test]
fn what_is_kept_is_bounded() {
    let mut speller = english();
    let name = |mut n: usize| {
        let mut name = String::from("zq");

        for _ in 0..4 {
            name.push(char::from(b'a' + (n % 26) as u8));
            n /= 26;
        }
        name
    };

    for n in 0..MEMO + 10 {
        speller.right(&name(n));
    }
    assert!(speller.memo.len() <= MEMO);

    for n in 0..WORDS + 10 {
        speller.learn(&name(n));
    }
    assert_eq!(speller.known.len(), WORDS);
}

#[test]
fn what_is_no_dictionary_is_refused() {
    assert!(Dictionary::read(b"SET UTF-8\n", b"").is_none());
    assert!(Dictionary::read(b"SET NONSUCH\n", b"1\nword\n").is_none());
    assert!(Dictionary::read(b"SET UTF-8\n", "1\n한국\n".as_bytes()).is_none());
}
