//! A file's `notify` says whether the client tells the person a session they
//! are not looking at needs them.
use super::closed::files;
use crate::notify::notify;
use lh_core::error::Result;

fn read(body: &str) -> Result<bool> {
    notify(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn a_file_that_says_nothing_notifies() {
    assert!(read("profiles: {}\n").unwrap());
    assert!(read("notify: true\n").unwrap());
    assert!(!read("notify: false\n").unwrap());
}

#[test]
fn a_notify_that_is_not_a_boolean_names_its_field() {
    for body in ["notify: yes\n", "notify: 1\n", "notify: [true]\n"] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(
            report.contains("expected a boolean") && report.contains("field `notify`"),
            "{report}"
        );
    }
}
