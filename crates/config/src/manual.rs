//! The configuration manual `lh config help` prints and the page `man` reads:
//! the prose in `config.md`, and the field reference built from the fields
//! themselves.
use crate::{
    layer::{FILE_ONLY, Layer, PROFILE_ONLY},
    roff,
};

/// The prose of the manual `lh config help` prints, with `{{fields}}` where
/// the field reference goes: that part is built from the fields themselves.
pub const MANUAL: &str = include_str!("config.md");
/// One field as the manual prints it: its name, what its type takes, and its
/// doc comment.
pub struct Field {
    pub name: &'static str,
    /// What the type takes, which the derive reads off the field's type.
    pub accepts: fn() -> String,
    pub(crate) doc: &'static str,
}
impl Field {
    /// Its doc comments as one line, which the manual prints as its row, and a
    /// test holds to a table cell.
    pub fn doc(&self) -> &'static str {
        self.doc.trim()
    }
}

/// The field reference: one row per field, in the order the struct writes
/// them, so a field's doc comment is its row.
fn reference() -> String {
    let mut out =
        String::from("| Field | Takes | Set in | What it does |\n| --- | --- | --- | --- |\n");
    for field in Layer::FIELDS {
        out += &format!(
            "| `{}` | {} | {} | {} |\n",
            field.name,
            (field.accepts)(),
            scope(field.name),
            field.doc()
        );
    }
    out
}

/// The layer a field may be set in, as the reference says it.
pub(crate) fn scope(name: &str) -> &'static str {
    if FILE_ONLY.contains(&name) {
        "file"
    } else if PROFILE_ONLY.contains(&name) {
        "profile"
    } else {
        "both"
    }
}

/// The manual `lh config help` prints: the prose in `config.md`, with the field
/// reference built from the fields themselves at the line that says
/// `{{fields}}`.
pub fn manual() -> String {
    MANUAL.replace("{{fields}}", &reference())
}

/// The same manual as a page `man` prints: the prose with the macros it reads,
/// and the field reference as one tagged entry per field, since a page has no
/// room for a table.
pub fn man() -> String {
    let (before, after) = MANUAL
        .split_once("{{fields}}")
        .expect("the manual marks where the fields go");
    format!(
        "{}{}{}",
        roff::prose(before),
        reference_man(),
        roff::prose(after)
    )
}

/// The field reference as a page reads it: the field's name on its own line,
/// what its type takes and the layer that may set it under it, then its doc
/// comment, indented two columns in.
///
/// Two columns is one fewer than the shortest name, so a name never shares its
/// line with the phrase, and every entry reads the same.
fn reference_man() -> String {
    let mut out = String::new();
    for field in Layer::FIELDS {
        out += &format!(
            ".IP \"\\fB{}\\fP\" 2\n.I {} \\(en {}\n.br\n{}\n",
            roff::text(field.name),
            roff::inline(&(field.accepts)()),
            scope(field.name),
            roff::inline(field.doc()),
        );
    }
    out
}
