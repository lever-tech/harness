//! `scripts/audit-sessions.py` keeps its copies of the log's names in lockstep.
use lh_client::record;
use lh_session::retry;
use std::collections::BTreeSet;

const AUDIT: &str = include_str!("../../../../scripts/audit-sessions.py");

/// The text of the auditor's `name = ...` constant: a line, or a frozenset
/// of one name per line, without comments.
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

    let transient = BTreeSet::from_iter(retry::NETWORK.into_iter().chain(retry::PROVIDER));
    assert_eq!(quoted(constant("TRANSIENT")), transient);

    let numbers = |name| -> BTreeSet<u16> {
        constant(name)
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok())
            .collect()
    };
    assert_eq!(
        numbers("RETRYABLE_STATUS"),
        BTreeSet::from(retry::RETRYABLE_STATUS)
    );
    assert_eq!(
        numbers("SERVER"),
        BTreeSet::from([retry::SERVER.start, retry::SERVER.end])
    );
}
