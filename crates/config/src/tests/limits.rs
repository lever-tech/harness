//! A provider declares where its rate windows are read: response headers, or
//! a command that prints them. Both are bounded, and a block that says
//! neither is refused at its line.
use super::{closed::files, *};
use lh_core::limits::{Form, Scale};

/// The resolved profile of a file whose provider record is `provider`.
fn read(provider: &str) -> Result<lh_core::limits::Spec> {
    let body = format!("profiles:\n  a:\n    model:\n      id: m\n      provider:\n{provider}\n");
    let tree = files(&[("/home/config.yaml", &body)])?;
    let cfg = parse(&tree)?;

    cfg.profile.limits.ok_or_else(|| Error::new("NoLimits"))
}

/// The configuration `tree` reads, as the reader takes it.
fn parse(tree: &crate::tree::Tree) -> Result<Config> {
    Config::parse(Path::new("/home/config.yaml"), tree, None, None, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Prompts::default()
        })
    })
}

/// A provider's record with an endpoint, indented for the place it stands.
fn provider(limits: &str) -> String {
    format!("        endpoint: https://provider.invalid/x\n{limits}")
}

/// What `body` fails with, as a report, and the line it says.
fn refused(body: &str) -> (String, usize) {
    let tree = files(&[("/home/config.yaml", body)]).unwrap();
    let error = parse(&tree).err().expect(body);
    let report = error.report(false);
    let line = report
        .split("line: ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|line| line.trim().parse().ok())
        .unwrap_or(0);

    (report, line)
}

#[test]
fn headers_read_in_the_order_written_each_with_its_scale_and_reset() {
    let spec = read(&provider(
        "        limits:\n\
         \x20         headers:\n\
         \x20           - {label: 5h, used: x-primary-used-percent, scale: percent, reset: {header: x-primary-reset-at, form: epoch}}\n\
         \x20           - {label: 7d, used: x-secondary-used-fraction, scale: fraction}",
    ))
    .unwrap();

    assert!(spec.command.is_none());
    assert_eq!(spec.headers.len(), 2);
    let first = &spec.headers[0];

    assert_eq!(first.label, "5h");
    assert_eq!(first.used, "x-primary-used-percent");
    assert_eq!(first.scale, Scale::Percent);
    let reset = first.reset.as_ref().unwrap();

    assert_eq!(reset.name, "x-primary-reset-at");
    assert_eq!(reset.form, Form::Epoch);
    assert_eq!(spec.headers[1].label, "7d");
    assert_eq!(spec.headers[1].scale, Scale::Fraction);
    assert!(spec.headers[1].reset.is_none());
}

#[test]
fn a_command_is_bounded_and_a_header_block_needs_no_bound_to_say_nothing() {
    let spec = read(&provider(
        "        limits:\n          command: [/home/limits]\n",
    ))
    .unwrap();
    let command = spec.command.unwrap();

    assert!(spec.headers.is_empty());
    assert_eq!(command.argv.program(), Path::new("/home/limits"));
    assert_eq!(command.timeout_s, lh_core::limits::TIMEOUT_S);
    assert_eq!(command.max_bytes, lh_core::limits::OUTPUT_LIMIT);
    assert_eq!(command.interval_s, lh_core::limits::INTERVAL_S);

    // A block may say both, and its bounds are its own.
    let both = read(&provider(
        "        limits:\n\
         \x20         headers: [{label: 5h, used: x-used, scale: percent}]\n\
         \x20         command: [/home/limits, --json]\n\
         \x20         timeout_s: 2\n\
         \x20         max_bytes: 4096\n\
         \x20         interval_s: 300",
    ))
    .unwrap();
    let command = both.command.unwrap();

    assert_eq!(both.headers.len(), 1);
    assert_eq!(command.argv.args(), ["--json"]);
    assert_eq!(command.timeout_s, 2);
    assert_eq!(command.max_bytes, 4096);
    assert_eq!(command.interval_s, 300);
}

#[test]
fn a_provider_read_by_a_model_declares_limits_as_one_written_under_it() {
    let body = "providers:\n  plan:\n    endpoint: https://provider.invalid/x\n    limits:\n      headers: [{label: 5h, used: x-used, scale: percent}]\nprofiles:\n  a:\n    model: {id: m, provider: providers/plan}\n";
    let tree = files(&[("/home/config.yaml", body)]).unwrap();
    let cfg = parse(&tree).unwrap();

    assert_eq!(cfg.profile.limits.unwrap().headers[0].label, "5h");
}

#[test]
fn a_limits_block_is_closed_and_keeps_its_lines() {
    let missing = "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n        limits: {}\n";
    let (report, line) = refused(missing);

    assert!(
        report.contains("limits needs headers, command, or both"),
        "{report}"
    );
    assert_eq!(line, 7);

    // A field the block does not have is refused where it stands.
    let unknown = "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n        limits: {header: x}\n";
    let (report, line) = refused(unknown);

    assert!(
        report.contains("allowed fields: headers, command, timeout_s, max_bytes, interval_s"),
        "{report}"
    );
    assert_eq!(line, 7);

    // A deadline and a size belong to a command, and a window needs both of
    // its own fields.
    for (body, line, reason) in [
        (
            "        limits: {headers: [{label: 5h, used: x-used, scale: percent}], timeout_s: 9}",
            7,
            "only a limits command has a deadline, a size or an interval",
        ),
        (
            "        limits: {headers: [{label: 5h, scale: percent}]}",
            7,
            "missing required field `used`",
        ),
        (
            "        limits: {headers: [{label: 5h, used: x-used}]}",
            7,
            "missing required field `scale`",
        ),
        (
            "        limits: {headers: [{label: 5h, used: x-used, scale: half}]}",
            7,
            "percent",
        ),
        (
            "        limits: {headers: [{label: 5 h, used: x-used, scale: percent}]}",
            7,
            "a window's label is 1 to 16 bytes",
        ),
        (
            "        limits: {headers: [{label: 5h, used: x used, scale: percent}]}",
            7,
            "names one response header",
        ),
        (
            "        limits: {headers: [{label: 5h, used: x-used, scale: percent}, {label: 5h, used: x-other, scale: percent}]}",
            7,
            "`5h` is a window already",
        ),
        (
            "        limits: {headers: [{label: 5h, used: x-used, scale: percent, reset: {header: x-reset}}]}",
            7,
            "missing required field `form`",
        ),
        (
            "        limits: {command: [/home/limits], timeout_s: 31}",
            7,
            "in 1..=30",
        ),
        (
            "        limits: {command: [/home/limits], max_bytes: 100}",
            7,
            "in 512..=65536",
        ),
        (
            "        limits: {command: [/home/limits], timeout_s: 30, interval_s: 10}",
            7,
            "an interval is at least the deadline, or two runs would overlap",
        ),
    ] {
        let body = format!(
            "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n{body}\n"
        );
        let (report, at) = refused(&body);

        assert!(report.contains(reason), "{report}");
        assert_eq!(at, line, "{report}");
    }
}

#[test]
fn at_most_eight_windows_are_declared() {
    let windows = (0..=lh_core::limits::WINDOWS)
        .map(|n| format!("            - {{label: {n}h, used: x-{n}, scale: percent}}\n"))
        .collect::<String>();
    let body = format!(
        "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n        limits:\n          headers:\n{windows}"
    );
    let (report, line) = refused(&body);

    assert!(report.contains("at most 8 limits windows"), "{report}");
    // The ninth window is refused where it stands: eight lines of windows
    // after the list's key.
    assert_eq!(line, 17, "{report}");
}
