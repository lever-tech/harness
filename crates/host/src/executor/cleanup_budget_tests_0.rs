use super::*;
#[test]
fn frozen_clock_has_a_literal_cleanup_poll_bound() {
    let dir = lh_testkit::tempdir();
    let clock = Clock::test(Some(dir.path().join("clock")));
    // Independent literal oracles, not the implementation's constants.
    for (duration, productive, quiet) in [
        (Duration::from_secs(1), 1280, 20),
        (Duration::from_millis(200), 256, 4),
    ] {
        for mode in 0..3 {
            let mut budget = CleanupBudget::new(&clock, duration);
            let mut calls = 0;
            while let Some(result) = budget.poll(&clock, || {
                calls += 1;
                match mode {
                    0 => Ok(true),
                    1 => Ok(false),
                    _ => Err(Error::new("PollFixture")),
                }
            }) {
                assert_eq!(result.is_err(), mode == 2);
            }
            assert_eq!(calls, if mode == 1 { quiet } else { productive });
        }
    }
}
