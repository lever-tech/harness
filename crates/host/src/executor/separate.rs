//! Shell capture with an independently bounded diagnostic pipe.
use super::*;

/// Runs a shell with stdout as its value and stderr as a bounded diagnostic.
/// Excess diagnostics are drained, not a reason to terminate the process.
pub fn execute(
    call: (&ShellCall, Option<&File>),
    variables: &[(OsString, OsString)],
    sinks: (&mut dyn Write, &mut dyn Write, &mut bool),
    (limit, keep, diagnostic): (usize, usize, usize),
    flag: &Flag,
    clock: &Clock,
) -> Result<Run> {
    let (stdout, stderr, dropped) = sinks;
    shell_execute(
        call,
        variables,
        Streams::Separate(stderr, diagnostic, dropped),
        stdout,
        (limit, keep),
        flag,
        clock,
    )
}

impl Run {
    /// The bounded output view without a result headline, referring to this value or part.
    pub fn view(mut self, reference: &str) -> String {
        let (_, lossy, output) = self.display(None, reference);
        if lossy {
            format!(
                "not UTF-8: shown with U+FFFD; load {reference:?} for the exact bytes\n\n{output}"
            )
        } else {
            output
        }
    }

    /// The store summary for these exact captured bytes. When bare `load`
    /// would cut the output again, marks it large (how to slice via stdin is
    /// stated once in the tool description).
    pub fn stored(&self, name: &str) -> String {
        let count = |count: usize, word: &str| match count {
            1 => format!("1 {word}"),
            _ => format!("{count} {word}s"),
        };
        let (bytes, lines) = (count(self.total, "byte"), count(self.lines, "line"));
        let mut said = format!("stored as {name:?}: {bytes}, {lines}");

        if self.head.len() + self.tail.len() < self.total {
            said += " (large; bare load cuts)";
        }

        said
    }

    pub(super) fn display(
        &mut self,
        store: Option<&str>,
        reference: &str,
    ) -> (Option<String>, bool, String) {
        let saved = store.map(|name| self.stored(name));
        if saved.is_some() {
            (self.head, self.tail) = (Vec::new(), Vec::new());
        }
        let mut gap = String::new();
        if saved.is_none() && self.head.len() + self.tail.len() < self.total {
            // Cut at line ends if one is near, else between characters.
            let near = self.head.len().saturating_sub(CUT_SEARCH);
            let end = match self.head[near..].iter().rposition(|&b| b == b'\n') {
                Some(at) => near + at + 1,
                None => whole_chars(&self.head),
            };
            self.head.truncate(end);
            let near = self.tail.len().min(CUT_SEARCH);
            let start = match self.tail[..near].iter().position(|&b| b == b'\n') {
                Some(at) => at + 1,
                None => self
                    .tail
                    .iter()
                    .take(3)
                    .take_while(|&&b| b & 0xc0 == 0x80)
                    .count(),
            };
            self.tail.drain(..start);
            let newlines = |bytes: &[u8]| bytes.iter().filter(|&&b| b == b'\n').count();
            let lines = self.lines - newlines(&self.head) - newlines(&self.tail);
            let bytes = self.total - self.head.len() - self.tail.len();
            let omitted = match lines {
                0 => format!("{bytes} bytes"),
                1 => "1 line".into(),
                _ => format!("{lines} lines"),
            };
            let newline = if self.head.ends_with(b"\n") || self.head.is_empty() {
                ""
            } else {
                "\n"
            };
            // Past the limit, only its first bytes were stored.
            let stored = match (&self.end, self.total % (1 << 20)) {
                (End::Limit { .. }, 0) => format!("first {} MiB", self.total >> 20),
                (End::Limit { .. }, _) => format!("first {} bytes", self.total),
                _ => "full output".into(),
            };

            gap = format!("{newline}[{omitted} omitted; {stored} in \"{reference}\"]\n");
        }
        // Output that fits is decoded whole: the split between head and tail
        // may fall inside a character.
        let (head, tail) = if gap.is_empty() {
            (
                [
                    std::mem::take(&mut self.head),
                    std::mem::take(&mut self.tail),
                ]
                .concat(),
                Vec::new(),
            )
        } else {
            (
                std::mem::take(&mut self.head),
                std::mem::take(&mut self.tail),
            )
        };
        let (head, tail) = (
            String::from_utf8_lossy(&head),
            String::from_utf8_lossy(&tail),
        );
        let lossy = matches!(head, Cow::Owned(_)) || matches!(tail, Cow::Owned(_));
        (saved, lossy, (head + gap.as_str() + tail).into_owned())
    }
}
