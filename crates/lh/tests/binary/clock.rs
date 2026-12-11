//! The test clock, moved by more than one thread of one test at once: the
//! stalls a peer's tick ends and the waits a client reports are both time
//! the test moves, and no move may be lost to another.
use lh_testkit::{advance, clock};
use std::{fs, thread, time::Duration};

/// How many threads move the clock, and how often: enough moves at once that
/// a move lost between two others is not a rare accident.
const MOVERS: u64 = 28;
const MOVES: u64 = 25;

#[test]
fn every_move_of_the_clock_is_counted() {
    let dir = lh_testkit::tempdir();
    thread::scope(|scope| {
        for _ in 0..MOVERS {
            let dir = dir.path();
            scope.spawn(move || {
                for _ in 0..MOVES {
                    advance(dir, Duration::from_millis(1));
                }
            });
        }
    });

    let moved: u64 = fs::read_to_string(clock(dir.path()))
        .expect("the clock was moved")
        .trim()
        .parse()
        .expect("a time");
    assert_eq!(moved, MOVERS * MOVES, "every move is kept");
}
