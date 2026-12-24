//! Warming the provider's cache from the palette: per-session tag tracking,
//! worded refusals, and cleanup on failure and disconnect.
use super::{
    sessions::{brief, choose, known},
    *,
};

/// The session says it has a prefix worth keeping: `warm` can act.
fn warmable(app: &mut App) {
    states(
        app,
        lh_client::protocol::Runtime {
            can_warm: Some(true),
            ..Default::default()
        },
    );
}

fn warm_tag(intents: &[Intent], expected_session: &str) -> u64 {
    intents
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Warm { tag, session }) => {
                assert_eq!(session, expected_session);
                Some(*tag)
            }
            _ => None,
        })
        .expect("a warm request")
}

#[test]
fn warm_sends_up_warm_and_reports_done_only_for_its_own_tag() {
    let mut app = following();
    warmable(&mut app);

    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app), "root");

    // Another request's `Done` is not this warm.
    app.handle(Occurrence::Down(Down::Done { tag: tag + 1 }), 0);
    assert!(!text(&mut app).contains("cache warmed"));

    // This warm's own `Done` reports it once.
    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(
        text(&mut app).contains("cache warmed"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn a_warm_that_fails_or_is_lost_with_the_connection_is_not_called_done() {
    let mut app = following();
    warmable(&mut app);
    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app), "root");

    app.handle(Occurrence::Lost(None), 0);
    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(!text(&mut app).contains("cache warmed"));

    let mut app = following();
    warmable(&mut app);
    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app), "root");

    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_client::protocol::WireError::from(&lh_core::Error::new("NothingToWarm")),
        }),
        0,
    );
    let screen = text(&mut app);
    assert!(
        screen.contains("nothing to warm: the conversation has not begun"),
        "{screen}"
    );

    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(!text(&mut app).contains("cache warmed"));

    // SessionBusy and multi-line provider errors are worded cleanly too.
    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app), "root");
    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_client::protocol::WireError::from(&lh_core::Error::new("SessionBusy")),
        }),
        0,
    );
    assert!(
        text(&mut app).contains("the session is at work"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn repeated_warm_while_in_flight_does_not_clobber_the_pending_tag() {
    let mut app = following();
    warmable(&mut app);
    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app), "root");

    kind(&mut app, "/warm");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("already warming"),
        "{}",
        text(&mut app)
    );

    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(
        text(&mut app).contains("cache warmed"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn warm_on_a_background_session_names_that_session_on_done_and_failure() {
    let mut app = following();
    warmable(&mut app);
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);

    // Warm `root`, switch to `other`, then `root` finishes.
    kind(&mut app, "/warm");
    let root_tag = warm_tag(&enter(&mut app), "root");

    choose(&mut app, "other");
    app.handle(
        Occurrence::Down(Down::Event {
            session: "other".into(),
            event: Event::Head {
                next: 0,
                glance: Box::new(Glance::default()),
                status: None,
                runtime: lh_client::protocol::Runtime {
                    can_warm: Some(true),
                    ..Default::default()
                },
                catchup: Vec::new(),
            },
        }),
        0,
    );

    app.handle(Occurrence::Down(Down::Done { tag: root_tag }), 0);
    let screen = text(&mut app);
    assert!(screen.contains("root: cache warmed"), "{screen}");

    // Warm `other`, switch back to `root`, then `other` fails.
    kind(&mut app, "/warm");
    let other_tag = warm_tag(&enter(&mut app), "other");
    choose(&mut app, "root");

    app.handle(
        Occurrence::Down(Down::Failed {
            tag: other_tag,
            error: lh_client::protocol::WireError::from(&lh_core::Error::new("SessionBusy")),
        }),
        0,
    );
    let screen = text(&mut app);
    assert!(screen.contains("other: the session is at work"), "{screen}");
}

#[test]
fn warm_without_a_connection_is_refused_locally() {
    let mut app = following();
    warmable(&mut app);
    app.handle(Occurrence::Lost(None), 0);

    kind(&mut app, "/warm");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("not warmed: there is no connection to lh"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn a_session_stopped_by_a_limit_can_go_on_at_the_reset_and_says_when() {
    let resets = Wall::from_millis(1_700_000_000_000);
    let runtime = |resume_ms| lh_client::protocol::Runtime {
        can_continue: true,
        ended: Some(lh_client::roster::Ended {
            seq: 3,
            outcome: lh_client::record::Outcome::Failed,
            error: Some("HttpStatus".into()),
            said: None,
            resets_ms: Some(resets),
            resume_ms,
        }),
        ..Default::default()
    };
    let asked = |intents: Vec<Intent>| {
        intents.into_iter().find_map(|intent| match intent {
            Intent::Send(Up::Resume { on, .. }) => Some(on),
            _ => None,
        })
    };
    let mut app = following();

    states(&mut app, runtime(None));
    assert!(!text(&mut app).contains("goes on at"));
    kind(&mut app, "/resume");
    assert_eq!(asked(enter(&mut app)), Some(true));

    // The same command takes it back.
    states(&mut app, runtime(Some(resets)));
    assert!(text(&mut app).contains("goes on at"), "{}", text(&mut app));
    kind(&mut app, "/resume");
    assert_eq!(asked(enter(&mut app)), Some(false));
}
