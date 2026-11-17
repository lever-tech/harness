//! Prompt motion is observed through the selected screen text.
use super::*;
use lh_front::line::Style;

/// Read the content the screen paints as selected, without inspecting the outline.
pub(super) fn selected(app: &mut App) -> Vec<String> {
    app.screen(0)
        .lines
        .into_iter()
        .filter_map(|line| {
            let text: String = line
                .spans
                .into_iter()
                .filter(|(style, _)| *style == Style::Selection)
                .map(|(_, text)| text)
                .collect();
            (!text.is_empty()).then_some(text)
        })
        .collect()
}

/// Populate enough prompts to move beyond the initial viewport.
pub(super) fn many_prompts() -> App {
    let mut app = following();

    for turn in 1..=5 {
        let records = [
            started(turn),
            user(&format!("prompt {turn}")),
            answer("reply"),
            done(turn),
        ];
        for (offset, record) in records.into_iter().enumerate() {
            app.handle(recorded((turn - 1) * 4 + offset as u64, record), 0);
        }
    }
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    app
}

/// Prompt motion skips replies and treats a wrapped prompt as one block.
#[test]
fn prompt_jumps_skip_replies_and_do_not_stop_on_a_prompts_second_line() {
    let mut app = talked();
    press(&mut app, Key::new(Code::Esc));
    text(&mut app);
    kind(&mut app, "gg");
    assert_eq!(selected(&mut app), ["one"]);

    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["two", "lines"]);
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["two", "lines"]);
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["one"]);

    kind(&mut app, "j");
    assert_eq!(selected(&mut app), ["first"]);
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["two", "lines"]);
}

/// Counts repeat prompt motion and each destination is brought into view.
#[test]
fn counted_prompt_jumps_reveal_the_target_beyond_the_viewport() {
    let mut app = many_prompts();
    kind(&mut app, "gg");
    assert_eq!(selected(&mut app), ["prompt 1"]);

    kind(&mut app, "3]]");
    assert_eq!(selected(&mut app), ["prompt 4"]);
    kind(&mut app, "2[[");
    assert_eq!(selected(&mut app), ["prompt 2"]);
    kind(&mut app, "99999]]");
    assert_eq!(selected(&mut app), ["prompt 5"]);
}

/// Without a cursor, the direction chooses the first or last loaded prompt.
#[test]
fn prompt_jumps_can_start_without_a_history_cursor() {
    let mut app = many_prompts();
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["prompt 5"]);

    let mut empty = following();
    press(&mut empty, Key::new(Code::Esc));
    text(&mut empty);
    kind(&mut empty, "]][[");
    assert!(selected(&mut empty).is_empty());
}

/// Moving before the first loaded prompt requests one earlier page, not a duplicate.
#[test]
fn the_previous_jump_at_the_first_loaded_prompt_reads_earlier_history() {
    let mut app = app();
    app.open();
    assert_eq!(
        app.handle(head(8), 0),
        [
            Intent::Send(Up::Read {
                tag: 1,
                session: "root".into(),
                from: 4,
                limit: 4,
            }),
            files(2)
        ]
    );
    let records = [started(2), user("loaded"), answer("reply"), done(2)];
    app.handle(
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
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["loaded"]);

    assert!(press(&mut app, char('[')).is_empty());
    assert_eq!(
        press(&mut app, char('[')),
        [Intent::Send(Up::Read {
            tag: 3,
            session: "root".into(),
            from: 0,
            limit: 4,
        })]
    );
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["loaded"]);

    let records = [started(1), user("earlier"), answer("old reply"), done(1)];
    app.handle(
        Occurrence::Down(Down::Page {
            tag: 3,
            session: "root".into(),
            from: 0,
            records: records
                .into_iter()
                .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
                .collect(),
        }),
        0,
    );
    text(&mut app);
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["earlier"]);
}
