//! Markdown in the transcript: the markers come out and their text takes a
//! style, so a copied reply reads as the model wrote it. Three things are
//! kept or added: a heading keeps its `#`s so its level shows, a link keeps
//! its URL after the text that names it, and that URL is set clickable where
//! the terminal takes OSC 8. A row is still one string, for the terminal to
//! wrap and re-wrap.
use super::line::{Line, Style};
use std::ops::Range;

/// Whether a code fence is open, carried from one line to the next. A fence
/// that never closes ends with the text block, not the session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Open(bool);

/// The line `text` becomes, or `None` when it shows nothing: a fence's own
/// line. `text` is escaped already, as `line::safe` leaves it, and `style` is
/// what the line is without any formatting.
pub fn line(text: &str, style: Style, open: &mut Open) -> Option<Line> {
    if text.starts_with("```") {
        open.0 = !open.0;
        return None;
    }
    let line = match open.0 {
        true => Line::raw(Style::Accent, text.to_owned()),
        false => match heading(text) {
            Some(heading) if headed(heading) => Line::raw(Style::Accent, heading.to_owned()),
            Some(_) => return None,
            None => spans(text, style),
        },
    };
    (!line.text().is_empty()).then_some(line)
}

/// The whole ATX heading, `#`s and all, so its level survives the styling and
/// a copy. `#tag` is text, not a heading.
fn heading(text: &str) -> Option<&str> {
    let hashes = text.bytes().take_while(|byte| *byte == b'#').count();
    let rest = text.get(hashes..)?;
    ((1..=6).contains(&hashes) && rest.starts_with(' ')).then_some(text)
}

/// Whether a heading says anything under its `#`s: `# ` alone shows nothing.
fn headed(text: &str) -> bool {
    !text.trim_matches(|ch| ch == '#' || ch == ' ').is_empty()
}

/// `text` as spans: its markers removed, its escapes resolved, the styles
/// those markers pick, and a link's URL after its text.
fn spans(text: &str, style: Style) -> Line {
    let chars: Vec<char> = text.chars().collect();
    let mut line = Line(Vec::new());
    inline(&chars, 0, chars.len(), style, &mut line);
    line
}

/// The spans `chars[from..to]` become, in `style` and the styles nested in
/// it. A marker with no closer on the line shows as it is, so a lone `*` is
/// safe, and so is a name like `snake_case`.
fn inline(chars: &[char], from: usize, to: usize, style: Style, line: &mut Line) {
    let mut plain = String::new();
    let mut at = from;
    while at < to {
        let ch = chars[at];
        // A backslash makes the punctuation after it text, and goes itself.
        if ch == '\\' {
            match chars.get(at + 1).filter(|next| next.is_ascii_punctuation()) {
                Some(next) => {
                    plain.push(*next);
                    at += 2;
                }
                None => {
                    plain.push(ch);
                    at += 1;
                }
            }
            continue;
        }
        // A code span's text is literal, in the accent color.
        if ch == '`' {
            let size = run(chars, at, '`', to);
            match code(chars, at, size, to) {
                Some((content, next)) => {
                    take(line, style, &mut plain);
                    push(line, Style::Accent, copied(chars, content));
                    at = next;
                }
                None => {
                    plain.push(ch);
                    at += 1;
                }
            }
            continue;
        }
        // Bold, italic, and the two together, nested and in any order.
        if ch == '*' || ch == '_' {
            let size = run(chars, at, ch, to);
            match quoted(chars, at, ch, size, to) {
                Some((content, next)) => {
                    take(line, style, &mut plain);
                    inline(
                        chars,
                        content.start,
                        content.end,
                        emphasis(style, size),
                        line,
                    );
                    at = next;
                }
                None => {
                    plain.push(ch);
                    at += 1;
                }
            }
            continue;
        }
        // `[text](url)` shows its text, then its URL, which is the link.
        if ch == '[' {
            if let Some((label, url, next)) = link(chars, at, to) {
                take(line, style, &mut plain);
                inline(chars, label.start, label.end, style, line);
                push(line, style, " (".into());
                push(line, Style::Link, copied(chars, url));
                push(line, style, ")".into());
                at = next;
                continue;
            }
        }
        // `<url>` is its own text and its own link.
        if ch == '<' {
            if let Some((url, next)) = autolink(chars, at, to) {
                take(line, style, &mut plain);
                push(line, Style::Link, copied(chars, url));
                at = next;
                continue;
            }
        }
        plain.push(ch);
        at += 1;
    }
    take(line, style, &mut plain);
}

