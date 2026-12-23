//! The `theme` of a file: a look for each role the client draws.
use lh_config::{
    schema::{self, Record},
    tree::{At, Tree, scalar},
};
use lh_core::error::Result;
use lh_front::{
    line::Style,
    theme::{Color, Look, Theme},
};

/// The theme the file states under `theme`, as a record or the name of
/// one. A role it leaves out, and every role of a file with no theme, looks
/// as the terminal's own colors make it.
pub(crate) fn theme(tree: &Tree) -> Result<Theme> {
    let mut theme = Theme::default();
    let Some(found) = tree.find("theme")? else {
        return Ok(theme);
    };
    let record = Record::read(tree, found.at, schema::THEME)?;

    for (style, name) in Style::ROLES {
        if let Some(at) = record.get(name) {
            theme.set(style, look(tree, at)?);
        }
    }
    Ok(theme)
}

/// A look is a color, which is that of its text, or a record.
fn look(tree: &Tree, at: At<'_>) -> Result<Look> {
    let at = tree.input(at)?;
    if scalar(at.node).is_some() {
        return Ok(Look {
            fg: Some(color(tree, at)?),
            ..Look::default()
        });
    }

    let record = Record::read(tree, at, schema::LOOK)?;
    let color = |name| record.get(name).map(|at| color(tree, at)).transpose();
    let set = |name| -> Result<bool> { Ok(record.typed(name)?.unwrap_or(false)) };

    Ok(Look {
        fg: color("fg")?,
        bg: color("bg")?,
        bold: set("bold")?,
        dim: set("dim")?,
        italic: set("italic")?,
        underline: set("underline")?,
        reverse: set("reverse")?,
    })
}

fn color(tree: &Tree, at: At<'_>) -> Result<Color> {
    let at = tree.input(at)?;
    let read = scalar(at.node).and_then(Color::parse);

    read.ok_or_else(|| {
        let reason = format!("a color is {}", Color::FORMS);
        tree.fail(at, "InvalidConfig", &reason)
    })
}
