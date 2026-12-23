//! A file's `notify` says which needs ring, when, and through what.
use super::files;
use crate::notify::notify;
use lh_core::error::Result;
use lh_front::notify::{How, Need, Notify, Report, Sessions, When};

fn read(body: &str) -> Result<Notify> {
    notify(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn a_boolean_rings_for_every_need_or_for_none() {
    assert_eq!(read("profiles: {}\n").unwrap(), Notify::default());
    assert_eq!(read("notify: true\n").unwrap(), Notify::default());

    let silent = read("notify: false\n").unwrap();
    assert!(silent.on.is_empty());
    assert_eq!(silent.report, [Report::Status, Report::Resume]);
}

#[test]
fn a_record_says_each_part_and_leaves_the_rest_as_it_is() {
    let said = read(
        "notify: {on: [asks, failed], when: always, sessions: shown, how: [bell], \
         command: [notify-send, -a, lh], report: [status]}\n",
    )
    .unwrap();

    assert_eq!(
        said,
        Notify {
            on: vec![Need::Asks, Need::Failed],
            when: When::Always,
            sessions: Sessions::Shown,
            how: vec![How::Bell],
            command: ["notify-send", "-a", "lh"].map(String::from).into(),
            report: vec![Report::Status],
        }
    );

    let some = read("notify: {on: [asks]}\n").unwrap();
    assert_eq!(some.on, [Need::Asks]);
    assert_eq!(some.how, Notify::default().how);
}

#[test]
fn what_it_cannot_be_is_refused_with_what_it_can() {
    for (body, reason) in [
        ("notify: yes\n", "a boolean or a record"),
        ("notify: 1\n", "a boolean or a record"),
        ("notify: {on: [asking]}\n", "asks, failed, done"),
        ("notify: {when: never}\n", "away, always"),
        ("notify: {how: [popup]}\n", "desktop, bell"),
        ("notify: {sound: true}\n", "a field of `notify`"),
    ] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(report.contains(reason), "{body}: {report}");
    }
}
