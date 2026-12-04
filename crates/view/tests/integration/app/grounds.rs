//! The screen stands on the terminal's own ground.
//!
//! A written background is a slab: on a dark terminal and on a light one it
//! is a band the person did not choose, and it says "this is a different
//! surface" where the ink already says what the row is. So no ground of the
//! theme a file with none wears names one, and no row of the screen asks for
//! one. The one mark that paints a background is the person's own selection,
//! a low-glare palette gray. A frame that names any other background is drawn
//! with `48;5;` or `48;2;`, which is what this holds: the invariant behind
//! those bytes.
use super::*;
use crate::common::{answer, done, started, user};
use lh_front::{
    Line,
    line::Style,
    theme::{Color, Look, Theme},
};

/// Every look the painter resolves for a frame: the role of the ground a
/// row's leftover cells take, then each of its spans over that ground, with
/// the text that role draws.
fn looks(lines: &[Line], theme: &Theme) -> Vec<(Style, String, Look)> {
    let mut said = Vec::new();

    for line in lines {
        let ground = line.paper.unwrap_or(Style::Text);

        said.push((ground, line.text(), theme.look(ground)));
        for span in &line.spans {
            said.push((
                span.style,
                span.text.clone(),
                theme.ink(span.style, line.paper),
            ));
        }
    }

    said
}

#[test]
fn no_row_of_the_screen_paints_a_slab_behind_it() {
    let theme = Theme::default();
    let mut app = following();

    // A person's prompt, the answer to it, and the draft's border.
    for (seq, record) in [
        started(1),
        user("what stands behind me"),
        answer("nothing"),
        done(1),
    ]
    .into_iter()
    .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    let draft = app.screen(0).lines;

    // A person's words stand on a ground of their own still: what changed is
    // that the ground names no color of its own.
    assert!(
        draft.iter().any(|line| line.paper == Some(Style::Paper)),
        "a prompt stands on its own ground"
    );

    // A menu's chosen row stands under the cursor.
    kind(&mut app, "/");
    let menu = app.screen(0).lines;

    assert!(
        menu.iter()
            .any(|line| line.spans.iter().any(|span| span.style == Style::Selection)),
        "a row is chosen"
    );

    // The one background the theme names is the person's own mark: a
    // low-glare palette gray, never the terminal's colors reversed into a
    // white slab.
    let selection = theme.look(Style::Selection);
    assert_eq!(selection.bg, Some(Color::Index(8)));
    assert!(!selection.reverse);

    for (what, lines) in [("draft", &draft), ("menu", &menu)] {
        for (style, text, look) in looks(lines, &theme) {
            let expected = match style {
                Style::Selection => Some(Color::Index(8)),
                _ => None,
            };

            assert_eq!(look.bg, expected, "{what}: {text:?} names a background");
        }
    }
}
