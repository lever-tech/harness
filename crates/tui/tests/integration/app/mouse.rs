//! Pointer reports share keyboard actions without stealing approval keys.
use super::navigation::{begins, many_prompts};
use super::sessions::{brief, known};
use super::*;
use lh_front::keys::MouseKind;
use lh_front::width::columns;

/// Sends a pointer occurrence on the test surface's clock.
fn point(app: &mut App, kind: MouseKind, column: u16, row: u16) -> Vec<Intent> {
    asked(app.handle(Occurrence::Mouse { kind, column, row }, 0))
}

/// Clicks a history row on the test clock, `now` being past any click before.
fn point_at(app: &mut App, column: u16, row: u16, now: u64) -> Vec<Intent> {
    asked(app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column,
            row,
        },
        now,
    ))
    .into_iter()
    .chain(asked(app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Release,
            column,
            row,
        },
        now,
    )))
    .collect()
}

/// Finds a painted row without inspecting the app's stored geometry.
fn row(app: &mut App, contains: &str) -> u16 {
    app.screen(0)
        .lines
        .iter()
        .position(|line| line.text().contains(contains))
        .unwrap() as u16
}

/// The display column where `word` first stands on `row`.
fn column_of(row: &str, word: &str) -> usize {
    columns(&row[..row.find(word).expect("the word is on the row")])
}

#[test]
fn a_wheel_over_a_draft_that_shows_a_part_of_itself_moves_in_the_draft() {
    let mut app = many_prompts();
    let draft: Vec<String> = (0..12).map(|row| format!("row {row}")).collect();

    app.handle(Occurrence::Paste(draft.join("\n")), 0);

    // A third of 18 rows shows the last six, and the history above them.
    let before = text(&mut app);
    assert!(before.contains("row 6\n") && !before.contains("row 5\n"));

    point(&mut app, MouseKind::WheelUp, 3, 17);
    point(&mut app, MouseKind::WheelUp, 3, 17);
    let after = text(&mut app);
    assert!(after.contains("row 5\n") && !after.contains("row 11"));

    // Above the border the same wheel is the history's.
    point(&mut app, MouseKind::WheelUp, 3, 2);
    assert!(text(&mut app).contains("row 5\n"));
    assert_ne!(text(&mut app), after);
}

/// Wheels over a draft that shows whole, history or a question scroll history without changing focus.
#[test]
fn wheels_scroll_history_anywhere_on_the_page_and_request_earlier_pages() {
    let mut app = many_prompts();
    let before: Vec<_> = app.screen(0).lines.iter().map(Line::text).collect();
    point(&mut app, MouseKind::WheelUp, 10, 17);
    let after: Vec<_> = app.screen(0).lines.iter().map(Line::text).collect();
    // Three rows up over the draft: the history's rows are three rows
    // higher, and one prompt on the screen is the one they answer.
    assert_eq!(&after[3..15], &before[..12]);
    assert!(after[15].starts_with(&before[12]), "{after:?}");
    assert_eq!(app.focus(), Focus::Composer);
    point(&mut app, MouseKind::WheelDown, 10, 0);
    assert_eq!(text(&mut app), before.join("\n"));
    ask(&mut app, "waiting");
    app.screen(0);
    point(&mut app, MouseKind::WheelUp, 10, 17);
    assert_eq!(app.focus(), Focus::Question);

    let mut paging = super::app();
    paging.open();
    paging.handle(head(8), 0);
    let records = [started(2), user("loaded"), answer("reply"), done(2)];
    paging.handle(
        Occurrence::Down(Down::Page {
            tag: 2,
            session: "root".into(),
            from: 4,
            records: records
                .into_iter()
                .map(|r| Arc::new(serde_json::from_value(r).unwrap()))
                .collect(),
        }),
        0,
    );
    paging.screen(0);
    assert_eq!(
        point(&mut paging, MouseKind::WheelUp, 10, 17),
        [Intent::Send(Up::Read {
            tag: 4,
            session: "root".into(),
            before: 4,
            limit: 4,
        })]
    );
    assert_eq!(paging.focus(), Focus::Composer);
}

