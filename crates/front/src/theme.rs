//! How each role looks. A theme is the person's: it states a look per role
//! and derives nothing, so what the file says is what is drawn.
use crate::line::Style;

/// A color as a terminal knows it: its own for the place, an entry of its
/// palette, which follows its theme, or one given outright.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    #[default]
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}

/// The first eight palette entries by name; `bright-` before one is the
/// entry eight further on.
const NAMES: [&str; 8] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
];

impl Color {
    /// What a color is written as, for whoever is told theirs is none.
    pub const FORMS: &'static str =
        "default, a name such as red or bright-blue, a palette index 0 to 255, or six hex digits";

    /// Reads a color as a file writes it: `default`, the terminal's own; one
    /// of its sixteen by name; a palette index; or six hex digits, with a
    /// `#` or bare as color schemes pass them around.
    pub fn parse(text: &str) -> Option<Self> {
        if text == "default" {
            return Some(Self::Default);
        }

        let (bright, name) = match text.strip_prefix("bright-") {
            Some(name) => (8, name),
            None => (0, text),
        };
        if let Some(index) = NAMES.iter().position(|known| *known == name) {
            return Some(Self::Index(bright + index as u8));
        }

        let hex = text.strip_prefix('#').unwrap_or(text);
        if hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let byte = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();

            return Some(Self::Rgb(byte(0)?, byte(2)?, byte(4)?));
        }

        let digits = text.len() <= 3 && text.bytes().all(|byte| byte.is_ascii_digit());
        if digits {
            return text.parse().ok().map(Self::Index);
        }
        None
    }
}

/// How one role is drawn. A color it does not name is the one `text` has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Look {
    fn fg(color: u8) -> Self {
        Self {
            fg: Some(Color::Index(color)),
            ..Self::default()
        }
    }

    /// This look with `other` laid on it: its attributes as well, and its
    /// colors where this one names none.
    fn with(self, other: Self) -> Self {
        Self {
            fg: self.fg.or(other.fg),
            bg: self.bg.or(other.bg),
            bold: self.bold || other.bold,
            dim: self.dim || other.dim,
            italic: self.italic || other.italic,
            underline: self.underline || other.underline,
            reverse: self.reverse || other.reverse,
        }
    }
}

/// A look for every role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme([Look; Style::ROLES.len()]);

/// The theme of a file that names none: the terminal's own colors, and of
/// its palette only the first sixteen, which the person's terminal theme
/// chose. It uses the few of them that read on any background: no blue,
/// which many dark palettes leave too dark for text, and nothing reversed.
impl Default for Theme {
    fn default() -> Self {
        let mut theme = Self([Look::default(); Style::ROLES.len()]);
        let plain = Look::default();
        let bold = Look {
            bold: true,
            ..plain
        };

        // A person's message stands on its own ground: gray 236 of the 256,
        // fixed so that a band shows on a terminal of any theme, with bright
        // white on it so that the text reads on a light terminal too.
        theme.set(
            Style::Paper,
            Look {
                fg: Some(Color::Index(15)),
                bg: Some(Color::Index(236)),
                ..plain
            },
        );
        theme.set(Style::Muted, Look::fg(8));
        theme.set(Style::Chrome, Look::fg(8));
        theme.set(Style::Heading, bold);
        theme.set(Style::Marker, Look::fg(8));
        theme.set(Style::Code, Look::fg(6));
        theme.set(
            Style::Link,
            Look {
                underline: true,
                ..plain
            },
        );
        theme.set(Style::Strong, bold);
        theme.set(
            Style::Emphasis,
            Look {
                italic: true,
                ..plain
            },
        );
        theme.set(
            Style::Ask,
            Look {
                bold: true,
                ..Look::fg(3)
            },
        );
        theme.set(Style::Notice, Look::fg(3));
        theme.set(Style::Fault, Look::fg(1));
        // The person's own mark is a low-glare gray of the terminal's
        // palette, not its colors reversed: a reversed default is a white
        // slab on a dark terminal, where the eye already has too much of it.
        // Entry 8 follows the terminal's theme, as the other roles do.
        theme.set(
            Style::Selection,
            Look {
                bg: Some(Color::Index(8)),
                ..plain
            },
        );
        // What answers the query in a menu row: marked rather than colored, so
        // that it reads on a terminal of any theme and on a terminal shown no
        // color at all. It names no color of its own, so the ink of the row it
        // stands in runs through it, and no background: the row's ground, the
        // selection's under the cursor, runs under it.
        theme.set(
            Style::Match,
            Look {
                bold: true,
                underline: true,
                ..plain
            },
        );
        theme.set(
            Style::Misspelled,
            Look {
                underline: true,
                ..Look::fg(1)
            },
        );
        // The shine of work still going: a header's words left dim, an edge
        // either side of a crown at full brightness. Bright black through
        // white to bright white is in every terminal's first sixteen, and a
        // terminal shown no color at all is left with dim, plain and bold.
        theme.set(
            Style::ShineBase,
            Look {
                dim: true,
                ..Look::fg(8)
            },
        );
        theme.set(Style::ShineEdge, Look::fg(7));
        theme.set(
            Style::ShineCore,
            Look {
                bold: true,
                ..Look::fg(15)
            },
        );
        theme
    }
}

