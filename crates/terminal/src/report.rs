//! What is said to the terminal beside the screen: rings, and the Program
//! Status Protocol (OSC 7501), by which a terminal that shows many programs
//! knows which of them works, and which waits for the person.
use lh_core::base64;
use lh_front::notify::{How, Record, Ring, State};
use std::collections::BTreeMap;

/// The most characters of a text of ours.
const TEXT: usize = 200;
/// The most bytes of a record's title.
const TITLE: usize = 192;
/// The most levels of a record's id, and bytes of one and of all.
const LEVELS: usize = 8;
const LEVEL: usize = 32;
const ID: usize = 128;

/// `text` within [`TEXT`] characters, with nothing in it a terminal obeys or
/// that turns the reading around where it is shown.
pub(crate) fn plain(text: &str) -> String {
    let turns = |ch| matches!(ch, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');

    text.chars()
        .filter(|ch| !ch.is_control() && !turns(*ch))
        .take(TEXT)
        .collect()
}

/// The bytes that ring. Inside tmux, which keeps the notification to itself,
/// it is handed through to the terminal outside; the bell is tmux's to hear.
pub(crate) fn ring(ring: &Ring, how: &[How], tmux: bool) -> String {
    let mut out = String::new();

    if how.contains(&How::Bell) {
        out.push('\x07');
    }
    if how.contains(&How::Desktop) {
        let mut text = plain(&format!("{}: {}", ring.title, ring.body));

        // `9;4;…` is a progress bar and `9;1;…` other commands of ConEmu's: a
        // text is never read as one.
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && text.as_bytes().get(digits) == Some(&b';') {
            text.insert(0, ' ');
        }

        out.push_str(&if tmux {
            format!("\x1bPtmux;\x1b\x1b]9;{text}\x07\x1b\\")
        } else {
            format!("\x1b]9;{text}\x1b\\")
        });
    }

    out
}

/// What the terminal was told: each record's report, by its id, with nothing
/// for the program itself.
#[derive(Default)]
pub(crate) struct Reported(BTreeMap<String, String>);

impl Reported {
    /// The reports that make what the terminal knows into `records`.
    pub(crate) fn change(&mut self, records: &[Record]) -> String {
        let now: BTreeMap<String, String> = records
            .iter()
            .map(|record| (record.id.as_deref().map_or(String::new(), id), body(record)))
            .collect();
        let gone: Vec<String> = self
            .0
            .keys()
            .filter(|id| !now.contains_key(*id))
            .cloned()
            .collect();
        let mut out = String::new();

        for id in gone {
            // Clearing a record clears those beneath it: they are said again.
            let beneath = format!("{id}/");

            if self.0.remove(&id).is_some() {
                self.0.retain(|other, _| !other.starts_with(&beneath));
                out.push_str(&format!("\x1b]7501;state=clear:id={id}\x1b\\"));
            }
        }

        for (id, body) in &now {
            if self.0.get(id) != Some(body) {
                let id = match id.as_str() {
                    "" => String::new(),
                    id => format!(":id={id}"),
                };

                out.push_str(&format!("\x1b]7501;{body}{id}\x1b\\"));
            }
        }
        self.0 = now;

        out
    }

    /// The report that leaves nothing of what was told.
    pub(crate) fn clear(self) -> String {
        match self.0.is_empty() {
            true => String::new(),
            false => "\x1b]7501;state=clear\x1b\\".into(),
        }
    }
}

/// `path` as an id the protocol takes: a report under any other is ignored.
fn id(path: &str) -> String {
    let mut out = String::new();

    for level in path.split('/').take(LEVELS) {
        let level: String = level
            .chars()
            .map(|ch| match ch {
                'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '.' | '+' | '-' => ch,
                _ => '-',
            })
            .take(LEVEL)
            .collect();

        if out.len() + 1 + level.len() > ID {
            break;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(if level.is_empty() { "-" } else { &level });
    }

    out
}

fn body(record: &Record) -> String {
    let state = match record.state {
        State::Idle => "state=idle",
        State::Working => "state=working",
        State::Blocked => "state=blocked:kind=permission",
        State::Error => "state=error",
        State::Done => "state=done",
    };
    let mut title = plain(&record.title);
    while title.len() > TITLE {
        title.pop();
    }
    let mut out = format!(
        "{state}:app=lh:title={}",
        base64::standard(title.as_bytes())
    );

    if let Some(message) = record
        .message
        .as_deref()
        .map(plain)
        .filter(|text| !text.is_empty())
    {
        out.push_str(&format!(":msg={}", base64::standard(message.as_bytes())));
    }

    out
}