/// A click never scrolls: every row above what was pressed, and the pressed
/// row itself, stay where they were, wherever the view stood.
#[test]
fn a_click_on_an_item_moves_no_row_above_it() {
    let mut app = many_prompts();
    let rows = |app: &mut App| -> Vec<String> {
        let lines = app.screen(0).lines;
        lines.iter().map(Line::text).collect()
    };

    for (step, scrolled) in [false, true].into_iter().enumerate() {
        if scrolled {
            point(&mut app, MouseKind::WheelUp, 3, 2);
        }
        for (at, row) in (0..12u16).enumerate() {
            let before = rows(&mut app);
            let now = 10_000 * (step as u64 + 1) + 1_000 * at as u64;
            point_at(&mut app, 3, row, now);
            let after = rows(&mut app);
            let row = usize::from(row);

            assert_eq!(after[..row], before[..row], "row {row}");
        }
    }
}

/// The way back to the end floats over the last row of the history, covering
/// only its own columns, and is there only while the end is not in sight.
#[test]
fn the_way_to_the_bottom_floats_only_while_the_end_is_out_of_sight() {
    let mut app = many_prompts();
    let button = "↓ go to bottom";
    let end = text(&mut app);
    assert!(!end.contains(button));

    point(&mut app, MouseKind::WheelUp, 3, 2);
    let at = row(&mut app, button);
    assert_eq!(at, 15, "over the last row of the history");
    let line = app.screen(0).lines[usize::from(at)].text();
    assert!(
        line.starts_with("reply"),
        "what it floats over shows: {line}"
    );
    let column = column_of(&line, button) as u16;

    // Beside it the row is the history's; on it, a click goes to the end.
    point_at(&mut app, 1, at, 1_000);
    assert!(text(&mut app).contains(button));
    point_at(&mut app, column, at, 2_000);
    assert_eq!(text(&mut app), end);

    // A question that waits takes the keys, and not the way back.
    ask(&mut app, "waiting");
    let end = text(&mut app);
    point(&mut app, MouseKind::WheelUp, 3, 2);
    let at = row(&mut app, button);
    point_at(&mut app, column, at, 3_000);
    assert_eq!(text(&mut app), end);
    assert_eq!(app.focus(), Focus::Question);
}

/// A press on any head row of a foldable block folds it and keeps the keys in
/// the draft; a plain block's head scrolls nothing; a question ignores
/// presses.
#[test]
fn presses_on_foldable_heads_fold_without_taking_the_keys_from_the_draft() {
    let mut app = super::folding::worked();

    // A plain block has no fold: a press on it moves nothing.
    let begin = row(&mut app, "begin");
    point_at(&mut app, 10, begin, 0);
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(begins(&mut app), ["begin"]);

    // A group folds from its own head, wherever on the row the press lands.
    let group = row(&mut app, "2 calls");
    point_at(&mut app, 10, group, 1_000);
    assert!(text(&mut app).contains("▸ 2 calls"));
    assert!(!text(&mut app).contains("shell"));

    let group = row(&mut app, "2 calls");
    point_at(&mut app, 0, group, 2_000);
    assert!(text(&mut app).contains("▾ 2 calls"));
    assert!(text(&mut app).contains("shell"));

    // A call folds from its head, and its body row folds nothing.
    let call = row(&mut app, "shell");
    point_at(&mut app, 20, call, 0);
    assert!(text(&mut app).contains("ok"));

    let body = row(&mut app, "ok");
    point_at(&mut app, 20, body, 1_000);
    assert!(text(&mut app).contains("ok"), "a body row is no fold");

    let call = row(&mut app, "shell");
    point_at(&mut app, 2, call, 2_000);
    assert!(!text(&mut app).contains("ok"));
    assert_eq!(app.focus(), Focus::Composer);

    // A question has the keys: a press on a head changes nothing at all.
    ask(&mut app, "pending");
    let before = text(&mut app);
    let group = row(&mut app, "2 calls");
    assert!(point(&mut app, MouseKind::Press, 2, group).is_empty());
    assert_eq!(text(&mut app), before);
    assert_eq!(app.focus(), Focus::Question);
}

