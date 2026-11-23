//! Warming the provider's cache from the palette: one tracked tag, answered
//! by its own `Done` or cleared on failure and disconnect.
use super::*;

fn warm_tag(intents: &[Intent]) -> u64 {
    intents
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Warm { tag, session }) => {
                assert_eq!(session, "root");
                Some(*tag)
            }
            _ => None,
        })
        .expect("a warm request")
}

#[test]
fn warm_sends_up_warm_and_reports_done_only_for_its_own_tag() {
    let mut app = following();

    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app));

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
    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app));

    app.handle(Occurrence::Lost(None), 0);
    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(!text(&mut app).contains("cache warmed"));

    let mut app = following();
    kind(&mut app, "/warm");
    let tag = warm_tag(&enter(&mut app));

    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: "NothingToWarm".into(),
        }),
        0,
    );
    assert!(text(&mut app).contains("NothingToWarm"));

    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(!text(&mut app).contains("cache warmed"));
}

#[test]
fn warm_without_a_connection_is_refused_locally() {
    let mut app = following();
    app.handle(Occurrence::Lost(None), 0);

    kind(&mut app, "/warm");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("not warmed: there is no connection to lh yet"),
        "{}",
        text(&mut app)
    );
}