impl Theme {
    fn slot(style: Style) -> Option<usize> {
        Style::ROLES.iter().position(|(role, _)| *role == style)
    }

    /// Gives `style` this look, whole: nothing of the one it had stays.
    pub fn set(&mut self, style: Style, look: Look) {
        if let Some(slot) = Self::slot(style) {
            self.0[slot] = look;
        }
    }

    /// The look of `style` as the theme states it.
    pub fn stated(&self, style: Style) -> Look {
        match Self::slot(style) {
            Some(slot) => self.0[slot],
            None => self
                .stated(Style::Strong)
                .with(self.stated(Style::Emphasis)),
        }
    }

    /// The look `style` is drawn with: the colors it does not name are
    /// those of `text`.
    pub fn look(&self, style: Style) -> Look {
        self.ink(style, None)
    }

    /// The look `style` is drawn with on `paper`: the colors it does not
    /// name are the paper's, and those of `text` beyond them. A terminal
    /// without colors draws a ground's background as reverse, so a role on
    /// that ground reverses with it.
    pub fn ink(&self, style: Style, paper: Option<Style>) -> Look {
        let own = self.stated(style);
        let ground = paper.map_or_else(|| self.stated(Style::Text), |paper| self.look(paper));

        Look {
            fg: own.fg.or(ground.fg),
            bg: own.bg.or(ground.bg),
            reverse: own.reverse || ground.reverse,
            ..own
        }
    }

