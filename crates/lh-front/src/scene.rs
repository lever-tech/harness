//! One frame at a size, independent of the terminal or the DOM that paints it.
//! Rows carry semantic styles and spans; they carry no colors.
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// The ABI schema this frame encodes. Bump it for any layout or value change.
pub const SCHEMA: u32 = 1;

/// A frame's fixed size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u16,
    pub height: u16,
}

/// What a span means; the renderer picks the color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Style {
    #[default]
    Plain = 0,
    User = 1,
    Secondary = 2,
    Accent = 3,
    Name = 4,
    Bold = 5,
    Italic = 6,
    BoldItalic = 7,
    Link = 8,
    Code = 9,
    /// The secondary color behind the foreground's text: a badge.
    Badge = 10,
}

/// What a row belongs to. Stable on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Block {
    #[default]
    None = 0,
    Banner = 1,
    User = 2,
    Reply = 3,
    Call = 4,
    Output = 5,
    Note = 6,
    Input = 7,
    Status = 8,
}

/// A background the row fills to the frame width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Fill {
    #[default]
    None = 0,
    User = 1,
    Badge = 2,
}

/// Row flags. The meanings are fixed by the ABI schema.
pub mod flags {
    /// The row is pinned and is the transcript's row `key`.
    pub const STICKY: u8 = 1 << 0;
    /// The row holds the input cursor.
    pub const INPUT: u8 = 1 << 1;
    /// The row is part of a drag selection.
    pub const SELECTED: u8 = 1 << 2;
    /// The row continues the previous row's wrapped line.
    pub const WRAPPED: u8 = 1 << 3;
}

/// A clickable span of one row: from `start`, before `end`, in columns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit<'a> {
    pub kind: HitKind,
    pub start: u32,
    pub end: u32,
    #[serde(borrow)]
    pub value: Cow<'a, str>,
}

/// What a click on a hit does. Stable on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum HitKind {
    #[default]
    None = 0,
    Latest = 1,
    Session = 2,
    AnswerYes = 3,
    AnswerNo = 4,
    JumpStart = 5,
    JumpEnd = 6,
    Cancel = 7,
    Pick = 8,
    /// A running child's row: the session of `value`.
    Child = 9,
}

/// Styled text. `text` is already safe to print.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span<'a> {
    pub style: Style,
    #[serde(borrow)]
    pub text: Cow<'a, str>,
}

/// One frame row: stable key, block, fill, flags, spans, and clickable spans.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row<'a> {
    pub key: u32,
    pub block: Block,
    pub fill: Fill,
    pub flags: u8,
    #[serde(borrow)]
    pub spans: Vec<Span<'a>>,
    #[serde(borrow)]
    pub hits: Vec<Hit<'a>>,
}
impl Row<'_> {
    pub fn text(&self) -> String {
        (self.spans.iter()).map(|span| span.text.as_ref()).collect()
    }
}

/// The cell the input caret occupies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub row: u16,
    pub column: u16,
}

/// A frame at one size. The host drops it before the next update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scene<'a> {
    pub size: Size,
    #[serde(borrow)]
    pub rows: Vec<Row<'a>>,
    pub cursor: Option<Cursor>,
}

