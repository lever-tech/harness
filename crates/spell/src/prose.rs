//! The words of a draft that are prose.
use std::ops::Range;

/// The words worth checking of each line of `text` that `within` reaches,
/// whole words at its two ends. A fenced block has none.
pub(crate) fn lines(text: &str, within: Range<usize>) -> Vec<Vec<Range<usize>>> {
    let mut found = Vec::new();
    let mut at = 0;
    // The mark that opened the block the line is in, which closes it too.
    let mut fence: Option<&str> = None;

    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();

        if start >= within.end {
            break;
        }

        let head = line.trim_start();
        let mark = ["```", "~~~"]
            .into_iter()
            .find(|mark| head.starts_with(mark));

        match (fence, mark) {
            (None, Some(mark)) => fence = Some(mark),
            (Some(open), Some(mark)) if open == mark => fence = None,
            (None, None) if at > within.start => {
                let from = within.start.saturating_sub(start);
                let to = within.end - start;

                found.push(words(line, from..to, start));
            }
            _ => {}
        }
    }

    found
}

/// The words worth checking of a line that begins at `start` of its text.
fn words(line: &str, within: Range<usize>, start: usize) -> Vec<Range<usize>> {
    let code = code(line);
    let mut code = code.iter().peekable();
    let mut found = Vec::new();
    let mut at = 0;

    for chunk in line.split_inclusive(char::is_whitespace) {
        let from = at;
        at += chunk.len();

        if from >= within.end {
            break;
        }
        while code.next_if(|span| span.end <= from).is_some() {}

        let quoted = code.peek().is_some_and(|span| span.start < at);
        let chunk = chunk.trim_end();

        if at > within.start && !quoted && prose(chunk) {
            split(chunk, start + from, &mut found);
        }
    }

    found
}

/// The spans of `line` between backticks: as many close one as opened it.
fn code(line: &str) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();

    for (at, _) in line.match_indices('`') {
        match runs.last_mut() {
            Some(run) if run.end == at => run.end += 1,
            _ => runs.push(at..at + 1),
        }
    }

    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut open: Option<Range<usize>> = None;

    for run in runs {
        match &open {
            None => open = Some(run),
            Some(begin) if begin.len() == run.len() => {
                spans.push(begin.start..run.end);
                open = None;
            }
            Some(_) => {}
        }
    }

    spans
}

/// Whether `chunk`, what stands between two spaces, is words: not a path, an
/// address, a mention, a flag, a name of a file or a piece of code.
fn prose(chunk: &str) -> bool {
    const CODE: &[char] = &[
        '/', '\\', '@', '_', '=', '<', '>', '{', '}', '$', '~', '|', '&', '%', '`', '^', '+',
    ];

    let odd = chunk.contains(CODE) || chunk.contains(|ch: char| ch.is_numeric());
    let call = chunk.contains("()") || chunk.contains("!(") || chunk.contains("](");
    let flag = chunk
        .strip_prefix(['-', '#', '.', ':'])
        .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_alphabetic() || ch == '-'));

    // A name with a dot or a colon in it, such as a file's or a module's.
    let mut before = None;
    let mut joined = false;
    let mut characters = chunk.chars().peekable();

    while let Some(ch) = characters.next() {
        let inside = before.is_some_and(char::is_alphanumeric)
            && characters
                .peek()
                .is_some_and(|next| next.is_alphanumeric() || *next == ':');

        joined |= matches!(ch, '.' | ':') && inside;
        before = Some(ch);
    }

    !(odd || call || flag || joined)
}

/// The words of `chunk`, which begins at `start` of the text: two letters or
/// more, an apostrophe inside at most, and no capital past the first letter,
/// which a name made of words or of initials has.
fn split(chunk: &str, start: usize, found: &mut Vec<Range<usize>>) {
    let part =
        |ch: char| ch.is_alphabetic() || matches!(ch, '\'' | '\u{2019}' | '\u{300}'..='\u{36f}');
    let mut at = 0;

    for piece in chunk.split_inclusive(|ch: char| !part(ch)) {
        let from = at;
        at += piece.len();

        let piece = piece.trim_end_matches(|ch: char| !part(ch));
        let quotes = |ch: char| matches!(ch, '\'' | '\u{2019}');
        let word = piece.trim_start_matches(quotes);
        let from = from + (piece.len() - word.len());
        let word = word.trim_end_matches(quotes);

        let letters = word.chars().filter(|ch| ch.is_alphabetic()).count();
        let named = word.chars().skip(1).any(char::is_uppercase);

        if letters >= 2 && !named {
            found.push(start + from..start + from + word.len());
        }
    }
}