    /// The theme with every role's look passed through `each`: how a
    /// terminal that cannot show a color is given one it can.
    pub fn map(&self, each: impl Fn(Style, Look) -> Look) -> Self {
        let mut theme = self.clone();

        for (style, _) in Style::ROLES {
            theme.set(style, each(style, self.stated(style)));
        }
        theme
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_color_reads_as_files_and_schemes_write_it() {
        let read = [
            ("default", Color::Default),
            ("red", Color::Index(1)),
            ("bright-black", Color::Index(8)),
            ("bright-white", Color::Index(15)),
            ("0", Color::Index(0)),
            ("255", Color::Index(255)),
            ("#1a2B3c", Color::Rgb(0x1a, 0x2b, 0x3c)),
            ("1a2b3c", Color::Rgb(0x1a, 0x2b, 0x3c)),
            // Six digits are a color, never an index: one has at most three.
            ("000000", Color::Rgb(0, 0, 0)),
            ("181818", Color::Rgb(0x18, 0x18, 0x18)),
        ];
        for (text, color) in read {
            assert_eq!(Color::parse(text), Some(color), "{text}");
        }

        for text in [
            "",
            "256",
            "-1",
            "#fff",
            "#1a2b3",
            "bright-",
            "bright-default",
            "Red",
        ] {
            assert_eq!(Color::parse(text), None, "{text}");
        }
    }

    #[test]
    fn a_prompt_is_plain_in_the_theme_a_file_with_none_wears() {
        let theme = Theme::default();

        assert_eq!(theme.stated(Style::Text), Look::default());
        assert_eq!(theme.stated(Style::Prompt), Look::default());
        assert!(theme.stated(Style::Heading).bold);
        assert!(theme.stated(Style::Strong).bold);
        assert!(theme.stated(Style::Ask).bold);
    }

    #[test]
    fn a_row_on_a_paper_takes_the_papers_colors() {
        let theme = Theme::default();
        let paper = theme.look(Style::Paper);

        assert_eq!(
            (paper.fg, paper.bg),
            (Some(Color::Index(15)), Some(Color::Index(236)))
        );

        // A role that names no color is drawn in the paper's.
        let prompt = theme.ink(Style::Prompt, Some(Style::Paper));
        assert_eq!(
            (prompt.fg, prompt.bg),
            (Some(Color::Index(15)), Some(Color::Index(236)))
        );

        // One that names a color keeps it, on the paper's background.
        let code = theme.ink(Style::Code, Some(Style::Paper));
        assert_eq!(
            (code.fg, code.bg),
            (Some(Color::Index(6)), Some(Color::Index(236)))
        );

        // A row on no paper is drawn as before: over the colors of text.
        let plain = theme.ink(Style::Prompt, None);
        assert_eq!((plain.fg, plain.bg), (None, None));

        // A terminal without colors draws a ground's background as reverse
        // rather than a color (`lh-terminal` maps the theme so): the paper is
        // then this look, and a role on that row reverses with it.
        let mut no_color = Theme::default();
        no_color.set(
            Style::Paper,
            Look {
                reverse: true,
                ..Look::default()
            },
        );
        let on_paper = no_color.ink(Style::Prompt, Some(Style::Paper));
        let off_paper = no_color.ink(Style::Prompt, None);

        assert!(on_paper.reverse);
        assert!(!off_paper.reverse);
        assert_eq!((on_paper.fg, on_paper.bg), (None, None));
    }

    /// The default theme names a background only for a person's message
    /// (`Paper`) and their selection (`Selection`), never reversing the
    /// terminal's colors.
    #[test]
    fn the_default_theme_names_a_background_only_for_paper_and_selection() {
        let theme = Theme::default();

        for (style, name) in Style::ROLES {
            let look = theme.stated(style);
            let bg = look.bg;
            let expected = match style {
                Style::Paper => Some(Color::Index(236)),
                Style::Selection => Some(Color::Index(8)),
                _ => None,
            };

            assert_eq!(bg, expected, "{name}");
            assert!(!look.reverse, "{name}");
        }
    }

    #[test]
    fn a_role_is_drawn_as_stated_over_the_colors_of_text() {
        let mut theme = Theme::default();
        let (ink, paper) = (Color::Rgb(1, 1, 1), Color::Rgb(9, 9, 9));
        let text = Look {
            fg: Some(ink),
            bg: Some(paper),
            ..Look::default()
        };
        theme.set(Style::Text, text);

        // A color a role names is its own; one it does not is that of text.
        let muted = theme.look(Style::Muted);
        assert_eq!((muted.fg, muted.bg), (Some(Color::Index(8)), Some(paper)));
        // Selection takes the ink of text on its own dark ground, and does
        // not reverse the terminal's colors.
        let selection = theme.look(Style::Selection);
        assert_eq!(
            (selection.fg, selection.bg),
            (Some(ink), Some(Color::Index(8)))
        );
        assert!(!selection.reverse);

        // A look set is the whole look: the bold a heading had is gone.
        theme.set(Style::Heading, Look::fg(5));
        assert!(!theme.look(Style::Heading).bold);

        // Both emphases at once are the two laid together.
        theme.set(
            Style::Strong,
            Look {
                bold: true,
                ..Look::fg(2)
            },
        );
        let both = theme.look(Style::StrongEmphasis);
        assert_eq!(
            (both.fg, both.bold, both.italic),
            (Some(Color::Index(2)), true, true)
        );
    }
}
