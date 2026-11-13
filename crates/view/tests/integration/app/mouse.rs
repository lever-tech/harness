//! The surface supplies cells, and the screen exposes the consequences.
use super::navigation::{many_prompts, selected};
use super::sessions::{at, brief, known};
use super::*;
use lh_front::keys::MouseKind;

/// Sends one pointer occurrence on the clock used by the test surface.
pub(super) fn point(app: &mut App, kind: MouseKind, column: u16, row: u16) -> Vec<Intent> {
    app.handle(Occurrence::Mouse { kind, column, row }, 0)
}

/// Finds a painted row by its content without inspecting layout internals.
pub(super) fn row(app: &mut App, contains: &str) -> u16 {
    app.screen(0)
        .lines
        .iter()
        .position(|line| line.text().contains(contains))
        .unwrap() as u16
}

/// Locates the draft's border rather than assuming a fixed history height.
fn border(app: &mut App) -> u16 {
    row(app, "─ root ")
}

/// Wheels scroll three history lines, page back, move menus once and leave drafts and focus alone.
#[test]
fn wheels_use_the_region_under_the_pointer_without_changing_focus() {
    let mut app = many_prompts();
    let before: Vec<_> = app.screen(0).lines.iter().map(Line::text).collect();
    assert!(point(&mut app, MouseKind::WheelUp, 10, 0).is_empty());
    let after: Vec<_> = app.screen(0).lines.iter().map(Line::text).collect();
    assert_eq!(&after[3..16], &before[..13]);
    assert_eq!(app.focus(), Focus::History);

    ask(&mut app, "waiting");
    app.screen(0);
    assert!(point(&mut app, MouseKind::WheelUp, 10, 0).is_empty());
    assert_eq!(app.focus(), Focus::Question);

    let mut paging = super::app();
    paging.open();
    paging.handle(head(8), 0);
    let records = [started(2), user("loaded"), answer("reply"), done(2)];
    paging.handle(
        Occurrence::Down(Down::Page {
            tag: 1,
            session: "root".into(),
            from: 4,
            records: records
                .into_iter()
                .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
                .collect(),
        }),
        0,
    );
    paging.screen(0);
    assert_eq!(
        point(&mut paging, MouseKind::WheelUp, 10, 0),
        [Intent::Send(Up::Read {
            tag: 2,
            session: "root".into(),
            from: 0,
            limit: 4,
        })]
    );
    assert_eq!(paging.focus(), Focus::Composer);

    let mut menu = following();
    known(
        &mut menu,
        vec![brief("root", 0), brief("aaa", 1), brief("bbb", 2)],
        0,
    );
    press(&mut menu, control('s'));
    menu.screen(0);
    assert!(point(&mut menu, MouseKind::WheelDown, 0, 0).is_empty());
    assert_eq!(menu.focus(), Focus::Menu);
    assert_eq!(
        enter(&mut menu),
        [Intent::Send(Up::Subscribe {
            session: "aaa".into()
        })]
    );

    let mut draft = following();
    kind(&mut draft, "sent before");
    enter(&mut draft);
    draft.handle(
        Occurrence::Paste((0..12).map(|n| format!("draft {n}\n")).collect()),
        0,
    );
    press(&mut draft, Key::new(Code::Esc));
    let border = border(&mut draft);
    let before = text(&mut draft);
    point(&mut draft, MouseKind::WheelUp, 2, border + 1);
    point(&mut draft, MouseKind::WheelDown, 2, border + 1);
    assert_eq!(text(&mut draft), before);
    assert_eq!(draft.focus(), Focus::History);
}

