//! The one menu, by itself: typing filters, the cursor chooses.
use lh_front::keys::{Code, Key};
use lh_front::{Line, line::Style};
use lh_view::{
    command::Way,
    menu::{Item, Menu},
};

fn item(name: &str, about: &str, aside: &str) -> Item<&'static str> {
    Item {
        name: name.into(),
        about: about.into(),
        aside: aside.into(),
        value: Box::leak(name.to_owned().into_boxed_str()),
    }
}

fn commands() -> Menu<&'static str> {
    let items = vec![
        item("stop", "stop the turn", "ctrl+c"),
        item("compact", "summarize the context now", ""),
        item("name", "name the session", ""),
        item("effort", "change the effort", ""),
    ];

    Menu::new("commands", items)
}

fn kind<T>(menu: &mut Menu<T>, text: &str) {
    for ch in text.chars() {
        menu.key(Key::new(Code::Char(ch)));
    }
}

/// The names the query leaves, as the screen lists them.
fn listed<T>(menu: &mut Menu<T>) -> Vec<String> {
    let (lines, _) = menu.screen(40, 12);
    let rows = lines[2..].iter().map(Line::text);

    rows.filter(|row| !row.is_empty())
        .map(|row| row.split_whitespace().next().unwrap().to_owned())
        .collect()
}

#[test]
fn typing_leaves_what_holds_every_word_and_names_that_begin_with_it_first() {
    let mut menu = commands();
    assert_eq!(listed(&mut menu), ["stop", "compact", "name", "effort"]);
    assert_eq!(menu.chosen(), Some(&"stop"));

    // `name` begins with it; the others only hold it.
    kind(&mut menu, "N");
    assert_eq!(listed(&mut menu), ["name", "stop", "compact", "effort"]);
    assert_eq!(menu.chosen(), Some(&"name"));

    kind(&mut menu, "ow the");
    assert_eq!(menu.query(), "Now the");
    assert_eq!(listed(&mut menu), ["compact"]);

    kind(&mut menu, " zz");
    assert!(listed(&mut menu).is_empty());
    assert_eq!(menu.chosen(), None);

    // Taking text away brings the items back.
    for _ in 0..10 {
        menu.key(Key::new(Code::Backspace));
    }
    assert_eq!(listed(&mut menu).len(), 4);
}

#[test]
fn the_cursor_stops_at_either_end_and_completing_takes_its_name() {
    let mut menu = commands();

    menu.step(Way::Back);
    assert_eq!(menu.chosen(), Some(&"stop"));

    for _ in 0..9 {
        menu.step(Way::On);
    }
    assert_eq!(menu.chosen(), Some(&"effort"));

    menu.complete();
    assert_eq!(menu.query(), "effort");
    assert_eq!(listed(&mut menu), ["effort"]);
}

#[test]
fn the_screen_is_the_title_the_query_and_the_list_with_the_cursor_in_sight() {
    let mut menu = commands();
    kind(&mut menu, "s");

    let (lines, caret) = menu.screen(40, 4);
    let text: Vec<String> = lines.iter().map(Line::text).collect();

    assert_eq!(
        text,
        [
            "─ commands ─────────────────────────────",
            "s",
            "stop     stop the turn            ctrl+c",
            "compact  summarize the context now",
        ]
    );
    assert_eq!(caret, Some((1, 1)));

    // The row the cursor is on stands out; the others do not.
    let badge = |line: &Line| {
        line.spans
            .iter()
            .all(|(style, _)| *style == Style::Selection)
    };
    assert!(badge(&lines[2]) && !badge(&lines[3]));

    // Two rows of list: stepping past them scrolls, and back again.
    menu.step(Way::On);
    menu.step(Way::On);
    let (lines, _) = menu.screen(40, 4);
    assert!(lines[2].text().starts_with("compact") && lines[3].text().starts_with("name"));
    assert!(badge(&lines[3]));

    menu.step(Way::Back);
    menu.step(Way::Back);
    let (lines, _) = menu.screen(40, 4);
    assert!(lines[2].text().starts_with("stop") && badge(&lines[2]));

    // Too narrow for the aside, it is the aside that gives way.
    let (lines, _) = menu.screen(24, 4);
    assert_eq!(lines[2].text(), "stop     stop the turn");
}

#[test]
fn a_long_about_is_cut_to_leave_the_aside_its_place() {
    let about = "done · the parser now reads every form of include there is";
    let mut menu = Menu::new("sessions", vec![item("fix", about, "ab12cd · 2m")]);

    let (lines, _) = menu.screen(50, 4);
    assert_eq!(
        lines[2].text(),
        "fix  done · the parser now reads eve…  ab12cd · 2m"
    );

    // All of it fits: nothing is cut.
    let (lines, _) = menu.screen(80, 4);
    let whole = format!("fix  {about}");
    assert_eq!(lines[2].text(), format!("{whole:<69}ab12cd · 2m"));

    // Too little of it would stay: the aside gives way, and then the end.
    let (lines, _) = menu.screen(40, 4);
    assert_eq!(lines[2].text(), "fix  done · the parser now reads every …");
}

#[test]
fn with_nothing_to_list_what_is_typed_is_all_there_is() {
    let mut menu: Menu<()> = Menu::new("name", Vec::new()).typed("review");

    assert_eq!(menu.chosen(), None);
    assert_eq!(menu.query(), "review");

    menu.paste(" of the\nparser");
    assert_eq!(menu.query(), "review of the\nparser");

    let (lines, caret) = menu.screen(20, 9);
    assert_eq!(lines.len(), 9);
    assert_eq!(lines[1].text(), "review of the");
    assert_eq!(caret, Some((2, 6)));
}
