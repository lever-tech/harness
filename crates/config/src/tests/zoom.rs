//! A file's `zoom` says how much of a session the client shows when it
//! opens.
use super::{closed::files, *};
use crate::zoom::zoom;

const INLINE: &str = "{id: m, provider: {endpoint: https://provider.invalid/x}}";
use lh_core::error::Result;
use lh_front::zoom::Zoom;

fn read(body: &str) -> Result<Zoom> {
    zoom(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn a_file_that_says_nothing_opens_at_the_story() {
    assert_eq!(read("profiles: {}\n").unwrap(), Zoom::Story);
    assert_eq!(read("zoom: story\n").unwrap(), Zoom::Story);
    assert_eq!(read("zoom: steps\n").unwrap(), Zoom::Steps);
    assert_eq!(read("zoom: everything\n").unwrap(), Zoom::All);
}

#[test]
fn a_level_is_one_of_the_three_and_names_its_field() {
    for body in ["zoom: near\n", "zoom: true\n", "zoom: Steps\n"] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(report.contains("field `zoom`"), "{report}");

        for level in ["story", "steps", "everything"] {
            assert!(report.contains(level), "{report}");
        }
    }
}

#[test]
fn a_list_where_one_level_goes_is_refused() {
    let error = read("zoom: [steps]\n").unwrap_err();
    let report = error.report(false);

    assert_eq!(error.name(), "InvalidConfig");
    assert!(report.contains("field `zoom`"), "{report}");
}

#[test]
fn checking_the_file_refuses_a_level_that_is_not_one_of_the_three() {
    let body = format!("profiles:\n  a: {{model: {INLINE}}}\nzoom: near\n");
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let checked = crate::check::check(Path::new("/home/config.yaml"), &tree, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
    .unwrap();
    let report = checked.report(false);

    assert_eq!(checked.errors.len(), 1, "{report}");
    assert!(
        report.contains("field `zoom`") && report.contains("everything"),
        "{report}"
    );
}
