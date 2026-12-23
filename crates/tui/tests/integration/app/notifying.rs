//! What needs the person rings when they are away, once, and only if it lasts.
use super::sessions::{at, brief, done, known};
use super::*;
use lh_front::notify::{Need, Notify, Ring, Sessions, State, When};
use lh_view::alert::{APART_MS, STANDS_MS};

fn away() -> App {
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    app
}

fn asking(id: &str) -> Brief {
    at(brief(id, 1), Phase::Approval)
}

/// What the client is asked to ring as time comes to `now_ms`.
fn rings(app: &mut App, now_ms: u64) -> Vec<Ring> {
    app.handle(Occurrence::Due, now_ms)
        .into_iter()
        .filter_map(|intent| match intent {
            Intent::Ring(ring) => Some(ring),
            _ => None,
        })
        .collect()
}

/// What `briefs`, told at `now_ms`, ring once they have stood.
fn stood(app: &mut App, briefs: Vec<Brief>, now_ms: u64) -> Vec<String> {
    known(app, briefs, now_ms);
    rings(app, now_ms + STANDS_MS)
        .into_iter()
        .map(|ring| format!("{}: {}", ring.title, ring.body))
        .collect()
}

#[test]
fn a_session_that_begins_to_need_the_person_rings_once_from_either_quiet_state() {
    let idle = brief("other", 1);
    let mut asks = asking("other");
    asks.call = Some("git push\n--force".into());
    let failed = Brief {
        fault: Some("broken".into()),
        ..idle.clone()
    };
    let mut ended = done(idle.clone(), 4);
    ended.ended.as_mut().unwrap().said = Some("Pushed to main.\nNext".into());

    for old in [idle.clone(), at(idle, Phase::Tool)] {
        for (new, said) in [
            (&asks, "other: asks you · git push"),
            (&failed, "other: failed · broken"),
            (&ended, "other: done · Pushed to main."),
        ] {
            let mut app = away();
            known(&mut app, vec![old.clone()], 0);
            assert_eq!(stood(&mut app, vec![new.clone()], 1), [said]);
            assert!(stood(&mut app, vec![new.clone()], 10_000).is_empty());
        }
    }
}

/// Answered at another client within the moment, it is no news to anyone.
#[test]
fn a_need_that_does_not_last_does_not_ring() {
    let mut app = away();
    known(&mut app, vec![brief("other", 1)], 0);
    known(&mut app, vec![asking("other")], 0);
    assert!(rings(&mut app, STANDS_MS - 1).is_empty());

    known(
        &mut app,
        vec![at(brief("other", 1), Phase::Tool)],
        STANDS_MS - 1,
    );
    assert!(rings(&mut app, 60_000).is_empty());
}

/// The client says when it is to look again, so a ring waits for no key.
#[test]
fn the_moment_a_need_has_stood_is_one_the_client_wakes_at() {
    let mut app = away();
    known(&mut app, vec![brief("other", 1)], 0);
    known(&mut app, vec![asking("other")], 100);

    assert_eq!(app.due(100), Some(100 + STANDS_MS));
}

#[test]
fn what_was_waiting_when_the_client_came_does_not_ring() {
    let mut app = away();
    let failed = Brief {
        fault: Some("broken".into()),
        ..brief("failed", 1)
    };
    let waiting = vec![asking("asks"), failed, done(brief("ended", 1), 4)];

    assert!(stood(&mut app, waiting, 1).is_empty());
    assert!(text(&mut app).contains("3 asks"));
}

/// A person at the client sees it there, unless the file says to ring anyway.
#[test]
fn a_person_who_is_here_is_not_rung_unless_they_ask_to_be() {
    for (when, expected) in [(When::Away, 0), (When::Always, 1)] {
        let mut app = following();
        app.set_notify(Notify {
            when,
            ..Notify::default()
        });
        known(&mut app, vec![brief("other", 1)], 0);
        assert_eq!(stood(&mut app, vec![asking("other")], 1).len(), expected);
        assert!(text(&mut app).contains("1 asks"));
    }
}

