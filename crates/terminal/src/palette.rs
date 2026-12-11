//! A theme as this terminal can show it. NO_COLOR takes every color away;
//! without truecolor, each `#rrggbb` becomes its nearest 256-color entry.
use lh_front::{
    line::Style,
    theme::{Color, Look, Theme},
};
use std::ffi::OsStr;

/// Holds what the environment asks of colors, read as the UI starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Env {
    no_color: bool,
    truecolor: bool,
}
impl Env {
    pub(crate) fn new(no_color: Option<&OsStr>, colorterm: Option<&OsStr>) -> Self {
        Self {
            no_color: no_color.is_some_and(|value| !value.is_empty()),
            truecolor: colorterm.is_some_and(|value| value == "truecolor" || value == "24bit"),
        }
    }
    pub(crate) fn from_env() -> Self {
        Self::new(
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var_os("COLORTERM").as_deref(),
        )
    }

    /// The theme as this terminal shows it. Without colors a role keeps its
    /// attributes, and one a background of its own set apart is reversed.
    /// The selection is underlined instead: a paper row is set apart the same
    /// way, and reversing both would leave the selection invisible on it.
    pub(crate) fn theme(self, theme: &Theme) -> Theme {
        let shown = |color| match color {
            Color::Rgb(r, g, b) if !self.truecolor => Color::Index(nearest([r, g, b])),
            color => color,
        };

        theme.map(|style, look| {
            if self.no_color {
                let selected = style == Style::Selection;
                let apart = style != Style::Text && look.bg.is_some() && !selected;

                return Look {
                    fg: None,
                    bg: None,
                    reverse: look.reverse || apart,
                    underline: look.underline || selected,
                    ..look
                };
            }

            Look {
                fg: look.fg.map(shown),
                bg: look.bg.map(shown),
                ..look
            }
        })
    }
}

/// Returns the palette entry nearest `rgb` by squared distance, of 16-255: the
/// 6x6x6 cube and the grayscale ramp. Entries 0-15 follow the terminal's theme and
/// are never chosen; a tie goes to the lower index.
fn nearest(rgb: [u8; 3]) -> u8 {
    let target = rgb.map(i32::from);
    let mut best = (i32::MAX, 16);
    for index in 16..=255 {
        let distance: i32 = entry(index)
            .iter()
            .zip(target)
            .map(|(value, target)| (value - target).pow(2))
            .sum();
        if distance < best.0 {
            best = (distance, index);
        }
    }
    best.1
}

