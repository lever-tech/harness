//! Clipboard intents carry the text of a fully open block, not its gutter or closed summary.
use super::navigation::selected;
use super::*;

/// Copy is a history-only action and an absent cursor has nothing to offer.
#[test]
fn copying_requires_a_history_cursor_and_does_not_replace_typing() {
    let mut app = following();
    assert!(press(&mut app, char('y')).is_empty());
    assert!(text(&mut app).contains('y'));
    press(&mut app, Key::new(Code::Esc));
    assert!(press(&mut app, char('y')).is_empty());
    assert!(!text(&mut app).contains("copied"));
}

/// Plain block text keeps its lines, trims trailing spaces, and reports their count transiently.
#[test]
fn copying_a_plain_block_joins_its_display_lines_and_expires_its_notice() {
    let mut app = following();
    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("two   \nlines   ")), 0);
    press(&mut app, Key::new(Code::Esc));
    text(&mut app);
    kind(&mut app, "gg");
    let before = selected(&mut app);

    assert_eq!(
        press(&mut app, char('y')),
        [Intent::Copy("two\nlines".into())]
    );
    assert!(text(&mut app).contains("copied 2 lines"));
    assert_eq!(selected(&mut app), before);
    let expired = app
        .screen(6_000)
        .lines
        .iter()
        .map(Line::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!expired.contains("copied 2 lines"));
}

/// Copying a closed call includes its hidden result and does not open it on screen.
#[test]
fn copying_a_leaf_matches_its_open_screen_without_changing_its_fold() {
    let mut app = super::folding::worked();
    kind(&mut app, "j");
    let closed = selected(&mut app);
    assert_eq!(closed.len(), 1);
    let copied = press(&mut app, char('y'));
    assert_eq!(selected(&mut app), closed);
    assert!(!text(&mut app).contains("ok"));

    kind(&mut app, "za");
    let open = selected(&mut app)
        .iter()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(copied, [Intent::Copy(open)]);
    assert!(text(&mut app).contains("ok"));
}

/// A closed group's open presentation is its descendants, not its summary or its neighbours.
#[test]
fn copying_a_group_includes_open_descendants_without_glyphs_or_other_blocks() {
    let mut app = super::folding::worked();
    kind(&mut app, "jzM");
    assert!(selected(&mut app)[0].starts_with("2 calls"));
    let copied = press(&mut app, char('y'));
    let [Intent::Copy(copied)] = copied.as_slice() else {
        panic!("copy must be the only intent");
    };
    assert_eq!(copied.matches("ok").count(), 2);
    assert_eq!(copied.matches("shell").count(), 2);
    assert!(!copied.contains(['▸', '▾', '├', '└', '│']));
    assert!(!copied.contains("2 calls") && !copied.contains("reply") && !copied.contains("begin"));
    assert!(selected(&mut app)[0].starts_with("2 calls"));
    assert!(!text(&mut app).contains("ok"));
}

/// The byte bound is inclusive, measured after trimming and joining, not in characters.
#[test]
fn a_hundred_thousand_bytes_copy_but_one_more_only_reports_the_size() {
    for extra in [false, true] {
        let mut lines = vec!["x".repeat(999); 100];
        lines[99].push('x');
        if extra {
            lines[99].push('x');
        }
        let source = lines.join("\n");
        assert_eq!(source.len(), 100_000 + usize::from(extra));
        let mut app = following();
        app.handle(
            Occurrence::Resize {
                width: 2_000,
                height: 18,
            },
            0,
        );
        app.handle(recorded(0, started(1)), 0);
        app.handle(recorded(1, user(&source)), 0);
        press(&mut app, Key::new(Code::Esc));
        text(&mut app);
        kind(&mut app, "gg");

        let copied = press(&mut app, char('y'));
        if extra {
            assert!(copied.is_empty());
            assert!(text(&mut app).contains("too large to copy: 100001 bytes"));
        } else {
            assert_eq!(copied, [Intent::Copy(source)]);
            assert!(text(&mut app).contains("copied 100 lines"));
        }
    }
}