/// How many `marker` characters the run at `at` holds, up to `to`.
fn run(chars: &[char], at: usize, marker: char, to: usize) -> usize {
    (at..to).take_while(|index| chars[*index] == marker).count()
}

/// The content the `size` backticks at `at` open, and where the line goes
/// after them. A run of exactly that many closes it; one space at each end of
/// the content goes, as CommonMark has it.
fn code(chars: &[char], at: usize, size: usize, to: usize) -> Option<(Range<usize>, usize)> {
    let start = at + size;
    let mut end = start;
    while end < to {
        if chars[end] == '`' {
            let found = run(chars, end, '`', to);
            if found == size {
                let (first, last) = (chars[start], chars[end - 1]);
                let content = start..end;
                let content = match end > start + 1 && first == ' ' && last == ' ' {
                    true => start + 1..end - 1,
                    false => content,
                };
                return (end > start).then_some((content, end + size));
            }
            end += found;
            continue;
        }
        end += 1;
    }
    None
}

/// The content `size` copies of `marker` at `at` open, and where the line goes
/// after its closer, when one closes on this line: an opener followed by text,
/// a closer with text before it, and no closer that a backslash makes text.
/// An underscore inside a word stays: `snake_case` is a name, not emphasis.
fn quoted(
    chars: &[char],
    at: usize,
    marker: char,
    size: usize,
    to: usize,
) -> Option<(Range<usize>, usize)> {
    let start = at + size;
    if start >= to || chars[start].is_whitespace() {
        return None;
    }
    if marker == '_' && at > 0 && chars[at - 1].is_alphanumeric() {
        return None;
    }
    let mut end = start + 1;
    while end + size <= to {
        let closes = chars[end..end + size].iter().all(|ch| *ch == marker)
            && !chars[end - 1].is_whitespace()
            && !escaped(chars, end)
            && (marker != '_' || !chars.get(end + size).is_some_and(|ch| ch.is_alphanumeric()));
        if closes {
            return Some((start..end, end + size));
        }
        end += 1;
    }
    None
}

/// Whether a backslash just before `at` makes the character there text. An
/// even number of them is text itself, and escapes nothing.
fn escaped(chars: &[char], at: usize) -> bool {
    let mut back = 0;
    while at > back && chars[at - back - 1] == '\\' {
        back += 1;
    }
    back % 2 == 1
}

/// The style `size` markers pick over `base`: one is italic, two bold, three
/// both, and a marker inside emphasis carries the one around it too.
fn emphasis(base: Style, size: usize) -> Style {
    let bold = size >= 2 || matches!(base, Style::Bold | Style::BoldItalic);
    let italic = size % 2 == 1 || matches!(base, Style::Italic | Style::BoldItalic);
    match (bold, italic) {
        (true, true) => Style::BoldItalic,
        (true, false) => Style::Bold,
        (false, true) => Style::Italic,
        (false, false) => base,
    }
}

/// The label and URL of the inline link `[label](url)` at `at`, and where the
/// line goes after it: a label with no bracket of its own, and a URL with no
/// space and no parenthesis in it.
fn link(chars: &[char], at: usize, to: usize) -> Option<(Range<usize>, Range<usize>, usize)> {
    let label_end = (at + 1..to).find(|end| matches!(chars[*end], '[' | ']'))?;
    if chars[label_end] != ']' || chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let (url_start, url_end) = (label_end + 2, {
        let end = (label_end + 2..to).find(|end| matches!(chars[*end], '(' | ')'))?;
        if chars[end] != ')' {
            return None;
        }
        end
    });
    let url = &chars[url_start..url_end];
    let usable = label_end > at + 1 && !url.is_empty() && !url.iter().any(|ch| ch.is_whitespace());
    usable.then(|| (at + 1..label_end, url_start..url_end, url_end + 1))
}

