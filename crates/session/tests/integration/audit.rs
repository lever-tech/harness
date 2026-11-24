//! `scripts/audit-sessions.py` keeps its copies of the log's names in lockstep.
use lh_core::error::Error;
use lh_session::{record, retry::transient};
use std::collections::BTreeSet;

const AUDIT: &str = include_str!("../../../../scripts/audit-sessions.py");
const RETRY: &str = include_str!("../../src/retry.rs");

/// The text of the auditor's `name = ...` constant.
fn constant(name: &str) -> &'static str {
    let start = AUDIT.find(&format!("\n{name} = ")).expect(name) + name.len() + 4;
    let rest = &AUDIT[start..];
    let end = match rest.starts_with("frozenset({") {
        true => rest.find("})").unwrap(),
        false => rest.find('\n').unwrap(),
    };
    &rest[..end]
}

/// The quoted names in `text`.
fn quoted(text: &'static str) -> BTreeSet<&'static str> {
    text.split('"').skip(1).step_by(2).collect()
}

#[test]
fn the_auditor_knows_the_logs_version_types_and_transient_faults() {
    assert_eq!(constant("VERSION").parse(), Ok(record::VERSION));

    // Serde names every record type when it refuses an unknown one.
    let refused = serde_json::from_str::<record::Record>(r#"{"type":"?"}"#);
    let refused = refused.err().unwrap().to_string();
    let expected = refused.split("expected one of ").nth(1).unwrap();
    let types: BTreeSet<_> = expected.split('`').skip(1).step_by(2).collect();
    assert_eq!(quoted(constant("TYPES")), types);

    let names = quoted(constant("TRANSIENT"));
    // A stopgap until retry.rs exports its names: its one constant arm.
    let candidates = names.iter().copied().chain(quoted(RETRY));
    let candidates = candidates.chain([Error::EMPTY_RESPONSE]);
    let transient_names: BTreeSet<_> = candidates
        .filter(|&name| transient(&Error::new(name), 0))
        .collect();
    assert_eq!(names, transient_names);

    let status = |code: u16| transient(&Error::new("HttpStatus"), code);
    let retryable: BTreeSet<u16> = (100..500).filter(|&code| status(code)).collect();
    let listed = constant("RETRYABLE_STATUS")
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect();
    assert_eq!(retryable, listed);
    assert!((500..600).all(status));
}
