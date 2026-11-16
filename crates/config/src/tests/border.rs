//! A file's `border` lists what the draft's border says at its right, in
//! its order.
use super::{closed::files, *};
use crate::border::border;
use lh_front::border::Part;

fn read(body: &str) -> Result<Vec<Part>> {
    border(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn a_file_lists_the_parts_of_the_border_in_its_order() {
    // Saying nothing is the profile and its effort, and an empty list is none.
    assert_eq!(
        read("profiles: {}\n").unwrap(),
        [Part::Profile, Part::Effort]
    );
    assert_eq!(read("border: []\n").unwrap(), []);

    let listed = read("border: [model, cache, zoom]\n").unwrap();
    assert_eq!(listed, [Part::Model, Part::Cache, Part::Zoom]);

    // The default file names the profile and its effort too.
    let tree = files(&[("/home/config.yaml", DEFAULT)]).unwrap();
    assert_eq!(border(&tree).unwrap(), [Part::Profile, Part::Effort]);
}

#[test]
fn a_part_is_one_of_those_there_are_and_listed_once() {
    for body in ["border: [model, session]\n", "border: [model, model]\n"] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(
            report.contains("one of zoom, profile, model, effort, cache, once"),
            "{report}"
        );
    }

    // The cost and the context stand at the left: naming them says where
    // they are instead of listing what the right takes.
    for body in ["border: [cost]\n", "border: [model, context]\n"] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(
            report.contains("stand at the left of the border, always"),
            "{report}"
        );
    }

    assert!(read("border: model\n").is_err());
}
