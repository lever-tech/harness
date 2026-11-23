//! Pointer reports share keyboard actions without stealing approval keys.
use super::navigation::{many_prompts, selected};
use super::sessions::{brief, known};
use super::*;
use lh_front::keys::MouseKind;

/// Sends a pointer occurrence on the test surface's clock.
fn point(app: &mut App, kind: MouseKind, column: u16, row: u16) -> Vec<Intent> {
    asked(app.handle(Occurrence::Mouse { kind, column, row }, 0))
}

/// Finds a painted row without inspecting the app's stored geometry.
fn row(app: &mut App, contains: &str) -> u16 {
    app.screen(0)
        .lines
        .iter()
        .position(|line| line.text().contains(contains))
        .unwrap() as u16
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
    assert_eq!(&after[3..16], &before[..13]);
    assert_eq!(app.focus(), Focus::History);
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

/// History rows select blocks and their glyphs fold them, while a question ignores presses.
#[test]
fn history_presses_select_and_fold_unless_a_question_has_the_keys() {
    let mut app = super::folding::worked();
    let begin = row(&mut app, "begin");
    point(&mut app, MouseKind::Press, 10, begin);
    assert_eq!(app.focus(), Focus::History);
    assert_eq!(selected(&mut app), ["begin"]);
    kind(&mut app, "zM");
    let group = row(&mut app, "2 calls");
    point(&mut app, MouseKind::Press, 0, group);
    assert!(text(&mut app).contains("▾ 2 calls"));
    let call = row(&mut app, "shell");
    point(&mut app, MouseKind::Press, 2, call);
    assert!(text(&mut app).contains("ok"));
    let group = row(&mut app, "2 calls");
    point(&mut app, MouseKind::Press, 0, group);
    assert!(text(&mut app).contains("▸ 2 calls"));
    ask(&mut app, "pending");
    let before = text(&mut app);
    let group = row(&mut app, "2 calls");
    assert!(point(&mut app, MouseKind::Press, 0, group).is_empty());
    assert_eq!(text(&mut app), before);
    assert_eq!(app.focus(), Focus::Question);
}

/// A press below the draft border restores editing and places the caret at `(row, column)`.
#[test]
fn pressing_a_draft_row_returns_focus_to_the_composer() {
    let mut app = following();
    kind(&mut app, "keep editing");
    press(&mut app, Key::new(Code::Esc));
    let border = row(&mut app, "─ root ");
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
    let border = row(&mut app, "─ root ");

    point(&mut app, MouseKind::Press, 2, border + 2);
    kind(&mut app, "X");
    let screen = text(&mut app);
    assert!(screen.contains("alpha\nbeXta\ngamma"), "{screen}");
}

/// The parent's name on the left badge goes to the parent, and every
/// other part of the badge lists the sessions.
#[test]
fn a_press_on_the_parent_name_shows_the_parent_and_the_rest_lists_sessions() {
    let leaf = || {
        let session = "top/middle/leaf".to_owned();

        App::new(session, ME.into(), origin(), Env::default(), 60, 18).unwrap()
    };

    // `─ … › middle › leaf`: the name begins after the mark at column 6.
    let mut app = leaf();
    let border = row(&mut app, "… › middle › leaf");

    let asked = point(&mut app, MouseKind::Press, 6, border);
    let parent = Intent::Send(Up::Subscribe {
        session: "top/middle".into(),
        after: None,
    });

    assert!(asked.contains(&parent));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("─ top › middle "));

    // The mark before the name and the session's own name list them all.
    for column in [3, 5, 12, 16] {
        let mut app = leaf();
        let border = row(&mut app, "… › middle › leaf");

        point(&mut app, MouseKind::Press, column, border);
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
    point(&mut app, MouseKind::WheelDown, 0, 0);
    assert_eq!(app.focus(), Focus::Menu);
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Subscribe {
            session: "aaa".into(),
            after: None
        })]
    );

    // The list is the first rows of the screen: three of them, then nothing.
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

    // The first row of the list is the first thing listed.
    let mut app = following();
    kind(&mut app, "/effort ");
    assert_eq!(row(&mut app, "default"), 0);
    assert_eq!(
        point(&mut app, MouseKind::Press, 3, 0),
        [Intent::Send(Up::Set {
            session: "root".into(),
            tag: 3,
            name: None,
            effort: Some(Effort::Default),
            profile: None,
            shell: None,
            switch: None,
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

    // The chevron stands in the first two columns of a row that has one.
    let parent = row(&mut app, "other");
    assert!(point(&mut app, MouseKind::Press, 0, parent).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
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
