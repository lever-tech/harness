//! The reader's field tables rendered as help and man-page reference.
use crate::{roff, schema};

const MANUAL: &str = include_str!("config.md");

fn reference(man: bool) -> String {
    let mut out = String::new();
    for (record, fields) in schema::RECORDS {
        if man {
            out += &format!(".SS {}\n", roff::text(record));
        } else {
            out +=
                &format!("### {record}\n\n| Field | Takes | What it does |\n| --- | --- | --- |\n");
        }
        for field in *fields {
            if man {
                out += &format!(
                    ".IP \"\\fB{}\\fP\" 2\n.I {}\n.br\n{}\n",
                    roff::text(field.name),
                    roff::inline(field.takes),
                    roff::inline(field.doc)
                );
            } else {
                out += &format!(
                    "| `{}` | {} | {} |\n",
                    field.name,
                    field.takes.replace('|', "or"),
                    field.doc
                );
            }
        }
        out.push('\n');
    }
    out
}

pub fn manual() -> String {
    MANUAL.replace("{{fields}}", &reference(false))
}

pub fn man() -> String {
    let (before, after) = MANUAL.split_once("{{fields}}").expect("reference marker");
    format!(
        "{}{}{}",
        roff::prose(before),
        reference(true),
        roff::prose(after)
    )
}
