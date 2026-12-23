//! New attention is announced once, only beyond the focused screen.
use super::sessions::{at, brief, done, known};
use super::*;

/// Each newly urgent state announces itself from either quiet state, once per transition.
#[test]
fn an_unfocused_session_notifies_once_when_work_or_idleness_becomes_a_need() {
    let idle = brief("other", 1);
    let running = at(idle.clone(), Phase::Tool);
    let asking = at(idle.clone(), Phase::Approval);
    let unseen = done(idle.clone(), 4);
    let failed = Brief {
        fault: Some("broken".into()),
        ..idle.clone()
    };

    for old in [idle, running] {
        for (new, state) in [
            (&asking, "asks you"),
            (&failed, "failed · broken"),
            (&unseen, "done"),
        ] {
            let mut app = following();
            app.handle(Occurrence::Focused(false), 0);
            assert!(known(&mut app, vec![old.clone()], 0).is_empty());

            assert_eq!(
                known(&mut app, vec![new.clone()], 1),
                [Intent::Notify(format!("other: {state}"))]
            );
            assert!(known(&mut app, vec![new.clone()], 2).is_empty());
        }
    }
}

/// The word that rings says of what, so it can be judged from where it is read.
#[test]
fn a_notification_says_what_is_asked_and_how_an_answer_begins() {
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    known(&mut app, vec![brief("other", 1)], 0);

    let mut asking = at(brief("other", 1), Phase::Approval);
    asking.call = Some("git push\n--force".into());
    assert_eq!(
        known(&mut app, vec![asking], 1),
        [Intent::Notify("other: asks you · git push".into())]
    );

    known(&mut app, vec![at(brief("other", 1), Phase::Tool)], 2);
    let mut ended = done(brief("other", 1), 4);
    ended.ended.as_mut().unwrap().said = Some("Pushed to main.\nNext".into());
    assert_eq!(
        known(&mut app, vec![ended], 3),
        [Intent::Notify("other: done · Pushed to main.".into())]
    );
}

/// Attaching out of focus does not ring for questions, failures or results already waiting.
#[test]
fn first_sight_of_a_session_never_notifies() {
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    let failed = Brief {
        fault: Some("broken".into()),
        ..brief("failed", 1)
    };

    assert!(
        known(
            &mut app,
            vec![
                at(brief("asks", 1), Phase::Approval),
                failed,
                done(brief("ended", 1), 4),
            ],
            1,
        )
        .is_empty()
    );
    assert!(text(&mut app).contains("3 asks"));
}

/// A focused screen uses its border, both by default and after focus returns.
#[test]
fn focused_transitions_update_the_border_without_notifying() {
    let mut app = following();
    assert!(known(&mut app, vec![brief("other", 1)], 0).is_empty());
    assert!(known(&mut app, vec![at(brief("other", 1), Phase::Approval)], 1).is_empty());
    assert!(text(&mut app).contains("1 asks"));

    app.handle(Occurrence::Focused(false), 2);
    assert!(known(&mut app, vec![brief("other", 1)], 2).is_empty());
    app.handle(Occurrence::Focused(true), 3);
    assert!(known(&mut app, vec![done(brief("other", 1), 4)], 3).is_empty());
    assert!(text(&mut app).contains("1 asks"));
}

/// Already needing the person is not another arrival, even when the kind of need changes.
#[test]
fn changes_between_needs_and_changes_back_to_work_do_not_notify() {
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    known(&mut app, vec![at(brief("other", 1), Phase::Approval)], 0);
    let failed = Brief {
        fault: Some("broken".into()),
        ..brief("other", 1)
    };

    for update in [
        failed,
        done(brief("other", 1), 4),
        at(brief("other", 1), Phase::Tool),
    ] {
        assert!(known(&mut app, vec![update], 1).is_empty());
    }
    assert!(!text(&mut app).contains("waiting"));
    assert_eq!(
        known(&mut app, vec![at(brief("other", 1), Phase::Approval)], 2),
        [Intent::Notify("other: asks you".into())]
    );
}

/// A batch announces each new need under its updated label, including the shown session.
#[test]
fn each_new_need_in_a_batch_notifies_with_the_sessions_current_name() {
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    known(&mut app, vec![brief("root", 1), brief("other", 1)], 0);
    let renamed = Brief {
        name: Some("fix-login".into()),
        ..at(brief("other", 1), Phase::Approval)
    };

    assert_eq!(
        known(&mut app, vec![done(brief("root", 1), 4), renamed], 1),
        [
            Intent::Notify("root: done".into()),
            Intent::Notify("fix-login: asks you".into()),
        ]
    );
}

/// A list that answers a watch is not news, however its rows stand, and
/// never is a session this client has not seen before.
#[test]
fn a_list_that_answers_a_watch_is_not_news_but_a_change_after_it_is() {
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    known(&mut app, vec![at(brief("other", 1), Phase::Tool)], 0);

    // The whole list again, now asking: what is already known is no arrival.
    app.handle(Occurrence::Found, 1);
    assert!(known(&mut app, vec![at(brief("other", 1), Phase::Approval)], 2).is_empty());

    // Nor is a row no one here has seen, whatever it needs.
    app.handle(Occurrence::Found, 3);
    let fresh = [
        at(brief("other", 1), Phase::Approval),
        at(brief("fresh", 1), Phase::Approval),
    ];
    assert!(known(&mut app, fresh.into(), 4).is_empty());

    // A change after the list is news, as it was before it.
    known(&mut app, vec![at(brief("other", 1), Phase::Tool)], 5);
    assert_eq!(
        known(&mut app, vec![at(brief("other", 1), Phase::Approval)], 6),
        [Intent::Notify("other: asks you".into())]
    );
}

/// A client asked not to notify says nothing, and says it again once told
/// to: the need is still shown by the border.
#[test]
fn notification_can_be_turned_off_and_on() {
    let mut app = following();
    app.set_notify(false);
    app.handle(Occurrence::Focused(false), 0);
    known(&mut app, vec![brief("other", 1)], 0);

    let asking = at(brief("other", 1), Phase::Approval);
    assert!(known(&mut app, vec![asking.clone()], 1).is_empty());

    // The need is not news once said, so let it work again before it asks.
    known(&mut app, vec![at(brief("other", 1), Phase::Tool)], 2);
    app.set_notify(true);
    assert_eq!(
        known(&mut app, vec![asking], 3),
        [Intent::Notify("other: asks you".into())]
    );
}

/// A session put away makes no sound from outside the tree the person is
/// shown: a run that is not listed does not ring the screen, but one in the
/// shown session's tree does.
#[test]
fn a_put_away_session_rings_only_inside_the_shown_tree() {
    let put_away = |id: &str, at_ms: u64| Brief {
        archived: true,
        ..brief(id, at_ms)
    };
    let asking_later = |id: &str| Brief {
        archived: true,
        ..at(brief(id, 1), Phase::Approval)
    };

    // `following()` shows `root`: its children are in its tree, `other/` is not.
    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    assert!(known(&mut app, vec![put_away("other", 1)], 0).is_empty());
    assert!(known(&mut app, vec![asking_later("other")], 1).is_empty());

    let mut app = following();
    app.handle(Occurrence::Focused(false), 0);
    assert!(known(&mut app, vec![put_away("root/child", 1)], 0).is_empty());
    assert_eq!(
        known(
            &mut app,
            vec![Brief {
                archived: true,
                ..at(brief("root/child", 1), Phase::Approval)
            }],
            1
        ),
        [Intent::Notify("child: asks you".into())]
    );
}
