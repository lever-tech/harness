//! Independent literal-byte verdicts for the performance observer. These
//! contain no PTY, process, real clock, sleeps, or production frame builder.
use lh_testkit::terminal::{CAPTURE, Observer};
use std::time::Duration;
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
// The writer's synchronized-output begin and end markers, spelled out here so
// this test shares no constant with the writer.
const S: &str = "\x1b[?2026h";
const E: &str = "\x1b[?2026l";

#[test]
fn split_coalesced_and_trailing_frames_keep_their_own_evidence() {
    let bytes = format!("prelude{E}{S}first{E}{S}second{E}{S}third{E}");
    let bytes = bytes.as_bytes();
    // The last byte always arrives at 2 ms, so the quiet window starts there.
    for cut in 0..bytes.len() {
        let mut observer = Observer::default();
        let fence = observer.expect(b"second");
        observer.feed(&bytes[..cut], ms(1));
        observer.feed(&bytes[cut..], ms(2));
        let frame = observer.frame_after(fence).unwrap();
        assert_eq!(frame.sequence, 2, "cut {cut}");
        assert!(!observer.quiet(ms(3), ms(2)));
        assert!(observer.quiet(ms(4), ms(2)));
    }
    let mut observer = Observer::default();
    observer.feed(format!("{S}old").as_bytes(), ms(1));
    let fence = observer.expect(b"new");
    observer.feed(format!("new{E}").as_bytes(), ms(2));
    assert!(
        observer.frame_after(fence).is_none(),
        "a pre-fence frame is stale"
    );
    observer.feed(format!("{S}new{E}{S}trailing\x1b[?").as_bytes(), ms(3));
    assert_eq!(observer.frame_after(fence).unwrap().sequence, 2);
    assert!(
        !observer.quiet(ms(100), ms(2)),
        "partial trailing frame is not settled"
    );
    observer.feed(b"2026l", ms(101));
    assert!(observer.quiet(ms(103), ms(2)));
}
#[test]
fn evidence_never_crosses_frames_and_capture_is_bounded() {
    let mut observer = Observer::default();
    let fence = observer.expect(b"abc");
    observer.feed(format!("{S}ab{E}{S}c{E}").as_bytes(), ms(1));
    assert!(observer.frame_after(fence).is_none());
    observer.expect(b"aab");
    observer.feed(format!("{S}aaaab{E}").as_bytes(), ms(2));
    assert_eq!(observer.frame_after(fence).unwrap().sequence, 3);
    observer.feed(&vec![b'x'; CAPTURE + 11], ms(3));
    let (bytes, discarded) = observer.captured();
    assert_eq!(bytes, vec![b'x'; CAPTURE]);
    assert!(discarded >= 11);
    assert!(
        !observer.quiet(ms(4), ms(2)),
        "trailing bytes move quiet fence"
    );
    assert!(observer.quiet(ms(5), ms(2)));
}

#[test]
fn a_start_marker_split_across_the_observation_fence_is_stale() {
    for cut in 1..=S.len() {
        let mut observer = Observer::default();
        observer.feed(&S.as_bytes()[..cut], ms(1));
        let fence = observer.expect(b"new");
        observer.feed(&S.as_bytes()[cut..], ms(2));
        observer.feed(format!("new{E}").as_bytes(), ms(2));
        assert!(observer.frame_after(fence).is_none(), "cut {cut}");
        observer.feed(format!("{S}new{E}").as_bytes(), ms(3));
        assert_eq!(observer.frame_after(fence).unwrap().sequence, 2);
    }
}
