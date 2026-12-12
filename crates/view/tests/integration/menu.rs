//! The one menu, by itself: typing filters, the cursor chooses, and what it
//! lists stands over the border and the query at the bottom of the screen.
use lh_front::keys::{Code, Key};
use lh_front::{Line, line::Style, width::columns};
use lh_view::{
    command::Way,
    menu::{Hit, Item, Menu},
};

fn item(name: &str, about: &str, aside: &str) -> Item<&'static str> {
    Item {
        name: name.into(),
        about: about.into(),
        aside: aside.into(),
        depth: 0,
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

/// The row of the border of the query: the first from the bottom that is one.
fn border(lines: &[Line]) -> usize {
    let text: Vec<String> = lines.iter().map(Line::text).collect();

    text.iter().rposition(|row| row.starts_with('─')).unwrap()
}

/// What the menu lists, as the screen shows it over the border.
fn listed<T>(menu: &mut Menu<T>) -> Vec<String> {
    let (lines, _) = menu.screen(40, 12, None);
    let border = border(&lines);
    let rows = lines[..border].iter().map(Line::text);

    rows.filter(|row| !row.is_empty())
        .map(|row| row.split_whitespace().next().unwrap().to_owned())
        .collect()
}

#[test]
fn typing_leaves_what_holds_every_word_and_stands_the_best_against_the_query() {
    let mut menu = commands();
    assert_eq!(listed(&mut menu), ["effort", "name", "compact", "stop"]);
    assert_eq!(menu.chosen(), Some(&"stop"));

    // `name` begins with it, so it stands against the query; the others
    // only hold it, above it.
    kind(&mut menu, "N");
    assert_eq!(listed(&mut menu), ["effort", "compact", "stop", "name"]);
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
fn clearing_the_query_lists_all_of_it_again() {
    let mut menu = commands();
    kind(&mut menu, "compact");
    assert_eq!(listed(&mut menu), ["compact"]);

    // From the middle of what was typed, as from its end.
    menu.key(Key::new(Code::Left));
    menu.key(Key::new(Code::Left));
    menu.clear_query();
    assert_eq!(menu.query(), "");
    assert_eq!(listed(&mut menu), ["effort", "name", "compact", "stop"]);
    assert_eq!(menu.chosen(), Some(&"stop"));

    menu.key(Key::control('z'));
    assert_eq!(menu.query(), "compact");
    assert_eq!(listed(&mut menu), ["compact"]);
}
#[test]
fn the_cursor_stops_at_either_end_and_completing_takes_its_name() {
    let mut menu = commands();

    // It opens at the foot, on the first of the list, against the query:
    // the arrow down has nowhere to go.
    menu.step(Way::On);
    assert_eq!(menu.chosen(), Some(&"stop"));

    for _ in 0..9 {
        menu.step(Way::Back);
    }
    assert_eq!(menu.chosen(), Some(&"effort"));

    menu.complete();
    assert_eq!(menu.query(), "effort");
    assert_eq!(listed(&mut menu), ["effort"]);
}
#[test]
fn the_list_stands_over_the_border_and_the_query_with_the_cursor_in_sight() {
    let mut menu = commands();
    kind(&mut menu, "s");

    let (lines, caret) = menu.screen(40, 4, None);
    let text: Vec<String> = lines.iter().map(Line::text).collect();

    assert_eq!(
        text,
        [
            "compact  summarize the context now",
            "stop     stop the turn            ctrl+c",
            "─ commands ─────────────────────── 3/3 ─",
            "s",
        ]
    );
    assert_eq!(caret, Some((3, 1)));

    // The row the cursor is on stands on the ground of the selection, as a
    // row of the history does; the others do not. It is the best of them,
    // against the border.
    let chosen = |line: &Line| line.paper == Some(Style::Selection);
    assert!(chosen(&lines[1]) && !chosen(&lines[0]));
    assert!(
        lines[1]
            .spans
            .iter()
            .all(|span| matches!(span.style, Style::Selection | Style::Match))
    );

    // Two rows of list: stepping up past them scrolls toward the weaker
    // matches, and back down brings the best against the query again.
    menu.step(Way::Back);
    menu.step(Way::Back);
    let (lines, _) = menu.screen(40, 4, None);
    assert!(lines[0].text().starts_with("name") && lines[1].text().starts_with("compact"));
    assert!(chosen(&lines[0]));

    menu.step(Way::On);
    menu.step(Way::On);
    let (lines, _) = menu.screen(40, 4, None);
    assert!(lines[1].text().starts_with("stop") && chosen(&lines[1]));

    // Too narrow for the aside, it is the aside that gives way.
    let (lines, _) = menu.screen(24, 4, None);
    assert_eq!(lines[1].text(), "stop     stop the turn");
}

#[test]
fn a_long_about_is_cut_to_leave_the_aside_its_place() {
    let about = "done · the parser now reads every form of include there is";
    let mut menu = Menu::new("sessions", vec![item("fix", about, "ab12cd · 2m")]);

    let (lines, _) = menu.screen(50, 4, None);
    assert_eq!(
        lines[1].text(),
        "fix  done · the parser now reads eve…  ab12cd · 2m"
    );

    // All of it fits: nothing is cut.
    let (lines, _) = menu.screen(80, 4, None);
    let whole = format!("fix  {about}");
    assert_eq!(lines[1].text(), format!("{whole:<69}ab12cd · 2m"));

    // Too little of it would stay: the aside gives way, and then the end.
    let (lines, _) = menu.screen(40, 4, None);
    assert_eq!(lines[1].text(), "fix  done · the parser now reads every …");
}

#[test]
fn a_notice_stands_over_the_border_and_the_list_gives_it_a_row() {
    let mut menu = commands();
    let notice = Line::new(Style::Notice, "the profile is now sol");

    let (lines, caret) = menu.screen(40, 6, Some(notice));
    let text: Vec<String> = lines.iter().map(Line::text).collect();

    assert_eq!(
        text,
        [
            "name     name the session",
            "compact  summarize the context now",
            "stop     stop the turn            ctrl+c",
            "the profile is now sol",
            "─ commands ─────────────────────── 4/4 ─",
            "",
        ]
    );
    assert_eq!(caret, Some((5, 0)));

    // No row to spare over the border: the notice waits.
    let notice = Line::new(Style::Notice, "the profile is now sol");
    let (lines, _) = menu.screen(40, 2, Some(notice));
    assert_eq!(
        lines.iter().map(Line::text).collect::<Vec<_>>(),
        ["─ commands ─────────────────────── 4/4 ─", ""]
    );
}
#[test]
fn a_press_chooses_on_a_row_of_the_list_and_on_no_other() {
    let mut menu = commands();
    menu.screen(40, 8, None);

    // Four items stand against the border and the query, and the blanks
    // are above them: nothing takes a press but a painted row.
    assert!(menu.hit(0, 0, 40).is_none());
    assert!(menu.hit(1, 0, 40).is_none());
    assert!(menu.hit(2, 0, 40).is_some());
    assert_eq!(menu.chosen(), Some(&"effort"));
    assert!(menu.hit(5, 0, 40).is_some());
    assert_eq!(menu.chosen(), Some(&"stop"));
    assert!(menu.hit(6, 0, 40).is_none());
    assert!(menu.hit(7, 0, 40).is_none());
    assert_eq!(menu.chosen(), Some(&"stop"));

    // Scrolled, a row is the item drawn on it.
    menu.step(Way::Back);
    let (lines, _) = menu.screen(40, 4, None);
    assert!(lines[0].text().starts_with("name"));

    assert!(menu.hit(0, 0, 40).is_some());
    assert_eq!(menu.chosen(), Some(&"name"));
    assert!(menu.hit(1, 0, 40).is_some());
    assert_eq!(menu.chosen(), Some(&"compact"));
    assert!(menu.hit(2, 0, 40).is_none() && menu.hit(3, 0, 40).is_none());
}
#[test]
fn with_nothing_to_list_what_is_typed_is_all_there_is() {
    let mut menu: Menu<()> = Menu::new("name", Vec::new()).typed("review");

    assert_eq!(menu.chosen(), None);
    assert_eq!(menu.query(), "review");

    // Single-line by default: pasted newlines become spaces, newline chords do nothing.
    menu.paste(" of the\nparser");
    assert_eq!(menu.query(), "review of the parser");
    menu.key(Key::new(Code::Enter));
    menu.key(Key::control('j'));
    menu.key(Key::control('m'));
    assert_eq!(menu.query(), "review of the parser");

    // No items means no match count on the border.
    let (lines, caret) = menu.screen(20, 9, None);
    assert_eq!(lines.len(), 9);
    assert_eq!(lines[6].text(), "─ name ─────────────");
    assert_eq!(lines[7].text(), "review of the parser");
    assert_eq!(caret, Some((8, 0)));

    // A press on the empty rows above the border chooses nothing.
    assert!(menu.hit(0, 0, 40).is_none());
    assert!(menu.hit(5, 0, 40).is_none());

    // Opting into multiline preserves any already-typed query and keeps newlines.
    let mut multi: Menu<()> = Menu::new("deny", Vec::new()).typed("review").multiline();
    multi.paste(" of the\nparser");
    assert_eq!(multi.query(), "review of the\nparser");
    multi.key(Key::control('j'));
    assert_eq!(multi.query(), "review of the\nparser\n");
}

#[test]
fn the_border_counts_matches_and_tracks_the_cursor() {
    let mut menu = commands();
    let border = |menu: &mut Menu<&'static str>, width| {
        let (lines, _) = menu.screen(width, 6, None);
        lines[4].text()
    };

    // It opens at the foot: the count stands at the last of them, and the
    // arrow up walks it back.
    assert!(border(&mut menu, 40).ends_with(" 4/4 ─"));
    menu.step(Way::Back);
    assert!(border(&mut menu, 40).ends_with(" 3/4 ─"));

    // Narrowing updates the denominator, and the cursor stands on the
    // best of them, against the query: the last.
    kind(&mut menu, "s");
    assert!(border(&mut menu, 40).ends_with(" 3/3 ─"));
    menu.step(Way::Back);
    assert!(border(&mut menu, 40).ends_with(" 2/3 ─"));

    // Zero matches shows 0/{total}.
    kind(&mut menu, "zzz");
    assert!(border(&mut menu, 40).ends_with(" 0/4 ─"));

    // Narrow screens drop the count before overflowing or losing the leading rule.
    menu.clear();
    assert_eq!(border(&mut menu, 4), "────");
}

#[test]
fn the_query_keeps_its_row_and_its_caret_however_few_rows_there_are() {
    for height in 0..=5u16 {
        for width in 0..=4u16 {
            let mut menu = commands();
            let (lines, caret) = menu.screen(width, height, None);
            let at = (width > 0 && height > 0).then(|| (height - 1, 0));

            assert_eq!(lines.len(), usize::from(height), "{width}x{height}");
            assert_eq!(caret, at, "{width}x{height}");

            // The border stands over the query while there are rows for
            // both, and gives way to it when there are not.
            if height >= 2 && width > 0 {
                assert!(lines[usize::from(height) - 2].text().starts_with('─'));
            }
        }
    }
}

#[test]
fn the_cursor_stays_in_sight_and_the_caret_on_the_query_when_the_screen_shrinks() {
    let mut menu = commands();
    menu.step(Way::On);
    menu.step(Way::On);

    for (width, height) in [(40, 12), (20, 3), (12, 2), (8, 1), (1, 1), (40, 12)] {
        let (lines, caret) = menu.screen(width, height, None);

        assert_eq!(lines.len(), usize::from(height), "{width}x{height}");
        assert_eq!(
            caret.map(|(row, _)| row),
            Some(height - 1),
            "{width}x{height}"
        );

        // The rows over the border, and among them the one the cursor is
        // on: one while the border and the query leave a row for it.
        let room = usize::from(height.saturating_sub(2));
        let chosen: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.paper == Some(Style::Selection))
            .map(|(at, _)| at)
            .collect();

        assert_eq!(chosen.len(), usize::from(room > 0), "{width}x{height}");
        assert!(chosen.iter().all(|at| *at < room), "{width}x{height}");
    }
}

