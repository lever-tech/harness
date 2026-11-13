//! Global folding changes every block, not just the selected call.
use super::navigation::selected;
use super::*;

/// Follow a turn containing a foldable list, results and a turn ledger.
pub(super) fn worked() -> App {
    let mut app = following();
    let records = [
        started(1),
        user("begin"),
        calls(&["a", "b"]),
        result("a"),
        result("b"),
        answer("reply"),
        done(1),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    app
}

/// Opening all includes result bodies and ledger details; closing all removes both.
#[test]
fn global_fold_keys_open_and_close_every_detail_without_losing_the_prompt() {
    let mut app = worked();

    kind(&mut app, "zR");
    let shown = text(&mut app);
    assert_eq!(shown.matches("ok").count(), 2);
    assert!(shown.contains("ended ·"));
    assert_eq!(selected(&mut app), ["begin"]);

    kind(&mut app, "zM");
    let shown = text(&mut app);
    assert!(shown.contains("2 calls"));
    assert!(!shown.contains("ok"));
    assert!(!shown.contains("ended ·"));
    assert_eq!(selected(&mut app), ["begin"]);

    kind(&mut app, "zR");
    assert_eq!(text(&mut app).matches("ok").count(), 2);
    assert_eq!(selected(&mut app), ["begin"]);
}

/// A child hidden by its closed group is represented by that group's header.
#[test]
fn global_folding_keeps_the_selected_call_or_its_group_in_a_small_screen() {
    let mut app = worked();
    app.handle(
        Occurrence::Resize {
            width: 60,
            height: 7,
        },
        0,
    );
    text(&mut app);
    kind(&mut app, "j");
    assert!(selected(&mut app)[0].starts_with("shell"));

    kind(&mut app, "zM");
    assert!(selected(&mut app)[0].starts_with("2 calls"));
    kind(&mut app, "zR");
    assert!(selected(&mut app)[0].starts_with("shell"));
    assert_eq!(app.focus(), Focus::History);
}

/// Opening and closing a call use its state, not the branch glyph of its open group.
#[test]
fn opening_a_call_in_an_open_group_reveals_its_body_without_toggling_twice() {
    let mut app = worked();
    kind(&mut app, "j");
    assert!(!text(&mut app).contains("ok"));

    kind(&mut app, "zo");
    assert_eq!(selected(&mut app).last().unwrap(), "ok");
    kind(&mut app, "zo");
    assert_eq!(selected(&mut app).last().unwrap(), "ok");
    kind(&mut app, "h");
    assert!(!text(&mut app).contains("ok"));
    assert!(!text(&mut app).contains("2 calls"));
}
