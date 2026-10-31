//! Roff, the format `man` reads: what `lh --man` prints, and what an install
//! writes as `lh.1`.
//!
//! A page is escapes and macros. Text that came from a doc comment must not be
//! read as markup, so `text` escapes what would be: the backslash, the hyphen
//! (a minus sign in a page, and a place a line may break), and a leading dot or
//! apostrophe (which starts a control line). The manual is written in markdown,
//! so `prose` turns that same text into the macros a page needs: a heading, a
//! paragraph, a bullet, an example, rather than a second copy of the words.

/// `input` as the page reads it, guarded against a leading control line.
pub fn text(input: &str) -> String {
    guarded(escaped(input))
}

/// `input` as an example reads it: escaped, but its hyphens stay hyphens, and
/// nothing a reader copies changes.
pub fn verbatim(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    for character in input.chars() {
        match character {
            '\\' => out.push_str("\\e"),
            _ => out.push(character),
        }
    }
    if out.starts_with(['.', '\'']) {
        out.insert_str(0, "\\&");
    }
    out
}

/// A name, in the font a page sets names in.
pub fn code(input: &str) -> String {
    format!("\\fB{}\\fP", text(input))
}

/// One run of markdown as the page prints it: a code span and emphasis in the
/// name font, a link as its own text, everything else escaped.
pub fn inline(markdown: &str) -> String {
    let mut out = String::new();
    let mut rest = markdown;
    while let Some(character) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix('`')
            && let Some((body, tail)) = after.split_once('`')
        {
            out += &code(body);
            rest = tail;
            continue;
        }
        if let Some(after) = rest.strip_prefix("**")
            && let Some((body, tail)) = after.split_once("**")
        {
            out += &format!("\\fB{}\\fP", inline(body));
            rest = tail;
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some((label, target)) = after.split_once("](")
            && let Some((_, tail)) = target.split_once(')')
        {
            out += &inline(label);
            rest = tail;
            continue;
        }
        push_escaped(&mut out, character);
        rest = &rest[character.len_utf8()..];
    }
    guarded(out)
}

/// The manual as a page: its headings, paragraphs, bullets, and examples, in
/// the order it writes them.
pub fn prose(markdown: &str) -> String {
    let lines: Vec<&str> = (markdown.lines()).map(str::trim_end).collect();
    let mut out = String::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if line.trim().is_empty() {
            at += 1;
        } else if line.starts_with("```") {
            out += ".sp\n.EX\n";
            at += 1;
            while at < lines.len() && !lines[at].starts_with("```") {
                out += &verbatim(lines[at]);
                out.push('\n');
                at += 1;
            }
            out += ".EE\n";
            at += 1;
        } else if let Some(title) = line.strip_prefix("## ") {
            out += &format!(".SH \"{}\"\n", title.to_uppercase());
            at += 1;
        } else if let Some(title) = line.strip_prefix("# ") {
            out += &format!(".SH \"{}\"\n", title.to_uppercase());
            at += 1;
        } else if let Some(title) = line.strip_prefix("### ") {
            out += &format!(".SS \"{}\"\n", inline(title));
            at += 1;
        } else if let Some(item) = line.strip_prefix("- ") {
            let (body, next) = run(&lines, at, item);
            out += &format!(".IP \\[bu] 2\n{}\n", inline(&body));
            at = next;
        } else {
            let (body, next) = run(&lines, at, line);
            out += &format!(".PP\n{}\n", inline(&body));
            at = next;
        }
    }
    out
}

/// The text that starts at `lines[at]` with `first` and continues until a blank
/// line or a block of another kind, and the line after it.
fn run(lines: &[&str], at: usize, first: &str) -> (String, usize) {
    let mut body = first.trim().to_owned();
    let mut next = at + 1;
    while next < lines.len() && !lines[next].trim().is_empty() && !opens(lines[next]) {
        body.push(' ');
        body += lines[next].trim();
        next += 1;
    }
    (body, next)
}

/// Whether `line` opens a block of its own rather than continuing one.
fn opens(line: &str) -> bool {
    ["# ", "## ", "### ", "- ", "```", "| "]
        .iter()
        .any(|start| line.starts_with(start))
}

fn escaped(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for character in input.chars() {
        push_escaped(&mut out, character);
    }
    out
}

fn push_escaped(out: &mut String, character: char) {
    match character {
        '\\' => out.push_str("\\e"),
        '-' => out.push_str("\\-"),
        _ => out.push(character),
    }
}

/// `body` with `\&` before a leading dot or apostrophe, which would otherwise
/// start a control line.
fn guarded(mut body: String) -> String {
    if body.starts_with(['.', '\'']) {
        body.insert_str(0, "\\&");
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_escapes_what_a_page_would_read_as_markup() {
        assert_eq!(text("a\\b"), "a\\eb");
        assert_eq!(text("--profile"), "\\-\\-profile");
        assert_eq!(text(format!("{}.", "x").as_str()), "x.");
    }

    #[test]
    fn a_line_that_starts_with_a_dot_or_an_apostrophe_is_guarded() {
        assert_eq!(text(".hidden"), "\\&.hidden");
        assert_eq!(text("'quoted'"), "\\&'quoted'");
        assert_eq!(verbatim(".hidden"), "\\&.hidden");
        // A guard only ever leads: the rest of the line is plain text.
        assert_eq!(text("a.b"), "a.b");
    }

    #[test]
    fn an_example_keeps_its_hyphens_and_loses_only_a_backslash() {
        assert_eq!(verbatim("cost: *claude"), "cost: *claude");
        assert_eq!(verbatim("a\\b -c"), "a\\eb -c");
    }

    #[test]
    fn inline_turns_code_emphasis_and_links_into_the_print() {
        assert_eq!(inline("`keys`, whose"), "\\fBkeys\\fP, whose");
        assert_eq!(inline("say **both** now"), "say \\fBboth\\fP now");
        assert_eq!(inline("a [cost block](#cost)"), "a cost block");
        assert_eq!(inline("plain - text"), "plain \\- text");
        // Whatever the text, a leading control line cannot start one.
        assert_eq!(inline(".x"), "\\&.x");
    }

    #[test]
    fn prose_gives_each_shape_of_the_manual_its_own_macros() {
        let markdown = "# Title\n\nA paragraph\nthat continues.\n\n## Section\n\n- one\n  item\n\n```text\nlh --help\n```\n";
        assert_eq!(
            prose(markdown),
            ".SH \"TITLE\"\n.PP\nA paragraph that continues.\n.SH \"SECTION\"\n.IP \\[bu] 2\none item\n.sp\n.EX\nlh --help\n.EE\n"
        );
    }

    #[test]
    fn a_paragraph_stops_at_the_next_kind_of_block() {
        let markdown = "one\n## Two\nthree\n";
        assert_eq!(prose(markdown), ".PP\none\n.SH \"TWO\"\n.PP\nthree\n");
    }
}
