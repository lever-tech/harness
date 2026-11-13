//! The colours a configuration gives the terminal UI: each one the
//! terminal's own, a palette index, or RGB, and the accent pool a session
//! picks its colour from.
use serde::{
    Deserialize, Serialize,
    de::{self, Unexpected, Visitor},
};

/// A terminal color: `"default"`, the terminal's own; a palette index 0–255,
/// which follows the terminal's theme; or `"#rrggbb"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Color {
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}
impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_any(Color::Default)
    }
}
/// Written as the file spells it, so a written colour reads back the same.
impl Serialize for Color {
    fn serialize<S: serde::Serializer>(&self, encoder: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Default => encoder.serialize_str("default"),
            Self::Index(index) => encoder.serialize_u8(*index),
            Self::Rgb(..) => encoder.serialize_str(&self.hex().unwrap_or_default()),
        }
    }
}
impl Color {
    /// The colour as `#rrggbb`, when it is RGB: what a page can draw, since
    /// the rest belong to the terminal.
    pub(crate) fn hex(self) -> Option<String> {
        match self {
            Self::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
            _ => None,
        }
    }
}
impl Visitor<'_> for Color {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("\"default\", a palette index 0..=255, or \"#rrggbb\"")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> std::result::Result<Self, E> {
        let index = u8::try_from(n).map_err(|_| E::invalid_value(Unexpected::Unsigned(n), &self));
        index.map(Self::Index)
    }
    fn visit_str<E: de::Error>(self, text: &str) -> std::result::Result<Self, E> {
        let hex = (text.strip_prefix('#'))
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        match (text, hex) {
            ("default", _) => Ok(Self::Default),
            (_, Some(hex)) => {
                let byte = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
                Ok(Self::Rgb(byte(0), byte(2), byte(4)))
            }
            _ => Err(E::invalid_value(Unexpected::Str(text), &self)),
        }
    }
}

/// The UI's only colors. By default it uses the terminal's own background and
/// text colors, palette 8 for secondary, and one of the six bright entries of
/// the reader's own theme for accent.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Colors {
    pub(crate) background: Color,
    /// Replies, prompts, and commands.
    pub(crate) foreground: Color,
    /// Everything around them: output, notes, status.
    pub(crate) secondary: Color,
    /// Markers, and whatever needs attention.
    pub(crate) accent: Accent,
}
impl Default for Colors {
    fn default() -> Self {
        Self {
            background: Color::Default,
            foreground: Color::Default,
            secondary: Color::Index(8),
            accent: Accent(ACCENTS.to_vec()),
        }
    }
}

/// The default accent pool: the bright entries of the reader's own theme,
/// which a theme keeps apart, never the dim ones it may show as grey.
pub(crate) const ACCENTS: [Color; 6] = [
    Color::Index(9),
    Color::Index(10),
    Color::Index(11),
    Color::Index(12),
    Color::Index(13),
    Color::Index(14),
];

/// A session's accent: one color, or a pool of them, from which the session's
/// id picks one, so a session wears the same color in every view and every
/// run, and two sessions side by side read as two.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Accent(Vec<Color>);
impl Accent {
    /// The colors a session may pick from, as the file wrote them.
    pub(crate) fn pool(&self) -> &[Color] {
        &self.0
    }
    /// The color `seed` picks: a stable hash of its bytes, so the choice
    /// outlives the process and the view.
    pub(crate) fn pick(&self, seed: &str) -> Color {
        // FNV-1a: a hash a pool of a few colors needs, and one that does not
        // change between builds or runs.
        let hash = (seed.as_bytes())
            .iter()
            .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        match self.0.len() {
            0 => Color::Default,
            len => self.0[(hash % len as u64) as usize],
        }
    }
}
impl From<Color> for Accent {
    fn from(color: Color) -> Self {
        Self(vec![color])
    }
}
impl<'de> Deserialize<'de> for Accent {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany {
            One(Color),
            Many(Vec<Color>),
        }
        Ok(match OneOrMany::deserialize(decoder)? {
            OneOrMany::One(color) => color.into(),
            OneOrMany::Many(colors) => Accent(colors),
        })
    }
}
