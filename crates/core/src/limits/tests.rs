//! What a declared window reads as, and what a border says of it.
use super::*;

/// The reading of a spec whose headers are `values`, at `now`.
fn read(spec: &Spec, values: &[(&str, &str)], now: Wall) -> Limits {
    spec.read(now, |name| {
        values
            .iter()
            .find(|(header, _)| *header == name)
            .map(|(_, value)| value.as_bytes())
    })
}

fn window(label: &str, used: &str, scale: Scale) -> WindowSpec {
    WindowSpec {
        label: label.into(),
        used: used.into(),
        scale,
        reset: None,
    }
}

/// The test epoch: a wall time these readings are taken at.
const NOW: Wall = Wall::from_millis(1_700_000_000_000);
/// 2027-01-01T00:00:00Z, as Unix milliseconds.
const JAN_2027: Wall = Wall::from_millis(1_798_761_600_000);

#[test]
fn a_percent_header_and_a_fraction_header_read_the_same_window() {
    let percent = Spec {
        headers: vec![window("5h", "x-used", Scale::Percent)],
        command: None,
    };
    let fraction = Spec {
        headers: vec![window("5h", "x-used", Scale::Fraction)],
        command: None,
    };

    assert_eq!(
        read(&percent, &[("x-used", "37")], NOW).windows[0].used,
        0.37
    );
    assert_eq!(
        read(&fraction, &[("x-used", "0.37")], NOW).windows[0].used,
        0.37
    );
    // A percent may carry its mark, which changes nothing.
    assert_eq!(
        read(&percent, &[("x-used", " 37% ")], NOW).windows[0].used,
        0.37
    );
    // The two scales do not read one another's number.
    assert_eq!(
        read(&fraction, &[("x-used", "37")], NOW).windows[0].used,
        37.0
    );
}

#[test]
fn a_reset_reads_as_epoch_rfc3339_or_seconds_after() {
    let spec = |form| Spec {
        headers: vec![WindowSpec {
            label: "5h".into(),
            used: "x-used".into(),
            scale: Scale::Percent,
            reset: Some(Reset {
                name: "x-reset".into(),
                form,
            }),
        }],
        command: None,
    };
    let reset = |form, value: &str| {
        read(&spec(form), &[("x-used", "1"), ("x-reset", value)], NOW).windows[0].reset_ms
    };

    assert_eq!(reset(Form::Epoch, "1798761600"), Some(JAN_2027));
    assert_eq!(reset(Form::Rfc3339, "2027-01-01T00:00:00Z"), Some(JAN_2027));
    assert_eq!(
        reset(Form::Rfc3339, "2027-01-01T01:00:00+01:00"),
        Some(JAN_2027)
    );
    assert_eq!(
        reset(Form::Rfc3339, "2027-01-01T00:00:00.250Z"),
        Some(JAN_2027.after(250))
    );
    assert_eq!(
        reset(Form::Rfc3339, "2026-12-31T19:00:00-05:00"),
        Some(JAN_2027)
    );
    assert_eq!(
        reset(Form::SecondsAfter, "3600"),
        Some(NOW.after(3_600_000))
    );
    // A reset that does not read is no reset.
    assert_eq!(reset(Form::Epoch, ""), None);
}

#[test]
fn garbage_is_no_window_rather_than_a_wrong_one() {
    let percent = Spec {
        headers: vec![window("5h", "x-used", Scale::Percent)],
        command: None,
    };
    let used_of = |value: &str| read(&percent, &[("x-used", value)], NOW).windows.len();

    for garbage in ["", "  ", "many", "NaN", "inf", "-1", "12,5"] {
        assert_eq!(used_of(garbage), 0, "{garbage:?} is no reading");
    }
    // A date that is not one.
    for garbage in [
        "2027-13-01T00:00:00Z",
        "2027-02-30T00:00:00Z",
        "2027-01-01T00:00:00",
        "nonsense",
    ] {
        let spec = Spec {
            headers: vec![WindowSpec {
                label: "5h".into(),
                used: "x-used".into(),
                scale: Scale::Percent,
                reset: Some(Reset {
                    name: "x-reset".into(),
                    form: Form::Rfc3339,
                }),
            }],
            command: None,
        };
        let reading = read(&spec, &[("x-used", "1"), ("x-reset", garbage)], NOW);

        assert_eq!(reading.windows[0].reset_ms, None, "{garbage:?}");
    }
}

#[test]
fn only_the_declared_headers_are_asked_for() {
    let spec = Spec {
        headers: vec![
            WindowSpec {
                label: "5h".into(),
                used: "x-primary".into(),
                scale: Scale::Percent,
                reset: Some(Reset {
                    name: "x-primary-reset".into(),
                    form: Form::Epoch,
                }),
            },
            WindowSpec {
                label: "7d".into(),
                used: "x-secondary".into(),
                scale: Scale::Percent,
                reset: None,
            },
        ],
        command: None,
    };
    let response = [
        ("x-primary", "37"),
        ("x-primary-reset", "1767225600"),
        ("x-secondary", "12"),
        ("x-undeclared", "anything"),
        ("authorization", "secret"),
    ];
    let mut asked = Vec::new();
    let reading = spec.read(NOW, |name| {
        asked.push(name.to_owned());
        response
            .iter()
            .find(|(header, _)| *header == name)
            .map(|(_, value)| value.as_bytes())
    });

    assert_eq!(asked, ["x-primary", "x-primary-reset", "x-secondary"]);
    assert_eq!(reading.windows.len(), 2);
    // Nothing of the response but those numbers is in the reading.
    let kept = serde_json::to_string(&reading).unwrap();

    assert!(!kept.contains("secret"), "{kept}");
    assert!(!kept.contains("anything"), "{kept}");
}

