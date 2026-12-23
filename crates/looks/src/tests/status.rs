//! A file's `status` lists what each side of the status bar says, in its
//! order.
use super::files;
use crate::status::status;
use lh_config::layer::DEFAULT;
use lh_core::error::Result;
use lh_front::border::{Part, Status, Variable};

fn read(body: &str) -> Result<Status> {
    status(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn a_file_lists_the_parts_of_each_side_in_its_order() {
    assert_eq!(read("profiles: {}\n").unwrap(), Status::default());

    let listed = read("status: {left: [model, cost], right: []}\n").unwrap();
    assert_eq!(listed.left, [Part::Model, Part::Cost]);
    assert_eq!(listed.right, []);

    // A side left out keeps what it says by default.
    let left = read("status: {left: [zoom]}\n").unwrap();
    assert_eq!(left.right, Status::default().right);

    let tree = files(&[("/home/config.yaml", DEFAULT)]).unwrap();
    assert_eq!(status(&tree).unwrap(), Status::default());
}

#[test]
fn a_part_may_be_a_variable_of_a_shell() {
    let listed = read("status: {left: [$cwd, $db.PGDATABASE]}\n").unwrap();
    let variable = |shell: Option<&str>, name: &str| {
        Part::Variable(Variable {
            shell: shell.map(str::to_owned),
            name: name.into(),
        })
    };

    assert_eq!(
        listed.left,
        [variable(None, "cwd"), variable(Some("db"), "PGDATABASE")]
    );
    for body in ["$", "$.cwd", "$a-b", "$cwd, $cwd"] {
        assert!(
            read(&format!("status: {{left: [{body}]}}\n")).is_err(),
            "{body}"
        );
    }
}

#[test]
fn a_part_is_one_of_those_there_are_and_listed_once() {
    for body in [
        "status: {left: [model, session]}\n",
        "status: {left: [model], right: [model]}\n",
    ] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(report.contains("once"), "{report}");
    }

    assert!(read("status: {middle: [model]}\n").is_err());
    assert!(read("status: {left: model}\n").is_err());
}