/// The URL of the autolink `<scheme:rest>` at `at`, and where the line goes
/// after it: a scheme of two to thirty-two letters, digits, `+`, `.` or `-`,
/// a colon, a rest with no space in it, and nothing else inside the brackets.
fn autolink(chars: &[char], at: usize, to: usize) -> Option<(Range<usize>, usize)> {
    let end = (at + 1..to).find(|end| matches!(chars[*end], '<' | '>'))?;
    if chars[end] != '>' {
        return None;
    }
    let inner = &chars[at + 1..end];
    let colon = inner.iter().position(|ch| *ch == ':')?;
    let scheme = &inner[..colon];
    let spelled = scheme.first().is_some_and(char::is_ascii_alphabetic)
        && scheme
            .iter()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'));
    let usable = (2..=32).contains(&colon)
        && spelled
        && inner.len() > colon + 1
        && !inner[colon + 1..].iter().any(|ch| ch.is_whitespace());
    usable.then(|| (at + 1..end, end + 1))
}

/// `chars` in `range` as a string.
fn copied(chars: &[char], range: Range<usize>) -> String {
    chars[range].iter().collect()
}

/// Add the plain text collected so far, if any.
fn take(line: &mut Line, style: Style, plain: &mut String) {
    if !plain.is_empty() {
        push(line, style, std::mem::take(plain));
    }
}

