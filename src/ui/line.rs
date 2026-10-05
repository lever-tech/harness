//! Terminal lines: escaped text, clipped or wrapped to a width.
use super::width::{char_columns, columns};
use crate::text;

/// What a span is, which picks its color: the text to read, the user's own
/// words, what surrounds them, what needs attention, and the session's name,
/// which fills its own background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    Plain,
    Bold,
    Gray,
    Accent,
    Name,
}

/// One terminal line, already escaped, as styled spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line(pub Vec<(Style, String)>);
impl Line {
    pub fn new(style: Style, text: &str) -> Self {
        Self::raw(style, safe(text))
    }
    /// Text that is already escaped.
    pub fn raw(style: Style, text: String) -> Self {
        Self(vec![(style, text)])
    }
    /// Escaped parts, with a gray ` · ` between them.
    pub fn parts(parts: impl IntoIterator<Item = (Style, String)>) -> Self {
        let mut line = Self(Vec::new());
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                line.0.push((Style::Gray, " · ".into()));
            }
            line.0.push(part);
        }
        line
    }
    /// Add escaped text.
    pub fn and(mut self, style: Style, text: String) -> Self {
        self.0.push((style, text));
        self
    }
    pub fn text(&self) -> String {
        self.0.iter().map(|(_, text)| text.as_str()).collect()
    }
    /// The longest prefix that fits in `width` columns.
    pub fn clip(mut self, width: usize) -> Self {
        let mut left = width;
        for (_, text) in &mut self.0 {
            *text = clip(text, left);
            left -= columns(text);
        }
        self.0.retain(|(_, text)| !text.is_empty());
        self
    }
}

/// One terminal line: tabs as spaces, every control and bidi character escaped.
pub fn safe(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        shown(ch, &mut out);
    }
    out
}
fn shown(ch: char, out: &mut String) {
    match ch {
        '\t' => out.push_str("    "),
        ch => text::push(out, ch, &[]),
    }
}
/// The longest prefix that fits in `width` columns.
pub fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut columns = 0;
    for ch in text.chars() {
        columns += char_columns(ch);
        if columns > width {
            break;
        }
        out.push(ch);
    }
    out
}
/// Token counts: `850`, `1k`, `1.1k`, `12k`, `1200k`. One decimal below
/// 10k, none from there, and never a trailing `.0`. Never millions: a context
/// that big still moves in steps of 1k.
pub fn tokens(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let value = tokens as f64 / 1e3;
    if value < 9.95 {
        let text = format!("{value:.1}");
        format!("{}k", text.strip_suffix(".0").unwrap_or(&text))
    } else {
        format!("{value:.0}k")
    }
}
/// Dollars: in cents from a cent (`$0.12`, `$3.40`), else to three
/// significant digits (`$0.00583`, `$0.0004`), so a small cost keeps its size.
pub fn dollars(cost: f64) -> String {
    // From here, three digits round to a cent.
    if cost >= 0.009995 || cost <= 0.0 {
        return format!("${cost:.2}");
    }
    let decimals = (2 - cost.log10().floor() as i32) as usize;
    let text = format!("{cost:.decimals$}");
    format!("${}", text.trim_end_matches('0'))
}
/// The day a session began, `2026-10-04`, in the local time zone, the one
/// the user reads dates in; `?` for a session from before its record existed,
/// or a time too far out to hold a date.
pub fn date(ms: u64) -> String {
    let zero = || "?".into();
    let Some(seconds) = i64::try_from(ms / 1000).ok().filter(|s| *s >= 0) else {
        return zero();
    };
    // SAFETY: `localtime_r` writes the broken-down time it is given, and
    // reads no shared state; the value is copied out before it can change.
    let local = unsafe {
        let time = libc::time_t::from(seconds);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&raw const time, &mut tm).is_null() {
            return zero();
        }
        (tm.tm_year, tm.tm_mon, tm.tm_mday)
    };
    let (year, month, day) = (i64::from(local.0) + 1900, local.1 + 1, local.2);
    match year {
        -9999..=9999 => format!("{year:04}-{month:02}-{day:02}"),
        _ => zero(),
    }
}
/// `1 line`, `2 lines`.
pub fn plural(count: usize, word: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {word}{s}")
}

