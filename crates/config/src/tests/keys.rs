//! A file's `keys` binds key sequences of the client to its commands.
use super::closed::files;
use crate::keys::keys;
use lh_core::error::Result;
use std::collections::BTreeMap;

fn read(body: &str) -> Result<BTreeMap<String, String>> {
    keys(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn a_file_that_says_nothing_binds_nothing() {
    assert_eq!(read("profiles: {}\n").unwrap(), BTreeMap::new());
}

#[test]
fn keys_bind_a_sequence_to_a_command() {
    let bound = read("keys: {ctrl+n: new, alt+c: compact}\n").unwrap();
    let expected = BTreeMap::from([
        ("alt+c".to_owned(), "compact".to_owned()),
        ("ctrl+n".to_owned(), "new".to_owned()),
    ]);

    assert_eq!(bound, expected);
}

#[test]
fn keys_that_are_not_a_map_of_text_name_their_field() {
    for (body, reason) in [
        ("keys: [ctrl+n]\n", "expected a map"),
        ("keys: ctrl+n\n", "expected a map"),
        ("keys: {ctrl+n: [next]}\n", "expected a string"),
    ] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(
            report.contains(reason) && report.contains("field `keys`"),
            "{report}"
        );
    }
}