/// A menu that lists a tree: two sessions, one with two agents, and one of
/// those with one of its own.
fn sessions() -> Menu<&'static str> {
    let items = vec![
        item("build", "running", "1m").at(0),
        item("lint", "asks you", "2m").at(1),
        item("test", "idle", "3m").at(2),
        item("docs", "done", "4m").at(1),
        item("older", "idle", "5m").at(0),
    ];

    Menu::new("sessions", items)
}

fn named(names: &[(&'static str, usize)]) -> Vec<Item<&'static str>> {
    let items = (names.iter()).map(|(name, depth)| item(name, "", "").at(*depth));

    items.collect()
}

/// The rows the last screen lists, a row each, as they read.
fn rows<T>(menu: &mut Menu<T>, height: u16) -> Vec<String> {
    let (lines, _) = menu.screen(40, height, None);
    let listed = lines[..usize::from(height - 2)].iter().map(Line::text);

    listed.filter(|row| !row.is_empty()).collect()
}

/// The same item of another listing: what `relist` keeps the cursor and
/// the folds by.
fn same(a: &&'static str, b: &&'static str) -> bool {
    a == b
}

/// The rows of the last screen with one space between what they say: where
/// a name, a word of it and the aside stand is the screen's to align.
fn said<T>(menu: &mut Menu<T>, height: u16) -> Vec<String> {
    let rows = rows(menu, height);
    let said = rows
        .iter()
        .map(|row| row.split_whitespace().collect::<Vec<_>>());

    said.map(|words| words.join(" ")).collect()
}

#[test]
fn a_tree_opens_closed_and_only_what_has_children_has_a_chevron() {
    let mut menu = sessions();
    let listed = rows(&mut menu, 12);

    // Every branch opens closed: the roots alone show, climbing up from the
    // query, and a chevron stands only where something waits beneath.
    assert_eq!(listed.len(), 2);
    assert!(listed[0].starts_with("  older"), "{}", listed[0]);
    assert!(listed[1].starts_with("▸ build"), "{}", listed[1]);
    assert_eq!(menu.chosen(), Some(&"build"));

    // Opened where the cursor opens on it, what `build` holds stands under
    // it, each set in by how far beneath its root it is, and its own branch
    // stays closed.
    assert!(menu.fold());
    let listed = rows(&mut menu, 12);
    assert_eq!(listed.len(), 4);
    assert!(listed[0].starts_with("  older"), "{}", listed[0]);
    assert!(listed[1].starts_with("▾ build"), "{}", listed[1]);
    assert!(listed[2].starts_with("  ▸ lint"), "{}", listed[2]);
    assert!(listed[3].starts_with("    docs"), "{}", listed[3]);

    // And under `lint`, opened in turn, the one it holds: nearest its own
    // parent, above what stands beside it.
    menu.step(Way::On);
    assert!(menu.fold());
    let listed = rows(&mut menu, 12);
    assert_eq!(listed.len(), 5);
    assert!(listed[3].starts_with("      test"), "{}", listed[3]);
    assert!(listed[4].starts_with("    docs"), "{}", listed[4]);
}
#[test]
fn closing_a_row_leaves_what_is_beneath_it_out_and_keeps_the_row_chosen() {
    let mut menu = sessions();

    // It opens on `build`, the branch against the query: opened where it
    // stands, and the row keeps the cursor.
    assert_eq!(menu.chosen(), Some(&"build"));
    assert!(menu.fold());
    assert_eq!(menu.chosen(), Some(&"build"));
    assert_eq!(
        said(&mut menu, 12),
        [
            "older idle 5m",
            "▾ build running 1m",
            "▸ lint asks you 2m",
            "docs done 4m"
        ]
    );

    // The row is still the one the cursor is on: the same key closes it.
    assert!(menu.fold());
    assert_eq!(said(&mut menu, 12), ["older idle 5m", "▸ build running 1m"]);

    // A row with nothing beneath it is no fold, and no chevron: it is the
    // choice itself.
    menu.step(Way::Back);
    assert_eq!(menu.chosen(), Some(&"older"));
    assert!(!menu.fold());
    assert_eq!(menu.chosen(), Some(&"older"));
}
#[test]
fn a_fold_inside_a_closed_row_is_as_it_was_when_the_row_opens_again() {
    let mut menu = sessions();

    // On `build`, opened, and in to `lint`, opened over the one it holds.
    assert!(menu.fold());
    menu.step(Way::On);
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert!(menu.fold());
    assert_eq!(rows(&mut menu, 12).len(), 5);

    // Closed over its children, `build` takes `lint` with it; opening it
    // again leaves `lint` as it was left.
    menu.step(Way::Back);
    assert_eq!(menu.chosen(), Some(&"build"));
    assert!(menu.fold());
    assert_eq!(said(&mut menu, 12), ["older idle 5m", "▸ build running 1m"]);
    assert!(menu.fold());
    assert_eq!(
        said(&mut menu, 12),
        [
            "older idle 5m",
            "▾ build running 1m",
            "▾ lint asks you 2m",
            "test idle 3m",
            "docs done 4m"
        ]
    );
}
#[test]
fn the_arrows_close_the_branch_the_cursor_is_on_and_open_it_again() {
    let mut menu = sessions();

    // It opens on `build`, the branch the arrows act on.
    assert_eq!(menu.chosen(), Some(&"build"));

    // In under a branch closed over what it holds: opened where it stands,
    // and the row keeps the cursor.
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"build"));
    assert_eq!(rows(&mut menu, 12).len(), 4);

    // Out of a branch open over them: closed again, the row still chosen.
    assert!(menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"build"));
    assert_eq!(said(&mut menu, 12), ["older idle 5m", "▸ build running 1m"]);

    // Out of a branch closed, with no branch above it: nothing to move to.
    assert!(menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"build"));
    assert_eq!(said(&mut menu, 12), ["older idle 5m", "▸ build running 1m"]);
}
#[test]
fn in_under_an_open_branch_is_its_first_row_and_out_of_a_row_is_the_branch_it_is_in() {
    let mut menu = sessions();

    // On `build`, the branch against the query, opened over the two rows it
    // holds.
    assert_eq!(menu.chosen(), Some(&"build"));
    assert!(menu.browse(Way::On));
    assert_eq!(rows(&mut menu, 12).len(), 4);

    // Down to lint, the first row under it, and in under it: open, the row
    // kept.
    menu.step(Way::On);
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert_eq!(rows(&mut menu, 12).len(), 5);

    // build → lint → test under it.
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"test"));

    // test holds nothing: out of it is lint, the branch it stands under.
    assert!(menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"lint"));

    // Out of lint, open over test: closed where it stands.
    assert!(menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert_eq!(
        said(&mut menu, 12),
        [
            "older idle 5m",
            "▾ build running 1m",
            "▸ lint asks you 2m",
            "docs done 4m"
        ]
    );

    // In under it again: open once more, the row kept.
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert_eq!(rows(&mut menu, 12).len(), 5);

    // Closed and nested, out of it is the branch it stands under.
    assert!(menu.browse(Way::Back));
    assert!(menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"build"));

    // And out of build, open over both of them: closed with them.
    assert!(menu.browse(Way::Back));
    assert_eq!(said(&mut menu, 12), ["older idle 5m", "▸ build running 1m"]);
}
#[test]
fn in_at_a_row_with_nothing_beneath_it_is_the_row_after_what_its_branch_holds() {
    let mut menu = sessions();

    // On `build`, the branch against the query, and the tree opened as the
    // rows are walked into.
    assert_eq!(menu.chosen(), Some(&"build"));
    assert!(menu.browse(Way::On));
    menu.step(Way::On);
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert!(menu.browse(Way::On));
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"test"));

    // test holds nothing: in from it is past everything lint holds, the row
    // after it.
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"docs"));

    // docs holds nothing, and the branch that comes first stands last:
    // there is no row after what build holds, so in from it keeps the row,
    // and out of it is the branch it stands in.
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"docs"));
    assert!(menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"build"));

    // An earlier branch stands above it: in from a row of it with nothing
    // beneath is the row after all that branch holds, there.
    menu.step(Way::Back);
    assert_eq!(menu.chosen(), Some(&"older"));
    assert!(menu.browse(Way::On));
    assert_eq!(menu.chosen(), Some(&"build"));
}
#[test]
fn a_query_and_a_flat_list_leave_the_arrows_to_the_caret() {
    // A list with nothing beneath anything is no tree: the arrows are not
    // its to move.
    let mut flat = commands();
    assert!(!flat.browse(Way::On));
    assert!(!flat.browse(Way::Back));
    assert_eq!(flat.chosen(), Some(&"stop"));

    // A tree the query has narrowed is flat: the row stands, the folds
    // stand, and the caret is the key's.
    let mut menu = sessions();
    assert!(menu.fold());
    menu.step(Way::On);
    assert!(menu.fold());
    kind(&mut menu, "test");
    let (_, caret) = menu.screen(40, 12, None);
    assert_eq!(caret, Some((11, 4)));
    assert!(!menu.browse(Way::On));
    assert!(!menu.browse(Way::Back));
    assert_eq!(menu.chosen(), Some(&"test"));

    menu.key(Key::new(Code::Left));
    let (_, moved) = menu.screen(40, 12, None);
    assert_eq!(moved, Some((11, 3)));

    // Nothing typed again: the tree as the folds left it.
    menu.clear();
    assert_eq!(said(&mut menu, 12)[3], "test idle 3m");
}
#[test]
fn what_is_typed_searches_every_row_and_clearing_it_brings_the_folds_back() {
    let mut menu = sessions();

    // On `build`, opened, and in to `lint`, opened and closed again over
    // the one it holds.
    assert!(menu.fold());
    menu.step(Way::On);
    assert!(menu.fold());
    assert!(menu.fold());
    assert!(!rows(&mut menu, 12).iter().any(|row| row.contains("test")));

    // Found inside a closed row, and listed flat: no chevron, and no fold
    // to make of it.
    kind(&mut menu, "test");
    assert_eq!(said(&mut menu, 12), ["test idle 3m"]);
    assert_eq!(menu.chosen(), Some(&"test"));
    assert!(!menu.fold());

    // Nothing typed: the tree again, with the row still closed.
    menu.clear();
    assert!(rows(&mut menu, 12)[2].starts_with("  ▸ lint"));

    // A name is found by what it is called, not by how far in it stands.
    kind(&mut menu, "lin");
    assert_eq!(said(&mut menu, 12), ["lint asks you 2m"]);
}
#[test]
fn an_open_row_stays_open_when_the_list_changes_and_is_left_where_it_is_no_parent() {
    let mut menu = sessions();
    assert!(menu.fold());
    menu.step(Way::On);
    assert!(menu.fold());

    // The list comes again, the same: what was opened is still open.
    let listed = named(&[
        ("build", 0),
        ("lint", 1),
        ("test", 2),
        ("docs", 1),
        ("older", 0),
    ]);
    menu.relist(listed, same);
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert!(rows(&mut menu, 12)[2].starts_with("  ▾ lint"));

    // The agent beneath `lint` goes: it is no parent any more, and has no
    // chevron to open.
    let listed = named(&[("build", 0), ("lint", 1), ("docs", 1), ("older", 0)]);
    menu.relist(listed, same);
    assert!(rows(&mut menu, 12)[2].starts_with("    lint"));
    assert!(!menu.fold());

    // A new agent beneath it arrives closed, as every branch does.
    let listed = named(&[
        ("build", 0),
        ("lint", 1),
        ("fresh", 2),
        ("docs", 1),
        ("older", 0),
    ]);
    menu.relist(listed, same);
    assert!(rows(&mut menu, 12)[2].starts_with("  ▸ lint"));
}
#[test]
fn a_press_on_the_chevron_folds_and_a_press_elsewhere_on_the_row_chooses() {
    let mut menu = sessions();
    menu.screen(40, 12, None);

    // The roots stand against the border, the blanks above them: a press on
    // a row chooses it, and only a chevron folds.
    assert_eq!(menu.hit(7, 0, 40), None);
    assert_eq!(menu.hit(8, 0, 40), Some(Hit::Item));
    assert_eq!(menu.chosen(), Some(&"older"));
    assert_eq!(menu.hit(9, 0, 40), Some(Hit::Fold));
    assert_eq!(menu.chosen(), Some(&"build"));
    assert_eq!(menu.hit(9, 5, 40), Some(Hit::Item));
    assert_eq!(menu.chosen(), Some(&"build"));
    assert_eq!(menu.hit(10, 0, 40), None);

    // Opened, what it holds stands under it, and a nested chevron is
    // distinct from its indent.
    assert!(menu.fold());
    menu.screen(40, 12, None);
    assert_eq!(menu.hit(6, 0, 40), Some(Hit::Item));
    assert_eq!(menu.chosen(), Some(&"older"));
    assert_eq!(menu.hit(7, 0, 40), Some(Hit::Fold));
    assert_eq!(menu.hit(8, 2, 40), Some(Hit::Fold));
    assert_eq!(menu.chosen(), Some(&"lint"));
    assert_eq!(menu.hit(8, 4, 40), Some(Hit::Item));
    assert_eq!(menu.hit(9, 0, 40), Some(Hit::Item));
    assert_eq!(menu.chosen(), Some(&"docs"));

    // A query cannot use the hit map of the previous frame.
    kind(&mut menu, "bui");
    assert_eq!(menu.hit(9, 0, 40), None);
    menu.screen(40, 12, None);
    assert_eq!(menu.hit(9, 0, 40), Some(Hit::Item));
}
#[test]
fn paging_moves_through_the_results_above_the_query() {
    let mut menu = commands();
    menu.screen(40, 4, None);
    menu.page(Way::Back);
    assert_eq!(menu.chosen(), Some(&"name"));
    menu.page(Way::On);
    assert_eq!(menu.chosen(), Some(&"stop"));
}

