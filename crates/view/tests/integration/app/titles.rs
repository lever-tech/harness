//! Titles follow the shown session, including while a menu covers its history.
use super::sessions::{at, brief, choose, done, known};
use super::*;

/// Without a brief, the title still names the shown session from its own view.
#[test]
fn the_title_names_the_shown_session_before_its_brief_arrives() {
    let mut app = following();
    assert_eq!(app.screen(0).title, "root");
    let glance = Glance {
        name: Some("fix-login".into()),
        ..Glance::default()
    };
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    assert_eq!(app.screen(0).title, "fix-login");
}

/// Owner updates change the title's state and the label uses the shown view's name first.
#[test]
fn the_title_follows_the_shown_sessions_name_and_state() {
    let mut app = following();
    let named = Brief {
        name: Some("fix-login".into()),
        ..at(brief("root", 1), Phase::Thinking)
    };
    known(&mut app, vec![named.clone()], 0);
    assert_eq!(app.screen(0).title, "fix-login · thinking");

    known(&mut app, vec![at(named, Phase::Approval)], 1);
    assert_eq!(app.screen(1).title, "fix-login · asks you");
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance {
                name: Some("new-name".into()),
                ..Glance::default()
            }),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        2,
    );
    assert_eq!(app.screen(2).title, "new-name · asks you");
}

/// The prefix matches the border's count, excluding the shown session and quiet children.
#[test]
fn the_title_and_border_share_the_count_of_other_sessions_needing_the_person() {
    let mut app = following();
    known(
        &mut app,
        vec![
            at(brief("root", 1), Phase::Approval),
            at(brief("other", 1), Phase::Approval),
            done(brief("ended", 1), 4),
            done(brief("root/child", 1), 4),
            at(brief("working", 1), Phase::Tool),
        ],
        0,
    );
    let screen = app.screen(0);
    assert_eq!(screen.title, "(2) root · asks you");
    assert!(
        screen
            .lines
            .iter()
            .any(|line| line.text().contains("2 waiting"))
    );

    known(&mut app, vec![brief("other", 1), brief("ended", 1)], 1);
    let screen = app.screen(1);
    assert_eq!(screen.title, "root · asks you");
    assert!(
        !screen
            .lines
            .iter()
            .any(|line| line.text().contains("waiting"))
    );
}

/// Menus keep the title of the session underneath and continue tracking owner updates.
#[test]
fn an_open_menu_keeps_the_sessions_title_and_updates_its_waiting_count() {
    let mut app = following();
    known(&mut app, vec![at(brief("root", 1), Phase::Thinking)], 0);
    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);
    assert_eq!(app.screen(0).title, "root · thinking");

    known(&mut app, vec![at(brief("other", 1), Phase::Approval)], 1);
    assert_eq!(app.screen(1).title, "(1) root · thinking");
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.screen(1).title, "(1) root · thinking");
}

/// Choosing a session changes both the title's identity and which needs count as others.
#[test]
fn switching_sessions_changes_the_title_to_the_one_now_shown() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 1), at(brief("other", 1), Phase::Approval)],
        0,
    );
    assert_eq!(app.screen(0).title, "(1) root · idle");

    choose(&mut app, "other");
    assert_eq!(app.screen(0).title, "other · asks you");
    press(&mut app, control('o'));
    assert_eq!(app.screen(0).title, "(1) root · idle");
}