/// A press on a row of the page ends whatever sequence the keys had begun,
/// the `esc` gesture among them.
#[test]
fn a_press_on_the_page_ends_a_pending_sequence_and_the_esc_gesture() {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    app.open();
    app.handle(head(0), 0);
    let mut records = vec![started(1), user("first prompt")];
    for i in 1..=10 {
        records.push(answer(&format!("reply block {i}")));
    }
    records.push(done(1));
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    let overrides = BTreeMap::from([("alt+x s".to_owned(), "help".to_owned())]);
    app.set_keymap(Keymap::with_overrides(&overrides).unwrap());

    // Half a sequence, then a press on a history row: the rest is text, and
    // no menu opens.
    press(&mut app, alt('x'));
    let reply = row(&mut app, "reply block 10");
    point(&mut app, MouseKind::Press, 4, reply);
    press(&mut app, char('s'));
    assert_eq!(
        app.focus(),
        Focus::Composer,
        "the sequence outlived the press"
    );

    // Half the `esc` gesture, then a press: the second `esc` is the first of
    // a new gesture, not a rewind.
    press(&mut app, Key::new(Code::Esc));
    point(&mut app, MouseKind::Press, 4, reply);
    let intents = press(&mut app, Key::new(Code::Esc));
    assert!(did(&intents).is_empty(), "a press ended the gesture");
    assert!(!text(&mut app).contains("no prompt to go back to"));
}

/// A wheel step and a drag end a sequence begun by the keys, as a press does.
#[test]
fn a_wheel_step_or_a_drag_ends_a_pending_sequence() {
    for kind in [MouseKind::WheelUp, MouseKind::WheelDown, MouseKind::Drag] {
        let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
        app.open();
        app.handle(head(0), 0);
        let mut records = vec![started(1), user("first prompt")];
        for i in 1..=10 {
            records.push(answer(&format!("reply block {i}")));
        }
        records.push(done(1));
        for (seq, record) in records.into_iter().enumerate() {
            app.handle(recorded(seq as u64, record), 0);
        }

        let overrides = BTreeMap::from([("alt+x s".to_owned(), "help".to_owned())]);
        app.set_keymap(Keymap::with_overrides(&overrides).unwrap());

        // Half a sequence, then the pointer: the rest is a key of its own,
        // and no menu opens.
        press(&mut app, alt('x'));
        let reply = row(&mut app, "reply block 10");
        point(&mut app, kind, 4, reply);
        press(&mut app, char('s'));
        assert_eq!(
            app.focus(),
            Focus::Composer,
            "{kind:?} left the sequence waiting"
        );
    }
}

/// A press below the draft border restores editing and places the caret at `(row, column)`.
#[test]
fn pressing_a_draft_row_returns_focus_to_the_composer() {
    let mut app = following();
    kind(&mut app, "keep editing");
    press(&mut app, Key::new(Code::Esc));
    let border = row(&mut app, "root ─");
    point(&mut app, MouseKind::Press, 4, border + 1);
    assert_eq!(app.focus(), Focus::Composer);
    kind(&mut app, " on");
    assert!(text(&mut app).contains("keep on editing"));

    // Clicking past the end of the line places the caret at the end.
    point(&mut app, MouseKind::Press, 40, border + 1);
    kind(&mut app, "!");
    assert!(text(&mut app).contains("keep on editing!"));
}

/// Clicking a row of a multi-line draft moves the caret to that visual row and column.
#[test]
fn pressing_a_multiline_draft_row_places_the_caret_on_that_row() {
    let mut app = following();
    app.handle(Occurrence::Paste("alpha\nbeta\ngamma".into()), 0);
    let border = row(&mut app, "root ─");

    point(&mut app, MouseKind::Press, 2, border + 2);
    kind(&mut app, "X");
    let screen = text(&mut app);
    assert!(screen.contains("alpha\nbeXta\ngamma"), "{screen}");
}

/// The parent's name in the badge goes to the parent, and every other part
/// of the badge lists the sessions. The press only arms it: a drag across the
/// border copies what it says instead.
#[test]
fn a_click_on_the_parent_name_shows_the_parent_and_the_rest_lists_sessions() {
    let leaf = || {
        let session = "top/middle/leaf".to_owned();

        App::new(session, ME.into(), origin(), Env::default(), 60, 18).unwrap()
    };

    // The identity ends the border: `… › middle › leaf ─`. The parent's name
    // is where `middle` stands on that row.
    let mut app = leaf();
    let border = row(&mut app, "… › middle › leaf");
    let line = app.screen(0).lines[usize::from(border)].text();
    let middle = u16::try_from(column_of(&line, "middle")).unwrap();

    let asked = point_at(&mut app, middle, border, 0);
    let parent = Intent::Send(Up::Subscribe {
        session: "top/middle".into(),
        after: None,
    });

    assert!(asked.contains(&parent));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("top › middle "));

    // The rest of the badge: the mark, the spaces about the name, the mark
    // after it, and the session's own name. Each lists the sessions.
    let cells = [
        column_of(&line, "…"),
        column_of(&line, "middle") - 1,
        column_of(&line, "middle") + "middle".len(),
        column_of(&line, "› leaf"),
        column_of(&line, "leaf"),
    ];
    for column in cells {
        let mut app = leaf();
        let border = row(&mut app, "… › middle › leaf");

        point_at(&mut app, u16::try_from(column).unwrap(), border, 0);
        assert_eq!(app.focus(), Focus::Menu, "column {column}");
    }
}

