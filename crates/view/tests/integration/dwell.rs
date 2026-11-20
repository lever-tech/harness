//! The second an end of a turn must stay in sight before it counts as seen:
//! supplied times only, and nothing of focus, menus or connections.
use lh_view::dwell::{DWELL_MS, Dwell};

#[test]
fn the_second_is_the_one_both_surfaces_wait() {
    assert_eq!(DWELL_MS, 1_000);
}

#[test]
fn an_end_watched_for_the_whole_second_is_given_back_once() {
    let mut dwell = Dwell::default();

    assert_eq!(dwell.due(), None, "nothing is watched yet");
    assert_eq!(dwell.sample(Some(4), 100), None);
    assert_eq!(dwell.due(), Some(1_100));

    assert_eq!(dwell.sample(Some(4), 1_099), None, "not yet the second");
    assert!(dwell.due().is_some(), "it is still watched");

    assert_eq!(
        dwell.sample(Some(4), 1_100),
        Some(4),
        "the second is enough"
    );
    assert_eq!(dwell.due(), None, "what was seen is no longer watched");

    assert_eq!(dwell.sample(Some(4), 1_100), None, "a watch begins again");
    assert_eq!(dwell.due(), Some(2_100));
}

#[test]
fn another_end_or_a_moment_out_of_sight_begins_the_watch_again() {
    let mut dwell = Dwell::default();

    dwell.sample(Some(4), 0);
    assert_eq!(
        dwell.sample(Some(5), 900),
        None,
        "another end is not the one watched"
    );
    assert_eq!(dwell.due(), Some(1_900));

    assert_eq!(dwell.sample(None, 1_500), None, "nothing is in sight");
    assert_eq!(dwell.due(), None);

    assert_eq!(dwell.sample(Some(5), 1_800), None);
    assert_eq!(dwell.sample(Some(5), 2_799), None);
    assert_eq!(dwell.due(), Some(2_800));
    assert_eq!(dwell.sample(Some(5), 2_800), Some(5));
}

#[test]
fn forgetting_ends_the_watch_and_leaves_nothing_due() {
    let mut dwell = Dwell::default();

    dwell.sample(Some(4), 100);
    assert_eq!(dwell.due(), Some(1_100));

    dwell.forget();
    assert_eq!(dwell.due(), None);
    assert_eq!(dwell.sample(Some(4), 1_100), None, "the watch begins again");
}

#[test]
fn a_time_near_the_end_of_the_count_is_named_without_wrapping() {
    let mut dwell = Dwell::default();
    let last = u64::MAX;

    dwell.sample(Some(7), last - 10);

    assert_eq!(dwell.due(), Some(last), "the time saturates, never wraps");
    assert_eq!(dwell.sample(Some(7), last), Some(7));
}
