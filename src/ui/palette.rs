//! The colors the terminal draws: the config's, as this terminal shows them.
//! NO_COLOR makes all of them the terminal's own. Without truecolor, each
//! `#rrggbb` becomes its nearest 256-color entry.
use crate::config::{Color, Colors};
use std::ffi::OsStr;

/// What the environment asks of colors, read once when the UI starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Env {
    /// NO_COLOR is set and not empty.
    no_color: bool,
    /// COLORTERM is `truecolor` or `24bit`.
    truecolor: bool,
}
impl Env {
    /// The values of NO_COLOR and COLORTERM, each if set.
    pub fn new(no_color: Option<&OsStr>, colorterm: Option<&OsStr>) -> Self {
        Self {
            no_color: no_color.is_some_and(|value| !value.is_empty()),
            truecolor: colorterm.is_some_and(|value| value == "truecolor" || value == "24bit"),
        }
    }
    pub fn from_env() -> Self {
        Self::new(
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var_os("COLORTERM").as_deref(),
        )
    }
    /// `colors` as the terminal draws them.
    pub fn colors(self, colors: Colors) -> Colors {
        if self.no_color {
            let none = Color::Default;
            return Colors {
                background: none,
                foreground: none,
                secondary: none,
                accent: none,
            };
        }
        let map = |color| match color {
            Color::Rgb(r, g, b) if !self.truecolor => Color::Index(nearest([r, g, b])),
            color => color,
        };
        Colors {
            background: map(colors.background),
            foreground: map(colors.foreground),
            secondary: map(colors.secondary),
            accent: map(colors.accent),
        }
    }
}

/// The palette entry nearest `rgb` by squared distance, of 16–255: the
/// 6x6x6 cube and the grayscale ramp. Entries 0–15 follow the terminal's
/// theme, so they are never chosen. Ties go to the lower index.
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

/// The RGB value of palette entry `index`, 16–255.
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
    fn all(color: Color) -> Colors {
        Colors {
            background: color,
            foreground: color,
            secondary: color,
            accent: color,
        }
    }

    #[test]
    fn without_truecolor_each_hex_color_is_its_nearest_palette_entry() {
        let colors = env(None, None).colors(Colors {
            background: rgb(0xff0000),
            foreground: rgb(0x000000),
            secondary: rgb(0x808080),
            accent: rgb(0xffffff),
        });
        assert_eq!(colors.background, Color::Index(196));
        assert_eq!(colors.foreground, Color::Index(16));
        // 128 is on the ramp (244); the cube's nearest gray, 135, is farther.
        assert_eq!(colors.secondary, Color::Index(244));
        assert_eq!(colors.accent, Color::Index(231));
    }

    #[test]
    fn every_palette_entry_maps_to_itself() {
        for index in 16..=255 {
            let [r, g, b] = entry(index).map(|channel| channel as u8);
            let mapped = env(None, None).colors(all(Color::Rgb(r, g, b)));
            assert_eq!(mapped.accent, Color::Index(index), "{index}");
        }
    }

    #[test]
    fn truecolor_keeps_hex_colors_only_for_colorterm_truecolor_or_24bit() {
        let hex = all(Color::Rgb(10, 11, 12));
        for colorterm in [Some("truecolor"), Some("24bit")] {
            assert_eq!(env(None, colorterm).colors(hex), hex, "{colorterm:?}");
        }
        // Nearest to (10, 11, 12) is the ramp's 8 (232), not the cube's black.
        for colorterm in [None, Some(""), Some("TrueColor"), Some("256color")] {
            assert_eq!(
                env(None, colorterm).colors(hex),
                all(Color::Index(232)),
                "{colorterm:?}"
            );
        }
    }

    #[test]
    fn named_colors_pass_through_whatever_the_environment() {
        let colors = Colors {
            background: Color::Default,
            foreground: Color::Index(7),
            secondary: Color::Index(8),
            accent: Color::Index(3),
        };
        assert_eq!(env(None, None).colors(colors), colors);
        assert_eq!(
            env(Some("1"), Some("24bit")).colors(colors),
            all(Color::Default)
        );
    }

    #[test]
    fn no_color_makes_all_four_colors_the_terminals_own() {
        let colors = Colors {
            background: rgb(0x000000),
            foreground: Color::Index(7),
            secondary: Color::Index(8),
            accent: Color::Index(3),
        };
        assert_eq!(env(Some("1"), None).colors(colors), all(Color::Default));
        assert_eq!(
            env(Some("anything"), Some("truecolor")).colors(colors),
            all(Color::Default)
        );
        // Set but empty does not count, so the colors stay; without
        // truecolor, the black background maps to the palette's 16.
        let mapped = Colors {
            background: Color::Index(16),
            ..colors
        };
        assert_eq!(env(Some(""), None).colors(colors), mapped);
    }
}
