//! A subscription's rate windows: how much of a plan is used, and when it
//! resets. A file declares where a provider says so, as response headers or
//! as a command's JSON; this module turns what was declared into a reading,
//! and says what a border shows of it. Nothing here reads a clock or a
//! process: the time and the bytes arrive as values.
use crate::argv::Argv;
use crate::error::{Error, Fact, Result};
use crate::time::{Day, Wall};
use serde::{Deserialize, Serialize};

/// The most windows one provider may declare, and one reading may hold.
pub const WINDOWS: usize = 8;
/// The most bytes of a window's label: a token a border shows, such as `5h`.
pub const LABEL_LIMIT: usize = 16;
/// The most bytes of a header's name.
pub const NAME_LIMIT: usize = 64;
/// The seconds a declared command may run, unless the file says otherwise.
pub const TIMEOUT_S: u32 = 5;
/// The most stdout bytes of a declared command, unless the file says
/// otherwise: its JSON is a few hundred bytes.
pub const OUTPUT_LIMIT: usize = 16 * 1024;
/// The seconds between two runs of a declared command, at least.
pub const INTERVAL_S: u32 = 60;
/// How long a window that names no reset still stands: one hour after the
/// reading came. A window that says when it resets ends at its reset, and the
/// one that says nothing has this, so nothing stands on a border forever.
pub const AGE_MS: u64 = 60 * 60 * 1000;
/// How much of a window may be used before a border raises its voice, as a
/// fraction.
pub const NEAR: f64 = 0.80;
/// How much of a window may be used before it is at the limit.
pub const OVER: f64 = 0.95;

/// How a header writes what a window has used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scale {
    /// `37` is 37 percent.
    Percent,
    /// `0.37` is 37 percent.
    Fraction,
}

/// How a header writes when a window resets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Form {
    /// Unix seconds, as in `1767225600`.
    Epoch,
    /// A date and time, as in `2027-01-01T00:00:00Z`.
    Rfc3339,
    /// Seconds from the response to the reset, as in `3600`.
    SecondsAfter,
}

/// The header that says when a window resets, and how it writes it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Reset {
    pub name: String,
    pub form: Form,
}

/// One window a file declares: where its usage and its reset are said.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct WindowSpec {
    pub label: String,
    /// The header that says how much of the window is used.
    pub used: String,
    pub scale: Scale,
    pub reset: Option<Reset>,
}

/// A command that prints the same windows as JSON on stdout, and the bounds
/// it runs within.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Command {
    pub argv: Argv,
    pub timeout_s: u32,
    pub max_bytes: usize,
    pub interval_s: u32,
}

/// Where a provider's file says its rate windows are.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Spec {
    pub headers: Vec<WindowSpec>,
    pub command: Option<Command>,
}
impl Spec {
    /// The windows `header` reports at `now_ms`, in the order declared, each
    /// whose used header is present and reads. Only the names this spec
    /// declares are asked for: nothing else of a response is kept. A window
    /// whose reset has passed stays in the reading, which is a record of what
    /// the provider said; [`Limits::open`] leaves it out of what is shown.
    pub fn read<'a>(&self, now: Wall, mut header: impl FnMut(&str) -> Option<&'a [u8]>) -> Limits {
        let mut windows = Vec::new();

        for spec in self.headers.iter().take(WINDOWS) {
            let Some(used) = header(&spec.used).and_then(|bytes| used(bytes, spec.scale)) else {
                continue;
            };
            let reset_ms = spec.reset.as_ref().and_then(|reset| {
                let bytes = header(&reset.name)?;

                at(bytes, reset.form, now)
            });

            windows.push(Window {
                label: spec.label.clone(),
                used,
                reset_ms,
            });
        }

        Limits { windows }
    }
}

/// How much of one window is used, and when it resets.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub label: String,
    /// The part of the window used: `0.37` is 37 percent. A provider may
    /// report more than one, which is said as it is.
    pub used: f64,
    /// When the window resets, in Unix milliseconds, where the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_ms: Option<Wall>,
}
impl Window {
    /// Whether the window reset at or before `now`: what it said is past.
    fn spent(&self, now: Wall) -> bool {
        self.reset_ms.is_some_and(|reset| now >= reset)
    }

    /// How much of the window is used, in whole percent.
    fn percent(&self) -> i64 {
        (self.used * 100.0).round() as i64
    }

    /// The window as a border says it: `5h 37%`.
    fn said(&self) -> String {
        format!("{} {}%", self.label, self.percent())
    }
}

/// What a provider last said of its windows, and when.
///
/// A command prints this as JSON on stdout, and nothing else:
///
/// ```json
/// {"windows": [{"label": "5h", "used": 0.37, "reset_ms": 1767225600000}]}
/// ```
///
/// `used` is the part of the window used, `reset_ms` optional Unix
/// milliseconds. At most [`WINDOWS`] windows, each label at most
/// [`LABEL_LIMIT`] bytes.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default)]
    pub windows: Vec<Window>,
}
impl Limits {
    /// The windows that have not reset by `now`, in the order read. One
    /// past its reset is dropped, never shown stale.
    pub fn open(&self, now: Wall) -> impl Iterator<Item = &Window> {
        self.windows.iter().filter(move |w| !w.spent(now))
    }

    /// The windows as a border says them: `5h 37% · 7d 12%`, and nothing at
    /// all where none is left to say.
    pub fn line(&self, now: Wall) -> Option<String> {
        let said: Vec<_> = self.open(now).map(Window::said).collect();

        match said.is_empty() {
            true => None,
            false => Some(said.join(" · ")),
        }
    }