#[test]
fn a_half_reading_says_only_the_window_that_read() {
    let spec = Spec {
        headers: vec![
            window("5h", "x-primary", Scale::Percent),
            window("7d", "x-secondary", Scale::Percent),
        ],
        command: None,
    };
    let reading = read(&spec, &[("x-primary", "37"), ("x-secondary", "junk")], NOW);

    assert_eq!(reading.line(NOW).as_deref(), Some("5h 37%"));
    // Nothing read at all is nothing to say.
    assert_eq!(read(&spec, &[], NOW).line(NOW), None);
}

#[test]
fn a_window_past_its_reset_is_dropped_and_never_shown_stale() {
    let reading = Limits {
        windows: vec![
            Window {
                label: "5h".into(),
                used: 0.37,
                reset_ms: Some(NOW.after(1)),
            },
            Window {
                label: "7d".into(),
                used: 0.12,
                reset_ms: None,
            },
        ],
    };

    assert_eq!(reading.line(NOW).as_deref(), Some("5h 37% · 7d 12%"));
    assert_eq!(reading.line(NOW.after(1)).as_deref(), Some("7d 12%"));

    let spent = Limits {
        windows: vec![Window {
            label: "5h".into(),
            used: 0.37,
            reset_ms: Some(NOW),
        }],
    };

    assert_eq!(spent.line(NOW), None);
    assert_eq!(spent.level(NOW), None);
}

#[test]
fn the_voice_rises_at_four_fifths_and_at_nineteen_twentieths() {
    let level = |used| {
        Limits {
            windows: vec![Window {
                label: "5h".into(),
                used,
                reset_ms: None,
            }],
        }
        .level(NOW)
    };

    assert_eq!(level(0.0), None);
    assert_eq!(level(0.799), None);
    assert_eq!(level(NEAR), Some(Level::Near));
    assert_eq!(level(0.949), Some(Level::Near));
    assert_eq!(level(OVER), Some(Level::Over));
    assert_eq!(level(1.03), Some(Level::Over));
}

#[test]
fn the_fullest_window_says_how_loud_the_border_is() {
    let reading = Limits {
        windows: vec![
            Window {
                label: "5h".into(),
                used: 0.37,
                reset_ms: None,
            },
            Window {
                label: "7d".into(),
                used: 0.96,
                reset_ms: None,
            },
        ],
    };

    assert_eq!(reading.level(NOW), Some(Level::Over));
    assert_eq!(reading.line(NOW).as_deref(), Some("5h 37% · 7d 96%"));
}

#[test]
fn a_command_json_is_a_reading_or_it_is_nothing() {
    let body = br#"{"windows": [{"label": "5h", "used": 0.37, "reset_ms": 1767225600000},
                      {"label": "7d", "used": 0.12}]}"#;
    let reading = decode(body).unwrap();

    assert_eq!(reading.line(NOW).as_deref(), Some("5h 37% · 7d 12%"));

    for bad in [
        &br#"not json"#[..],
        br#"{"windows": [{"label": "", "used": 0.1}]}"#,
        br#"{"windows": [{"label": "5h", "used": -0.1}]}"#,
        br#"{"windows": [{"label": "5h", "used": "half"}]}"#,
        br#"{"windows": [], "extra": 1}"#,
        br#"{"windows": [{"label": "5h"}]}"#,
    ] {
        let error = decode(bad).unwrap_err();

        assert_eq!(error.name(), "InvalidLimits", "{bad:?}");
    }
    // Every window it may hold: one more is refused.
    let many = format!(
        r#"{{"windows":[{}]}}"#,
        (0..=WINDOWS)
            .map(|n| format!(r#"{{"label":"{n}","used":0.1}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );

    assert_eq!(decode(many.as_bytes()).unwrap_err().name(), "InvalidLimits");
}

#[test]
fn a_border_never_spends_a_separator_on_nothing() {
    let empty = Limits::default();

    assert_eq!(empty.line(NOW), None);
    assert_eq!(empty.level(NOW), None);
    assert!(empty.open(NOW).next().is_none());
}

#[test]
fn a_refusal_is_over_when_the_window_used_up_resets() {
    let hour = |hours: u64| NOW.after(hours * 60 * 60 * 1000);
    let reading = |windows: &[(f64, Option<u64>)]| Limits {
        windows: (windows.iter())
            .map(|(used, reset)| Window {
                label: "w".into(),
                used: *used,
                reset_ms: reset.map(hour),
            })
            .collect(),
    };
    let resets = |windows| reading(windows).resets(NOW);

    // A week that is only nearly used refuses nothing.
    assert_eq!(resets(&[(1.0, Some(2)), (0.96, Some(90))]), Some(hour(2)));
    // Both are used up: the later one holds.
    assert_eq!(resets(&[(1.0, Some(2)), (1.02, Some(90))]), Some(hour(90)));
    // The reading is from the request before the one refused.
    assert_eq!(resets(&[(0.98, Some(2)), (0.96, Some(90))]), Some(hour(2)));
    // One that is not near its limit is not why, and one past its reset or
    // with none says no time.
    assert_eq!(resets(&[(0.5, Some(2))]), None);
    assert_eq!(resets(&[(1.0, Some(0)), (1.0, None)]), None);
}