/// History presses select blocks or toggle a glyph, but approval keeps all presses inert.
#[test]
fn history_presses_select_and_fold_unless_a_question_has_the_keys() {
    let mut app = super::folding::worked();
    press(&mut app, Key::new(Code::Enter));
    let begin = row(&mut app, "begin");
    point(&mut app, MouseKind::Press, 10, begin);
    assert_eq!(app.focus(), Focus::History);
    assert_eq!(selected(&mut app), ["begin"]);

    kind(&mut app, "zM");
    let group = row(&mut app, "2 calls");
    point(&mut app, MouseKind::Press, 0, group);
    assert!(!text(&mut app).contains("2 calls"));
    let call = row(&mut app, "shell");
    point(&mut app, MouseKind::Press, 0, call);
    assert!(text(&mut app).contains("2 calls"));

    ask(&mut app, "pending");
    let before = text(&mut app);
    let group = row(&mut app, "2 calls");
    assert!(point(&mut app, MouseKind::Press, 0, group).is_empty());
    assert_eq!(text(&mut app), before);
    assert_eq!(app.focus(), Focus::Question);
}

/// A press below the draft's border returns editing there, without moving the caret.
#[test]
fn pressing_a_draft_row_returns_the_base_focus_to_the_composer() {
    let mut app = following();
    kind(&mut app, "keep editing");
    press(&mut app, Key::new(Code::Esc));
    let border = border(&mut app);
    point(&mut app, MouseKind::Press, 3, border + 1);
    assert_eq!(app.focus(), Focus::Composer);
    kind(&mut app, " here");
    assert!(text(&mut app).contains("keep editing here"));
}

/// Badge targets use display columns, including wide parent names, and respect clipping.
#[test]
fn the_parent_name_opens_the_parent_and_the_rest_of_the_badge_opens_sessions() {
    let mut app = App::new(
        "top/middle/leaf".into(),
        ME.into(),
        origin(),
        Env::default(),
        60,
        18,
    )
    .unwrap();
    known(
        &mut app,
        vec![Brief {
            name: Some("界界".into()),
            ..brief("top/middle", 1)
        }],
        0,
    );
    let border = row(&mut app, "界界 › leaf");
    let shown = app.screen(0).lines[usize::from(border)].text();
    let byte = shown.find("界界").unwrap();
    let column = lh_front::width::columns(&shown[..byte]) as u16 + 3;
    assert_eq!(
        point(&mut app, MouseKind::Press, column, border),
        [Intent::Send(Up::Subscribe {
            session: "top/middle".into()
        })]
    );
    assert_eq!(app.screen(0).title, "界界 · idle");

    let border = row(&mut app, "› 界界");
    assert!(point(&mut app, MouseKind::Press, 0, border).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    press(&mut app, Key::new(Code::Esc));
    app.handle(
        Occurrence::Resize {
            width: 8,
            height: 18,
        },
        0,
    );
    app.screen(0);
    point(&mut app, MouseKind::Press, 40, border);
    assert_ne!(app.focus(), Focus::Menu);
}

/// Clicking an item runs it; query, blank, fact, right-badge and off-screen cells do nothing.
#[test]
fn a_menu_press_chooses_the_painted_item_and_other_cells_do_nothing() {
    let mut app = following();
    known(&mut app, vec![brief("root", 0), brief("other", 1)], 0);
    press(&mut app, control('s'));
    let other = row(&mut app, "other");
    assert!(point(&mut app, MouseKind::Press, 3, 0).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(point(&mut app, MouseKind::Press, 3, 17).is_empty());
    assert_eq!(
        point(&mut app, MouseKind::Press, 3, other),
        [Intent::Send(Up::Subscribe {
            session: "other".into()
        })]
    );

    app.handle(
        Occurrence::Down(Down::Event {
            session: "other".into(),
            event: Event::Head {
                next: 0,
                glance: Box::new(Glance::default()),
                status: None,
            },
        }),
        0,
    );
    known(&mut app, vec![at(brief("other/agent", 1), Phase::Tool)], 0);
    let facts = row(&mut app, "agents:");
    assert!(point(&mut app, MouseKind::Press, 3, facts).is_empty());
    let before = text(&mut app);
    point(&mut app, MouseKind::Press, 59, 16);
    point(&mut app, MouseKind::WheelDown, 60, 0);
    point(&mut app, MouseKind::Press, 0, 18);
    assert_eq!(text(&mut app), before);
    assert_eq!(app.focus(), Focus::Composer);
}