/// `text` after `prefix`, cut into rows of `width` columns at newlines and
/// wherever a row is full, and the cell of byte offset `at`. Only the first
/// row carries `prefix`; later rows start at the left edge.
pub fn layout(text: &str, prefix: &str, width: usize, at: usize) -> (Vec<String>, usize, usize) {
    let mut rows = vec![String::from(prefix)];
    let mut column = columns(prefix);
    let mut cursor = (0, column);
    let mut cell = String::new();
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            if index == at {
                cursor = (rows.len() - 1, column);
            }
            rows.push(String::new());
            column = 0;
            continue;
        }
        cell.clear();
        shown(ch, &mut cell);
        let cells = columns(&cell);
        if column + cells > width {
            rows.push(String::new());
            column = 0;
        }
        if index == at {
            cursor = (rows.len() - 1, column);
        }
        rows.last_mut().unwrap().push_str(&cell);
        column += cells;
    }
    if at == text.len() {
        cursor = (rows.len() - 1, column);
    }
    (rows, cursor.0, cursor.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_take_zero_one_or_two_columns() {
        // Marks and joiners take none; wide letters and emoji take two.
        assert_eq!(columns("ae\u{301}中😀\u{200d}\u{fe0f}"), 6);
        assert_eq!(columns("\0\x1b\u{85}"), 0);
        assert_eq!(char_columns('\u{1100}'), 2);
        assert_eq!(char_columns('\u{1160}'), 0);
        assert_eq!(char_columns('\u{10ffff}'), 1);
    }

    #[test]
    fn wrapped_and_new_rows_start_at_the_left() {
        let (rows, row, column) = layout("ab\ncd", "\u{203a} ", 4, 4);
        assert_eq!(rows, ["\u{203a} ab", "cd"]);
        assert_eq!((row, column), (1, 1));
        let (rows, ..) = layout("abcd", "\u{203a} ", 3, 2);
        assert_eq!(rows, ["\u{203a} a", "bcd"]);
    }

    #[test]
    fn lines_clip_across_spans() {
        let line = Line::raw(Style::Accent, "$ ".into()).and(Style::Plain, "ls -la".into());
        let clipped = line.clone().clip(4);
        assert_eq!(
            clipped.0,
            [(Style::Accent, "$ ".into()), (Style::Plain, "ls".into())]
        );
        assert_eq!(line.clone().clip(1).0, [(Style::Accent, "$".into())]);
        assert_eq!(line.clip(20).text(), "$ ls -la");
    }

    #[test]
    fn token_counts_round_into_one_unit() {
        let cases = [
            (850, "850"),
            (999, "999"),
            (1000, "1k"),
            (1049, "1k"),
            (1100, "1.1k"),
            (9_949, "9.9k"),
            (9_960, "10k"),
            (12_400, "12k"),
            (128_000, "128k"),
            (999_499, "999k"),
            (999_500, "1000k"),
            (1_234_567, "1235k"),
            (1_000_000_000, "1000000k"),
        ];
        for (count, text) in cases {
            assert_eq!(tokens(count), text, "{count}");
        }
        assert_eq!(plural(1, "line"), "1 line");
        assert_eq!(plural(0, "line"), "0 lines");
    }

    #[test]
    fn costs_show_cents_from_a_cent_and_three_digits_below() {
        let costs = [
            (0.0, "$0.00"),
            (0.0000123, "$0.0000123"),
            (0.0004, "$0.0004"),
            (0.0024, "$0.0024"),
            (0.005832, "$0.00583"),
            (0.009994, "$0.00999"),
            (0.009996, "$0.01"),
            (0.1234, "$0.12"),
            (0.1, "$0.10"),
            (12.346, "$12.35"),
        ];
        for (cost, text) in costs {
            assert_eq!(dollars(cost), text, "{cost}");
        }
    }
}