/// tmux may never speak of focus: a client left untouched is one left, and
/// one word of focus settles it.
#[test]
fn a_terminal_that_never_says_so_is_left_once_nothing_is_done_in_it() {
    let mut app = following();
    app.set_focus_unsure();
    app.handle(Occurrence::Key(key("a")), 100_000);
    known(&mut app, vec![brief("other", 1)], 100_000);
    assert!(stood(&mut app, vec![asking("other")], 110_000).is_empty());

    known(&mut app, vec![brief("other", 1)], 120_000);
    assert_eq!(stood(&mut app, vec![asking("other")], 170_000).len(), 1);

    app.handle(Occurrence::Focused(true), 180_000);
    known(&mut app, vec![brief("other", 1)], 180_000);
    assert!(stood(&mut app, vec![asking("other")], 900_000).is_empty());
}

#[test]
fn a_need_that_turns_into_another_does_not_ring_again() {
    let mut app = away();
    known(&mut app, vec![brief("other", 1)], 0);
    assert_eq!(stood(&mut app, vec![asking("other")], 1).len(), 1);
    assert!(stood(&mut app, vec![done(brief("other", 1), 4)], 10_000).is_empty());
}

/// Many at once are one ring, and what follows close waits for its turn.
#[test]
fn needs_that_come_together_are_one_ring() {
    let mut app = away();
    known(
        &mut app,
        vec![brief("root", 1), brief("other", 1), brief("late", 1)],
        0,
    );
    let renamed = Brief {
        name: Some("fix-login".into()),
        ..asking("other")
    };
    known(&mut app, vec![done(brief("root", 1), 4), renamed], 0);

    let one = rings(&mut app, STANDS_MS);
    assert_eq!(
        one,
        [Ring {
            session: None,
            title: "2 sessions need you".into(),
            body: "fix-login: asks you · root: done".into(),
        }]
    );

    known(&mut app, vec![asking("late")], STANDS_MS);
    assert!(rings(&mut app, 2 * STANDS_MS).is_empty());
    assert_eq!(rings(&mut app, STANDS_MS + APART_MS).len(), 1);
}

/// What began while the connection was down is news when it is back; a
/// session nobody here has seen is not.
#[test]
fn a_need_that_began_while_the_connection_was_down_rings() {
    let mut app = away();
    known(&mut app, vec![at(brief("other", 1), Phase::Tool)], 0);

    app.handle(Occurrence::Found, 1);
    let list = vec![asking("other"), asking("fresh")];
    assert_eq!(stood(&mut app, list, 2), ["other: asks you"]);
}

#[test]
fn the_file_says_which_needs_ring_and_whose() {
    let only = |notify: Notify| {
        let mut app = away();
        app.set_notify(notify);
        known(&mut app, vec![brief("root", 1), brief("other", 1)], 0);
        stood(
            &mut app,
            vec![asking("root"), done(brief("other", 1), 4)],
            1,
        )
    };

    assert!(only(Notify::silent()).is_empty());
    assert_eq!(
        only(Notify {
            on: vec![Need::Done],
            ..Notify::default()
        }),
        ["other: done"]
    );
    assert_eq!(
        only(Notify {
            sessions: Sessions::Shown,
            ..Notify::default()
        }),
        ["root: asks you"]
    );
}

/// A run that is in no list does not ring from outside the tree on screen.
#[test]
fn a_put_away_session_rings_only_inside_the_shown_tree() {
    for (id, expected) in [("other", 0), ("root/child", 1)] {
        let put_away = |brief: Brief| Brief {
            archived: true,
            ..brief
        };
        let mut app = away();
        known(&mut app, vec![put_away(brief(id, 1))], 0);
        assert_eq!(
            stood(&mut app, vec![put_away(asking(id))], 1).len(),
            expected
        );
    }
}

/// The terminal is told of the session on screen and of the agents beneath it
/// that do something, and of nobody else's.
#[test]
fn a_terminal_is_told_of_the_session_on_screen_and_what_works_beneath_it() {
    let mut app = following();
    known(
        &mut app,
        vec![
            at(brief("root", 1), Phase::Tool),
            asking("root/child"),
            brief("root/quiet", 1),
            asking("other"),
        ],
        0,
    );
    let told: Vec<_> = app
        .records()
        .into_iter()
        .map(|record| (record.id, record.state))
        .collect();

    assert_eq!(
        told,
        [
            (None, State::Working),
            (Some("child".into()), State::Blocked)
        ]
    );
}
