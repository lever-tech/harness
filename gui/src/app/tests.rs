//! The window as a person meets it: drawn without a screen, pressed where its
//! buttons are, and asked where things stand.
use lh_web::state::{BlockOut, HeldOut};
use rune::{AppSpec, Env, Runtime};

use super::*;
use crate::view::{self, TALK, TO_BOTTOM};

const SIZE: (f32, f32) = (1000.0, 700.0);

fn block(id: &str, kind: &str, head: &str, text: &str) -> BlockOut {
    BlockOut {
        id: id.into(),
        kind: kind.into(),
        head: head.into(),
        text: text.into(),
        carried: false,
        depth: 0,
        active: false,
        writing: false,
        open: false,
        group: false,
        tone: String::new(),
        files: Vec::new(),
    }
}

/// A call that opens onto thirty lines, between `count` prompts.
fn talk(count: usize) -> App {
    let mut app = App::new(&Config::default(), None);
    let lines = "a line\n".repeat(30);

    app.blocks = (0..count)
        .map(|at| block(&format!("you{at}"), "you", "", "words"))
        .collect();
    app.blocks.push(block("call", "call", "shell: ls", &lines));
    app
}

fn shown(app: App) -> Runtime<App> {
    let spec = AppSpec {
        poll: Some(App::poll),
        on_key: Some(view::key),
        ..AppSpec::without_init("lh", SIZE, view::view)
    };
    let mut window = spec.with_state(app).headless_runtime(
        SIZE,
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    pass(&mut window);
    window
}

/// A second of frames: every spring and every pause is over.
fn pass(window: &mut Runtime<App>) {
    for _ in 0..60 {
        window.frame(1.0 / 60.0);
    }
}

fn press(window: &mut Runtime<App>, key: &str) {
    let (x, y) = window.find(key).unwrap_or_else(|| panic!("no {key}"));
    window.pointer_down(x, y);
    window.pointer_up(x, y);
    pass(window);
}

fn offset(window: &Runtime<App>) -> f64 {
    window.scroll_offset_f64(TALK).expect("a conversation").1
}

fn top(window: &Runtime<App>, key: &str) -> f32 {
    window.presented(key).expect("on screen").0[1]
}

#[test]
fn a_press_in_the_conversation_moves_no_view() {
    let mut window = shown(talk(40));
    let (before, row) = (offset(&window), top(&window, "fold:call"));
    assert!(before > 0.0, "it opens on its end");

    press(&mut window, "fold:call");
    assert!(window.state.is_open(&block("call", "call", "", "")));
    assert_eq!(offset(&window), before);
    assert_eq!(top(&window, "fold:call"), row);
}

#[test]
fn a_short_conversation_stands_at_the_top() {
    let window = shown(talk(1));

    assert!(top(&window, "you0") < SIZE.1 / 4.0);
    assert!(window.find(TO_BOTTOM).is_none());
}

#[test]
fn the_way_to_the_end_is_there_only_away_from_it() {
    let mut window = shown(talk(40));
    assert!(window.find(TO_BOTTOM).is_none());

    let (x, y) = window.find("fold:call").expect("the end");
    window.wheel(x, y - 100.0, -600.0);
    pass(&mut window);
    if window.find(TO_BOTTOM).is_none() {
        window.wheel(x, y - 100.0, 600.0);
        pass(&mut window);
    }
    assert!(!window.state.at_bottom);

    press(&mut window, TO_BOTTOM);
    assert!(window.state.at_bottom);
    assert!(window.find(TO_BOTTOM).is_none());
}

#[test]
fn what_is_added_keeps_the_end_in_view_only_for_one_who_is_there() {
    let mut window = shown(talk(40));
    let before = offset(&window);

    window.update(|app: &mut App, _: &mut Tx| {
        app.blocks.push(block("more", "you", "", "more"));
    });
    pass(&mut window);
    assert!(offset(&window) > before);
}

#[test]
fn a_window_opens_with_no_menu() {
    let window = shown(App::new(&Config::default(), None));

    assert!(window.state.palette.is_none());
    assert!(window.find("menu").is_none());
}

#[test]
fn a_closed_group_hides_what_stands_under_it() {
    let mut app = talk(0);
    let mut group = block("work", "work", "two calls", "");
    group.group = true;
    let mut child = block("child", "call", "shell: ls", "x");
    child.depth = 1;
    app.blocks = vec![group, child, block("after", "answer", "", "done")];

    let ids =
        |app: &App| -> Vec<String> { app.showing().iter().map(|block| block.id.clone()).collect() };
    assert_eq!(ids(&app), ["work", "after"]);

    app.toggle("work");
    assert_eq!(ids(&app), ["work", "child", "after"]);
}

#[test]
fn a_link_that_fails_is_tried_again_further_apart_and_not_forever_sooner() {
    let mut app = talk(0);
    let mut waits = Vec::new();

    for _ in 0..8 {
        app.lose("gone".into());
        waits.push(app.again.expect("another try"));
    }
    assert_eq!(waits[..3], [1000, 2000, 4000]);
    assert_eq!(waits.last(), Some(&AGAIN_MOST));
    assert_eq!(app.standing(), Some(("gone".into(), true)));
}

#[test]
fn a_file_for_a_session_that_is_not_made_waits_for_it() {
    let mut app = talk(0);
    app.attach(&[FileHandle::from_bytes("a.txt", "words")]);

    assert_eq!(app.files(), [("a.txt".into(), Slot::Held(0))]);
    app.detach(Slot::Held(0));
    assert!(app.files().is_empty());
}

#[test]
fn a_window_opens_with_the_keyboard_in_the_field() {
    let mut window = shown(App::new(&Config::default(), None));

    for letter in ["h", "i"] {
        window.key(rune::KeyEvent {
            key: rune::Key::Text(letter.into()),
            mods: rune::Mods::default(),
        });
    }
    pass(&mut window);
    assert_eq!(window.state.edit.text, "hi");
}

#[test]
fn what_a_turn_took_is_one_line_until_it_is_opened() {
    let mut app = talk(0);
    let footer = block("footer", "footer", "ended", "queued 0s");
    app.blocks = vec![block("footer", "footer", "ended", "queued 0s")];

    assert!(app.folds(&footer) && !app.is_open(&footer));
    app.toggle("footer");
    assert!(app.is_open(&footer));
}

#[test]
fn what_is_typed_after_a_press_elsewhere_goes_to_the_field() {
    let mut window = shown(talk(1));
    press(&mut window, "fold:call");

    window.key(rune::KeyEvent {
        key: rune::Key::Text("x".into()),
        mods: rune::Mods::default(),
    });
    pass(&mut window);
    assert_eq!(window.state.edit.text, "x");
}

#[test]
fn an_image_is_drawn_within_its_room_and_anything_else_is_a_name() {
    let file = |kind: &str, width, height| HeldOut {
        sha256: "0".repeat(64),
        bytes: 1024,
        kind: kind.into(),
        name: "a".into(),
        width,
        height,
    };
    let png = |width, height| file("image/png", width, height);

    assert_eq!(view::drawn(&png(100, 50), false), Some((100.0, 50.0)));
    assert_eq!(view::drawn(&png(640, 640), true), Some((320.0, 320.0)));
    assert_eq!(view::drawn(&png(720, 3600), false), Some((72.0, 360.0)));
    assert_eq!(view::drawn(&png(0, 0), false), None);
    assert_eq!(view::drawn(&file("image/svg+xml", 9, 9), false), None);
}

#[test]
fn the_commands_are_a_press_away_and_say_what_was_spent() {
    let mut window = shown(talk(1));
    press(&mut window, "commands");
    assert!(window.state.palette.is_some());

    window.update(|app: &mut App, _: &mut Tx| {
        app.palette = None;
        app.usage = Some(Usage::new());
    });
    pass(&mut window);
    assert!(window.find("spent").is_some());

    press(&mut window, "close-spent");
    assert!(window.state.usage.is_none());
}

#[test]
fn a_prompt_that_waits_says_its_words() {
    assert_eq!(view::prompt(&block("1", "you", "", "sent")), "sent");
    assert_eq!(view::prompt(&block("2", "queued", "waits", "")), "waits");
}