/// Menu wheels step once and presses choose only item rows: the list begins
/// at the first row, and the border, the query and the empty rows choose none.
#[test]
fn menu_wheels_step_and_menu_presses_choose_the_painted_item() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 0), brief("aaa", 1), brief("bbb", 2)],
        0,
    );
    press(&mut app, control('s'));
    app.screen(0);
    // The cursor opens on the session this one already is, at the top; the
    // wheel down steps it to the one beneath.
    point(&mut app, MouseKind::WheelDown, 0, 0);
    assert_eq!(app.focus(), Focus::Menu);
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Subscribe {
            session: "aaa".into(),
            after: None
        })]
    );

    // The list stands at the foot of the screen: three of them over the
    // border, and a press on any other row is nothing.
    press(&mut app, control('s'));
    let bbb = row(&mut app, "bbb");
    for at in [3, 16, 17] {
        assert!(
            point(&mut app, MouseKind::Press, 3, at).is_empty(),
            "row {at}"
        );
        assert_eq!(app.focus(), Focus::Menu);
    }
    assert_eq!(
        point(&mut app, MouseKind::Press, 3, bbb),
        [Intent::Send(Up::Subscribe {
            session: "bbb".into(),
            after: None
        })]
    );

    // The list stands against the border: a press on the row a thing is
    // painted on is the choice, wherever that row stands. The effort in
    // force is no choice, so the one pressed is another.
    let mut app = following();
    kind(&mut app, "/effort ");
    let medium = row(&mut app, "medium");
    assert_eq!(
        point(&mut app, MouseKind::Press, 3, medium),
        [Intent::Send(Up::Set {
            session: "root".into(),
            tag: 3,
            name: None,
            effort: Some(Effort::Medium),
            profile: None,
            shell: None,
            switch: None,
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        })]
    );
}

/// A press on a chevron closes the row where it stands; a press on the row
/// itself is the session, closed over its agents or not.
#[test]
fn a_press_on_a_chevron_folds_a_row_and_a_press_on_the_row_shows_the_session() {
    let mut app = following();
    known(
        &mut app,
        vec![
            brief("root", 1),
            brief("other", 2),
            brief("other/helper", 1),
        ],
        0,
    );
    press(&mut app, control('s'));

    // A branch opens closed: the chevron stands in the first two columns of
    // a row that has one, and opens what it holds.
    let parent = row(&mut app, "other");
    assert!(point(&mut app, MouseKind::Press, 0, parent).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    let screen = text(&mut app);
    assert!(
        screen.contains("▾ other") && screen.contains("helper"),
        "{screen}"
    );

    // The same press closes it again, over what it holds.
    let parent = row(&mut app, "other");
    assert!(point(&mut app, MouseKind::Press, 0, parent).is_empty());
    let screen = text(&mut app);
    assert!(
        screen.contains("▸ other") && !screen.contains("helper"),
        "{screen}"
    );

    let parent = row(&mut app, "other");
    assert_eq!(
        point(&mut app, MouseKind::Press, 4, parent),
        [Intent::Send(Up::Subscribe {
            session: "other".into(),
            after: None
        })]
    );
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn clicking_in_single_line_and_multiline_menu_queries_positions_the_caret() {
    // Single-line menu query (`/name`).
    let mut app = following();
    kind(&mut app, "/name ");
    kind(&mut app, "alpha");
    let query_row = row(&mut app, "alpha");
    point(&mut app, MouseKind::Press, 2, query_row);
    kind(&mut app, "X");
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Set { name: Some(name), .. })] if name == "alXpha"),
        "{sent:?}"
    );

    // Multiline menu query (what to do instead of a call that is denied).
    let mut app = following();
    can_act(&mut app);
    ask(&mut app, "c1");
    press(&mut app, char('e'));
    kind(&mut app, "one");
    press(&mut app, control('j'));
    kind(&mut app, "two");
    let first_row = row(&mut app, "one");
    point(&mut app, MouseKind::Press, 1, first_row);
    kind(&mut app, "Z");
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Answer { note: Some(note), .. })] if note == "oZne\ntwo"),
        "{sent:?}"
    );
}