/// The row of the screen that draws exactly `text`.
fn row_of<'a>(lines: &'a [Line], text: &str) -> &'a Line {
    let found = lines.iter().find(|line| line.text() == text);

    assert!(found.is_some(), "no row draws {text:?}");
    found.unwrap()
}

/// The row of the screen that draws `text`, as what each of its spans draws
/// and the style it draws it in, with the spans that draw no column left out.
fn painted(lines: &[Line], text: &str) -> Vec<(Style, String)> {
    let spans = row_of(lines, text).spans.iter();

    (spans.filter(|span| !span.text.is_empty()))
        .map(|span| (span.style, span.text.clone()))
        .collect()
}

/// The columns of `row` drawn in the match style, in the order they are drawn,
/// each as the first and the one past its last.
fn matched(row: &Line) -> Vec<(usize, usize)> {
    let mut at = 0;
    let mut found = Vec::new();

    for span in &row.spans {
        let cells = columns(&span.text);
        if span.style == Style::Match {
            found.push((at, at + cells));
        }
        at += cells;
    }

    found
}
#[test]
fn what_the_query_holds_of_a_row_is_painted_in_the_match_style() {
    // The row against the query carries the cursor; the row this is about
    // stands above it, painted as it stands.
    let items = vec![item("mo se", "", ""), item("model settings", "", "")];
    let mut menu = Menu::new("pick", items).typed("mo se");
    let (lines, _) = menu.screen(40, 8, None);

    // `mo` and `se` are what answers the query, and each is what stands in the
    // match style; what lies between them keeps the row's own.
    assert_eq!(
        painted(&lines, "model settings"),
        [
            (Style::Match, "mo".to_owned()),
            (Style::Text, "del ".to_owned()),
            (Style::Match, "se".to_owned()),
            (Style::Text, "ttings".to_owned()),
        ]
    );
    assert_eq!(matched(row_of(&lines, "model settings")), [(0, 2), (6, 8)]);
}
#[test]
fn a_row_answers_the_query_whatever_the_case_of_either() {
    let items = vec![item("MO SE", "", ""), item("Model Settings", "", "")];
    let mut menu = Menu::new("pick", items).typed("MO sE");
    let (lines, _) = menu.screen(40, 8, None);

    // The ranges are the row's own characters, in the case it draws them.
    assert_eq!(
        painted(&lines, "Model Settings"),
        [
            (Style::Match, "Mo".to_owned()),
            (Style::Text, "del ".to_owned()),
            (Style::Match, "Se".to_owned()),
            (Style::Text, "ttings".to_owned()),
        ]
    );
}
#[test]
fn a_row_is_painted_where_it_answers_in_any_script() {
    let items = vec![item("模型 Settings", "", ""), item("型 se", "", "")];
    let mut menu = Menu::new("pick", items).typed("型 se");
    let (lines, _) = menu.screen(40, 8, None);

    // Two columns of one script and two of another, and the space between
    // them in the row's own style.
    assert_eq!(
        painted(&lines, "模型 Settings"),
        [
            (Style::Text, "模".to_owned()),
            (Style::Match, "型".to_owned()),
            (Style::Text, " ".to_owned()),
            (Style::Match, "Se".to_owned()),
            (Style::Text, "ttings".to_owned()),
        ]
    );

    // A character whose lower case is two of them: a word holding half of it
    // paints the whole of it.
    let dotted_items = vec![item("insist", "", ""), item("İstanbul", "", "")];
    let mut dotted = Menu::new("pick", dotted_items).typed("i");
    let (lines, _) = dotted.screen(40, 8, None);
    assert_eq!(
        painted(&lines, "İstanbul"),
        [
            (Style::Match, "İ".to_owned()),
            (Style::Text, "stanbul".to_owned()),
        ]
    );
}
#[test]
fn the_about_and_the_aside_answer_the_query_too() {
    let items = |last| vec![item("alpha", "the model", "ctrl+m"), item(last, "", "")];
    let row = "alpha  the model                  ctrl+m";

    // The `mo` of the about, in the column the gap after the name leaves it:
    // the name takes five columns and the gap two.
    let mut menu = Menu::new("pick", items("motor")).typed("mo");
    let (lines, _) = menu.screen(40, 8, None);
    assert_eq!(matched(row_of(&lines, row)), [(11, 13)]);

    // A word the aside holds is painted there, at the right edge.
    let mut menu = Menu::new("pick", items("ctrl")).typed("ctr");
    let (lines, _) = menu.screen(40, 8, None);
    assert_eq!(matched(row_of(&lines, row)), [(34, 37)]);
}
#[test]
fn the_row_under_the_cursor_keeps_the_match_it_draws() {
    let items = vec![item("remove", "", ""), item("model settings", "", "")];
    let mut menu = Menu::new("pick", items).typed("mo");
    let (lines, _) = menu.screen(40, 8, None);

    // The cursor opens on the row against the query, the one whose name
    // begins with what was typed: its whole row stands on the selection's
    // ground, and what answers the query stands on that ground in the match
    // style.
    let row = row_of(&lines, "model settings");
    assert_eq!(row.paper, Some(Style::Selection));
    assert_eq!(
        painted(&lines, "model settings"),
        [
            (Style::Match, "mo".to_owned()),
            (Style::Selection, "del settings".to_owned()),
        ]
    );

    // The row above it, out of the cursor, is the plain one.
    assert_eq!(
        painted(&lines, "remove"),
        [
            (Style::Text, "re".to_owned()),
            (Style::Match, "mo".to_owned()),
            (Style::Text, "ve".to_owned()),
        ]
    );
}
#[test]
fn a_row_of_a_tree_is_painted_where_the_row_draws_it() {
    // A branch of two rows, and the row beneath them that answers the query.
    let items = || {
        vec![
            item("build", "", ""),
            item("lint", "", "").at(1),
            item("model settings", "", "").at(2),
        ]
    };

    // Nothing typed, the tree stands: the root carries its chevron and its
    // gutter, and answers nothing.
    let mut tree = Menu::new("sessions", items());
    let (lines, _) = tree.screen(40, 8, None);
    assert_eq!(matched(row_of(&lines, "▸ build")), []);

    // Typed, a query lists its matches directly, however deep they hung: the
    // row stands at the edge of the list and its name with it, so the match
    // is painted from the name's first column, never from the line's.
    let mut typed = Menu::new("sessions", items()).typed("mo");
    let (lines, _) = typed.screen(40, 8, None);
    assert_eq!(
        painted(&lines, "model settings"),
        [
            (Style::Match, "mo".to_owned()),
            (Style::Selection, "del settings".to_owned()),
        ]
    );
    assert_eq!(matched(row_of(&lines, "model settings")), [(0, 2)]);
}
#[test]
fn a_match_the_cut_falls_inside_is_painted_up_to_the_mark() {
    let items = vec![item("settings", "", ""), item("alpha settings", "", "")];
    let mut menu = Menu::new("pick", items).typed("settings");
    let (lines, _) = menu.screen(10, 8, None);

    // Ten columns hold nine of the row and the mark of what is cut: the match
    // ends where the row does, and the mark that ends it is no match.
    let row = "alpha set…";
    assert_eq!(
        painted(&lines, row),
        [
            (Style::Text, "alpha ".to_owned()),
            (Style::Match, "set".to_owned()),
            (Style::Muted, "…".to_owned()),
        ]
    );
    assert_eq!(matched(row_of(&lines, row)), [(6, 9)]);
}