    /// When a request refused now is taken again: when the last of the
    /// windows used up resets. Where the reading has none quite used up, the
    /// fullest is taken to be the one, if it is at its limit: the reading is
    /// a request old. A window that is only near its limit refuses nothing,
    /// and is not waited for.
    pub fn resets(&self, now: Wall) -> Option<Wall> {
        let fullest = self.open(now).map(|w| w.used).fold(0.0, f64::max);
        let full = fullest.min(1.0);
        if full < OVER {
            return None;
        }

        self.open(now)
            .filter(|window| window.used >= full)
            .filter_map(|window| window.reset_ms)
            .max()
    }

    /// How near the limit the fullest window still open is.
    pub fn level(&self, now: Wall) -> Option<Level> {
        let fullest = self.open(now).map(|w| w.used).fold(0.0, f64::max);

        if fullest >= OVER {
            return Some(Level::Over);
        }
        (fullest >= NEAR).then_some(Level::Near)
    }
}

/// How near a plan is to its limit, for a border to raise its voice by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Four fifths or more of a window is used.
    Near,
    /// Nineteen twentieths or more of a window is used.
    Over,
}

/// The JSON a declared command prints, read as a reading. Anything else is
/// refused: a command that writes prose, a window without a label, a fraction
/// that is not a number, more windows than a provider may have.
pub fn decode(body: &[u8]) -> Result<Limits> {
    let mut reading: Limits = serde_json::from_slice(body)
        .map_err(|error| Error::new("InvalidLimits").with(Fact::Reason(error.to_string())))?;
    if reading.windows.len() > WINDOWS {
        return Err(Error::new("InvalidLimits").with(Fact::Reason(format!(
            "{} windows, at most {WINDOWS}",
            reading.windows.len()
        ))));
    }
    for window in &mut reading.windows {
        if window.label.is_empty() || window.label.len() > LABEL_LIMIT {
            return Err(Error::new("InvalidLimits")
                .with(Fact::Reason("a window's label is 1 to 16 bytes".into())));
        }
        if !window.used.is_finite() || window.used < 0.0 {
            return Err(Error::new("InvalidLimits").with(Fact::Reason(
                "a window's used is a fraction from zero".into(),
            )));
        }
    }
    Ok(reading)
}

/// The fraction `bytes` reports, at `scale`. A percent may carry a trailing
/// `%`, which some providers write. Anything that is not a nonnegative
/// number is no reading at all.
fn used(bytes: &[u8], scale: Scale) -> Option<f64> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let text = text.strip_suffix('%').unwrap_or(text).trim();
    let value: f64 = text.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }

    Some(match scale {
        Scale::Percent => value / 100.0,
        Scale::Fraction => value,
    })
}

/// When `bytes` says the window resets, from a response received at `now`. A form that does not read is no reset.
fn at(bytes: &[u8], form: Form, now: Wall) -> Option<Wall> {
    let text = std::str::from_utf8(bytes).ok()?.trim();

    match form {
        Form::Epoch => epoch(text).map(Wall::from_millis),
        Form::Rfc3339 => date(text).map(Wall::from_millis),
        Form::SecondsAfter => {
            let seconds: f64 = text.parse().ok()?;
            if !seconds.is_finite() || seconds < 0.0 {
                return None;
            }
            let after = (seconds * 1000.0).round().min(u64::MAX as f64);

            Some(now.after(after as u64))
        }
    }
}

/// Unix seconds, whole or fractional, as milliseconds.
fn epoch(text: &str) -> Option<u64> {
    let seconds: f64 = text.parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 || seconds > u64::MAX as f64 / 1000.0 {
        return None;
    }

    Some((seconds * 1000.0).round() as u64)
}

/// A date and time as milliseconds: `2027-01-01T00:00:00Z`, with an optional
/// fraction of a second and an offset of `+HH:MM` or `-HH:MM`.
fn date(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let digits = |from: usize, end: usize| -> Option<i64> {
        let slice = bytes.get(from..end)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    };

    if bytes.len() < 20 || bytes.get(10) != Some(&b'T') {
        return None;
    }
    let (year, month, day) = (digits(0, 4)?, digits(5, 7)?, digits(8, 10)?);
    let (hour, minute, second) = (digits(11, 13)?, digits(14, 16)?, digits(17, 19)?);
    let day = Day::new(year, u32::try_from(month).ok()?, u32::try_from(day).ok()?)?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    // What follows the seconds: an optional fraction, then the offset.
    let mut rest = &text[19..];
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let end = fraction.find(|c: char| !c.is_ascii_digit())?;
        if end == 0 {
            return None;
        }
        let whole = &fraction[..end.min(3)];
        let mut padded = whole.to_owned();
        while padded.len() < 3 {
            padded.push('0');
        }
        millis = padded.parse().ok()?;
        rest = &fraction[end..];
    }

    let offset_minutes = match rest.as_bytes() {
        [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), ..] => {
            if rest.len() != 6 || rest.as_bytes().get(3) != Some(&b':') {
                return None;
            }
            let hours: i64 = rest.get(1..3)?.parse().ok()?;
            let minutes: i64 = rest.get(4..6)?.parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let count = hours * 60 + minutes;
            match sign {
                b'+' => count,
                _ => -count,
            }
        }
        _ => return None,
    };

    let seconds =
        day.epoch_days() * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    if seconds < 0 {
        return None;
    }

    Some(seconds as u64 * 1000 + millis)
}

#[cfg(test)]
mod tests;