/// Add one span, onto the span before it when that one is styled the same:
/// bold inside bold is one span of bold.
fn push(line: &mut Line, style: Style, text: String) {
    match line.0.last_mut() {
        Some((last, held)) if *last == style => held.push_str(&text),
        _ => line.0.push((style, text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One line through the renderer, fence state and all.
    fn rendered(text: &str) -> Line {
        line(text, Style::Plain, &mut Open::default()).unwrap()
    }

    /// The spans of one line, as (style, text) pairs.
    fn spans(text: &str) -> Vec<(Style, String)> {
        rendered(text).0
    }

    #[test]
    fn markers_go_and_their_text_takes_the_style_they_pick() {
        assert_eq!(
            spans("a **bold** *italic* `code` end"),
            [
                (Style::Plain, "a ".into()),
                (Style::Bold, "bold".into()),
                (Style::Plain, " ".into()),
                (Style::Italic, "italic".into()),
                (Style::Plain, " ".into()),
                (Style::Accent, "code".into()),
                (Style::Plain, " end".into()),
            ]
        );
        assert_eq!(rendered("__bold__ _italic_").0.len(), 3);
    }

    #[test]
    fn emphasis_nests_and_bold_and_italic_combine() {
        assert_eq!(spans("***both***"), [(Style::BoldItalic, "both".into())]);
        assert_eq!(
            spans("**bold _italic_ inside**"),
            [
                (Style::Bold, "bold ".into()),
                (Style::BoldItalic, "italic".into()),
                (Style::Bold, " inside".into()),
            ]
        );
        assert_eq!(
            spans("_italic **bold** inside_"),
            [
                (Style::Italic, "italic ".into()),
                (Style::BoldItalic, "bold".into()),
                (Style::Italic, " inside".into()),
            ]
        );
        // The same marker twice over is still the style it names.
        assert_eq!(spans("**a __b__ c**"), [(Style::Bold, "a b c".into())]);
    }

    #[test]
    fn a_backslash_makes_punctuation_text() {
        assert_eq!(
            spans("\\*not italic\\*"),
            [(Style::Plain, "*not italic*".into())]
        );
        assert_eq!(spans("a \\\\ b"), [(Style::Plain, "a \\ b".into())]);
        assert_eq!(
            spans("\\`not code\\`"),
            [(Style::Plain, "`not code`".into())]
        );
        // A backslash before a letter is itself.
        assert_eq!(spans("\\d and \\n"), [(Style::Plain, "\\d and \\n".into())]);
        // An escaped closer does not close: the markers stay as they are.
        assert_eq!(rendered("*a\\* b").text(), "*a* b");
    }

    #[test]
    fn a_link_shows_its_text_then_its_url_and_marks_it_a_link() {
        assert_eq!(
            spans("[the spec](https://spec.commonmark.org)"),
            [
                (Style::Plain, "the spec (".into()),
                (Style::Link, "https://spec.commonmark.org".into()),
                (Style::Plain, ")".into()),
            ]
        );
        assert_eq!(
            spans("<https://commonmark.org>"),
            [(Style::Link, "https://commonmark.org".into())]
        );
        // A label keeps its own emphasis, and the row still reads as text.
        assert_eq!(
            spans("**[a](u)**"),
            [
                (Style::Bold, "a (".into()),
                (Style::Link, "u".into()),
                (Style::Bold, ")".into()),
            ]
        );
        for text in [
            "[no url]",
            "[no close](url",
            "[](url)",
            "[a] (url)",
            "[a](u v)",
            "<not a scheme>",
            "<>",
        ] {
            assert_eq!(rendered(text).text(), text, "{text}");
        }
        assert_eq!(rendered("[a](u)").text(), "a (u)");
    }

    #[test]
    fn a_heading_keeps_its_hashes_and_a_tag_is_text() {
        assert_eq!(spans("## Notes"), [(Style::Accent, "## Notes".into())]);
        assert_eq!(spans("#notes"), [(Style::Plain, "#notes".into())]);
        assert_eq!(
            spans("####### seven"),
            [(Style::Plain, "####### seven".into())]
        );
        // Nothing left to show: `line` says so, and no row appears.
        assert_eq!(line("# ", Style::Plain, &mut Open::default()), None);
    }

    #[test]
    fn code_spans_match_their_own_run_of_backticks() {
        assert_eq!(
            spans("``a `tick` inside``"),
            [(Style::Accent, "a `tick` inside".into())]
        );
        // One space at each end goes, so the padding for nested ticks reads
        // as the code does.
        assert_eq!(spans("`` spaced ``"), [(Style::Accent, "spaced".into())]);
        assert_eq!(spans("`a`"), [(Style::Accent, "a".into())]);
    }

    #[test]
    fn unmatched_and_intraword_markers_stay() {
        for text in [
            "2 * 3 * 4",
            "snake_case_name",
            "a `lone backtick",
            "**",
            "* a * b",
            "list * item",
            "a __ b __ c",
            "<https://a b>",
        ] {
            assert_eq!(rendered(text).text(), text, "{text}");
        }
    }

    #[test]
    fn a_fence_line_shows_nothing_and_its_content_is_accent() {
        let mut open = Open::default();
        assert_eq!(line("```rust", Style::Plain, &mut open), None);
        assert!(open.0);
        let code = line("let x = **raw**; `y`", Style::Plain, &mut open).unwrap();
        assert_eq!(code.0, [(Style::Accent, "let x = **raw**; `y`".into())]);
        assert_eq!(line("```", Style::Plain, &mut open), None);
        assert!(!open.0);
    }

    #[test]
    fn copy_is_the_source_without_the_markers_and_nothing_added() {
        let cases = [
            (
                "**a** and _b_ with `c` and 2 * 3",
                "a and b with c and 2 * 3",
            ),
            ("# Title", "# Title"),
            ("*one* __two__", "one two"),
            ("***both***", "both"),
            ("\\*star\\*", "*star*"),
            ("[spec](https://x)", "spec (https://x)"),
            ("plain", "plain"),
        ];
        for (source, copy) in cases {
            assert_eq!(rendered(source).text(), copy, "{source}");
        }
    }
}