/// The fixture both the native and WebAssembly paths must render: wide text,
/// every style family, a filled user row, a badge, a link, hits, and a cursor.
pub fn fixture(size: Size) -> Scene<'static> {
    let width = usize::from(size.width.max(1));
    let height = usize::from(size.height.max(1));
    let mut rows = vec![
        Row {
            key: 1,
            block: Block::Banner,
            fill: Fill::None,
            flags: 0,
            spans: vec![
                Span {
                    style: Style::Name,
                    text: " lh ".into(),
                },
                Span {
                    style: Style::Secondary,
                    text: " · fixture".into(),
                },
            ],
            hits: vec![],
        },
        blank(2),
        Row {
            key: 3,
            block: Block::User,
            fill: Fill::User,
            flags: 0,
            spans: vec![Span {
                style: Style::User,
                text: "hello 世界".into(),
            }],
            hits: vec![],
        },
        Row {
            key: 4,
            block: Block::Reply,
            fill: Fill::None,
            flags: 0,
            spans: vec![
                Span {
                    style: Style::Plain,
                    text: "it ".into(),
                },
                Span {
                    style: Style::Bold,
                    text: "works".into(),
                },
                Span {
                    style: Style::Plain,
                    text: " · ".into(),
                },
                Span {
                    style: Style::Italic,
                    text: "now".into(),
                },
            ],
            hits: vec![],
        },
        Row {
            key: 5,
            block: Block::Output,
            fill: Fill::None,
            flags: 0,
            spans: vec![
                Span {
                    style: Style::Accent,
                    text: "$ ".into(),
                },
                Span {
                    style: Style::Plain,
                    text: "printf ok".into(),
                },
            ],
            hits: vec![Hit {
                kind: HitKind::Session,
                start: 0,
                end: 1,
                value: "fixture".into(),
            }],
        },
        Row {
            key: 6,
            block: Block::Note,
            fill: Fill::None,
            flags: flags::WRAPPED,
            spans: vec![Span {
                style: Style::Secondary,
                text: "wide 字 and RGB 色".into(),
            }],
            hits: vec![],
        },
        Row {
            key: 7,
            block: Block::Input,
            fill: Fill::None,
            flags: flags::INPUT,
            spans: vec![
                Span {
                    style: Style::Accent,
                    text: "› ".into(),
                },
                Span {
                    style: Style::Plain,
                    text: "ready".into(),
                },
            ],
            hits: vec![],
        },
        Row {
            key: 8,
            block: Block::Status,
            fill: Fill::None,
            flags: 0,
            spans: vec![Span {
                style: Style::Secondary,
                text: "idle · 1.2k".into(),
            }],
            hits: vec![],
        },
    ];
    rows.truncate(height);
    while rows.len() < height {
        rows.push(blank(rows.len() as u32 + 1));
    }
    for row in &mut rows {
        let mut used = 0;
        for span in &mut row.spans {
            let clipped = crate::line::clip(&span.text, width.saturating_sub(used));
            used += crate::width::columns(&clipped);
            span.text = Cow::Owned(clipped);
        }
        row.spans.retain(|span| !span.text.is_empty());
    }
    let cursor = (height > 7).then_some(Cursor { row: 6, column: 2 });
    Scene {
        size: Size {
            width: size.width.max(1),
            height: size.height.max(1),
        },
        rows,
        cursor,
    }
}

fn blank(key: u32) -> Row<'static> {
    Row {
        key,
        block: Block::None,
        fill: Fill::None,
        flags: 0,
        spans: vec![],
        hits: vec![],
    }
}

/// The frame's text, one row a line, as a test or a diff reads it. Padding is
/// not projected: the renderer fills the frame's width, the scene does not.
pub fn scene_to_text(scene: &Scene<'_>) -> String {
    let mut out = String::new();
    for row in &scene.rows {
        for span in &row.spans {
            out.push_str(&span.text);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_is_a_fixed_monospace_frame() {
        let scene = fixture(Size {
            width: 40,
            height: 10,
        });
        assert_eq!(scene.rows.len(), 10);
        assert_eq!(scene.rows[2].fill, Fill::User);
        assert_eq!(scene.rows[1].block, Block::None);
        assert_eq!(scene.cursor, Some(Cursor { row: 6, column: 2 }));
        assert!(scene_to_text(&scene).contains("hello 世界"));
        assert!(!scene.rows[2].text().is_empty());
    }

    #[test]
    fn a_narrow_frame_clips_wide_text() {
        let scene = fixture(Size {
            width: 8,
            height: 8,
        });
        assert!(crate::width::columns(&scene.rows[2].text()) <= 8);
        assert!(scene.rows[6].hits.is_empty() || scene.rows[6].hits[0].end <= 1);
    }
}