fn entry(index: u8) -> [i32; 3] {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    match index {
        16..=231 => {
            let n = usize::from(index - 16);
            [LEVELS[n / 36], LEVELS[(n / 6) % 6], LEVELS[n % 6]]
        }
        _ => {
            let gray = 8 + 10 * i32::from(index - 232);
            [gray; 3]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(no_color: Option<&str>, colorterm: Option<&str>) -> Env {
        Env::new(no_color.map(OsStr::new), colorterm.map(OsStr::new))
    }

    fn rgb(hex: u32) -> Color {
        Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
    }

    /// A theme whose text is `fg` on `bg`.
    fn text(fg: Color, bg: Color) -> Theme {
        let mut theme = Theme::default();
        let look = Look {
            fg: Some(fg),
            bg: Some(bg),
            ..Look::default()
        };
        theme.set(Style::Text, look);
        theme
    }

    /// The colors text is drawn with.
    fn drawn(theme: &Theme) -> (Color, Color) {
        let look = theme.look(Style::Text);

        (look.fg.unwrap(), look.bg.unwrap())
    }

    #[test]
    fn without_truecolor_each_hex_color_is_its_nearest_palette_entry() {
        let theme = env(None, None).theme(&text(rgb(0x000000), rgb(0xff0000)));
        assert_eq!(drawn(&theme), (Color::Index(16), Color::Index(196)));

        // 128 is on the ramp (244); the cube's nearest gray, 135, is farther.
        let theme = env(None, None).theme(&text(rgb(0x808080), rgb(0xffffff)));
        assert_eq!(drawn(&theme), (Color::Index(244), Color::Index(231)));
    }

    #[test]
    fn every_palette_entry_maps_to_itself() {
        for index in 16..=255 {
            let [r, g, b] = entry(index).map(|channel| channel as u8);
            let theme = env(None, None).theme(&text(Color::Rgb(r, g, b), Color::Default));
            assert_eq!(drawn(&theme).0, Color::Index(index), "{index}");
        }
    }

    #[test]
    fn truecolor_keeps_hex_colors_only_for_colorterm_truecolor_or_24bit() {
        let color = Color::Rgb(10, 11, 12);
        let theme = text(color, color);
        for colorterm in [Some("truecolor"), Some("24bit")] {
            let shown = env(None, colorterm).theme(&theme);
            assert_eq!(drawn(&shown), (color, color), "{colorterm:?}");
        }

        // Nearest to (10, 11, 12) is the ramp's 8 (232), not the cube's black.
        let near = Color::Index(232);
        for colorterm in [None, Some(""), Some("TrueColor"), Some("256color")] {
            let shown = env(None, colorterm).theme(&theme);
            assert_eq!(drawn(&shown), (near, near), "{colorterm:?}");
        }
    }

    #[test]
    fn the_terminals_own_colors_pass_through_whatever_the_environment() {
        let theme = text(Color::Index(7), Color::Default);

        assert_eq!(env(None, None).theme(&theme), theme);
        assert_eq!(env(None, Some("24bit")).theme(&theme), theme);
        // Set but empty does not count.
        assert_eq!(env(Some(""), None).theme(&theme), theme);
    }

    /// The shine is three steps the first sixteen entries carry, and three
    /// attributes alone on a screen that is shown no color at all.
    #[test]
    fn the_shine_keeps_to_the_sixteen_and_to_attributes_without_color() {
        let theme = Theme::default();

        // Bright black for the words it leaves, white for the edge, bright
        // white and bold for the crown: nothing a terminal with sixteen
        // entries must approximate.
        for colorterm in [None, Some("truecolor"), Some("24bit")] {
            let shown = env(None, colorterm).theme(&theme);
            let base = shown.stated(Style::ShineBase);
            let edge = shown.stated(Style::ShineEdge);
            let core = shown.stated(Style::ShineCore);

            assert_eq!((base.fg, base.dim), (Some(Color::Index(8)), true));
            assert_eq!(
                (edge.fg, edge.dim, edge.bold),
                (Some(Color::Index(7)), false, false)
            );
            assert_eq!((core.fg, core.bold), (Some(Color::Index(15)), true));
        }

        // With no color, the three steps are dim, plain and bold.
        for colorterm in [None, Some("truecolor")] {
            let shown = env(Some("1"), colorterm).theme(&theme);
            let base = shown.stated(Style::ShineBase);
            let edge = shown.stated(Style::ShineEdge);
            let core = shown.stated(Style::ShineCore);

            assert_eq!((base.fg, base.dim, base.bold), (None, true, false));
            assert_eq!((edge.fg, edge.dim, edge.bold), (None, false, false));
            assert_eq!((core.fg, core.dim, core.bold), (None, false, true));
        }
    }

    #[test]
    fn no_color_leaves_attributes_and_reverses_what_a_background_set_apart() {
        let theme = text(Color::Index(7), rgb(0x000000));
        for colorterm in [None, Some("truecolor")] {
            let shown = env(Some("1"), colorterm).theme(&theme);

            for (style, _) in Style::ROLES {
                let (look, was) = (shown.stated(style), theme.stated(style));
                assert_eq!((look.fg, look.bg), (None, None), "{style:?}");
                assert_eq!(look.bold, was.bold, "{style:?}");
            }

            // Text has the screen's background, which sets nothing apart; the
            // selection stood on palette 8, which no color may keep, and is
            // underlined so that a paper a file sets apart with a background
            // still shows it. A paper that names no background sets nothing
            // apart.
            let selection = shown.stated(Style::Selection);
            assert!(selection.underline);
            assert!(!selection.reverse);
            assert!(!shown.stated(Style::Text).reverse);
            assert!(!shown.stated(Style::Muted).reverse);
            assert!(shown.stated(Style::Paper).reverse);
            assert!(!shown.stated(Style::Paper).underline);
        }
    }
}
