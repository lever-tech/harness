//! A failure is a stable name plus the facts that locate its cause: the place,
//! the configuration field, the line, the system's error. Facts are typed, so
//! no response body, URL, or credential can ride along; text from outside
//! appears in three places only. A file the user writes (the config) may
//! show its parser's reason and the line it failed on (`json::document`), and
//! a failed request the provider's own `error.message`, bounded to one line,
//! and its request ID, a plain token (see `turn::model`).
//!
//! A place is a label the host named, not a host path: `~/lh/config.yaml`,
//! which the native side makes from a `Path` (see the root `error` module).
//! Nothing here reads the environment or the file system.
use std::{
    fmt::{self, Write},
    io,
    panic::Location,
    path::PathBuf,
};

#[derive(Clone, Debug)]
pub struct Error {
    name: &'static str,
    /// Where in lh it was made: for a bug report, not for the user.
    at: &'static Location<'static>,
    /// Most errors carry none, and allocate nothing. Boxed for a thin
    /// pointer: every `Result` carries this field.
    #[allow(clippy::box_collection)]
    facts: Option<Box<Vec<Fact>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
    /// The place involved, as the host named it: a path with its home
    /// directory shown as `~`. A later one is where it was named.
    Path(String),
    /// The configuration field that names the next path.
    Field(&'static str),
    /// A position in the file, both from 1.
    Line { line: usize, column: usize },
    /// That line as written, from a file the user writes.
    Quote(String),
    /// The parser's reason, from a file the user writes.
    Reason(String),
    /// The system's error number.
    Os(i32),
    /// An HTTP status.
    Status(u16),
    /// Any other detail, labelled: a child's `exit` code; the `host` as
    /// `host:port`, never a URL, since a path or query can hold a key; the
    /// step that failed, `while` loading the configuration; or the
    /// provider's `request id`, a plain token of outside text.
    Detail(&'static str, String),
    /// The session, at this directory, holds files the user may remove. The
    /// native side's own: the label `Path` carries is for showing, this one
    /// for removing, so it stays a path.
    Files(PathBuf),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    #[track_caller]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            at: Location::caller(),
            facts: None,
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn location(&self) -> &'static Location<'static> {
        self.at
    }

    pub fn facts(&self) -> &[Fact] {
        self.facts.as_deref().map_or(&[], Vec::as_slice)
    }

    /// The error with `fact`, unless it already has it: a cause passed up
    /// through two layers that both know the path names it once.
    pub fn with(mut self, fact: Fact) -> Self {
        let facts = self.facts.get_or_insert_default();
        if !facts.contains(&fact) && facts.len() < 16 {
            facts.push(fact);
        }
        self
    }

    pub fn field(self, name: &'static str) -> Self {
        self.with(Fact::Field(name))
    }

    pub fn during(self, step: &'static str) -> Self {
        self.with(Fact::Detail("while", step.into()))
    }

    /// The line its `Line` fact points at, quoted from `bytes`: a file the
    /// user writes, which holds no secret.
    pub fn quote(self, bytes: &[u8]) -> Self {
        let Some(line) = self.facts().iter().find_map(|fact| match fact {
            Fact::Line { line, .. } => Some(*line),
            _ => None,
        }) else {
            return self;
        };
        let Some(text) = bytes.split(|&b| b == b'\n').nth(line - 1) else {
            return self;
        };
        let text = String::from_utf8_lossy(text);
        self.with(Fact::Quote(text.chars().take(QUOTE).collect()))
    }

    /// The name, then a line per fact: what stderr shows. `location` adds
    /// where in lh it was made.
    pub fn report(&self, location: bool) -> String {
        let mut out = self.head();
        for (label, value) in self.parts() {
            let _ = write!(out, "\n  {label}: {value}");
        }
        if let Some((line, column)) = self.line() {
            let _ = write!(out, "\n  line: {line}, column {column}");
            if let Some(text) = self.quoted() {
                let number = line.to_string();
                let pad = " ".repeat(number.len());
                let text: String = text.chars().map(crate::text::blank).collect();
                let mut end = column.saturating_sub(1).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                let caret = " ".repeat(text[..end].chars().count());
                let _ = write!(out, "\n  {number} | {text}\n  {pad} | {caret}^");
            }
        }
        if location {
            let _ = write!(out, "\n  at: {}", self.at);
        }
        out
    }

    /// The name and the system's or parser's reason.
    fn head(&self) -> String {
        let mut out = self.name.to_owned();
        for fact in self.facts() {
            match fact {
                Fact::Os(code) => {
                    let _ = write!(out, ": {}", io::Error::from_raw_os_error(*code));
                }
                Fact::Reason(reason) => {
                    let _ = write!(out, ": {}", plain(reason));
                }
                _ => {}
            }
        }
        out
    }

    /// Each fact that locates the cause, labelled, in the order they were
    /// added: from the cause outward. A field joins the path that holds it.
    fn parts(&self) -> Vec<(&'static str, String)> {
        let (mut parts, mut field, mut paths) = (Vec::new(), None, 0);
        for fact in self.facts() {
            let part = match fact {
                Fact::Path(place) => {
                    let place = plain(place);
                    paths += 1;
                    match field.take() {
                        Some(name) => ("in", format!("field `{name}` of {place}")),
                        None if paths == 1 => ("path", place),
                        None => ("in", place),
                    }
                }
                Fact::Field(name) => match field.replace(*name) {
                    Some(name) => ("in", format!("field `{name}`")),
                    None => continue,
                },
                Fact::Status(status) => ("status", status.to_string()),
                Fact::Detail(label, value) => (*label, plain(value)),
                Fact::Line { .. }
                | Fact::Quote(_)
                | Fact::Reason(_)
                | Fact::Os(_)
                | Fact::Files(_) => continue,
            };
            parts.push(part);
        }
        if let Some(name) = field {
            parts.push(("in", format!("field `{name}`")));
        }
        parts
    }

    fn line(&self) -> Option<(usize, usize)> {
        self.facts().iter().find_map(|fact| match fact {
            Fact::Line { line, column } => Some((*line, *column)),
            _ => None,
        })
    }

    fn quoted(&self) -> Option<&str> {
        self.facts().iter().find_map(|fact| match fact {
            Fact::Quote(text) => Some(text.as_str()),
            _ => None,
        })
    }
}

/// The names code compares an error against, so a misspelt one fails to
/// compile instead of never matching.
impl Error {
    pub const APPROVAL_REQUIRED: &'static str = "ApprovalRequired";
    pub const CANCELLED: &'static str = "Cancelled";
    pub const EMPTY_RESPONSE: &'static str = "EmptyResponse";
    pub const FILE_NOT_FOUND: &'static str = "FileNotFound";
    pub const INCOMPLETE_RECORD: &'static str = "IncompleteRecord";
    pub const INVALID_INVOCATION: &'static str = "InvalidInvocation";
    pub const PATH_ALREADY_EXISTS: &'static str = "PathAlreadyExists";
    pub const RUNTIME_AMBIGUOUS: &'static str = "RuntimeAmbiguous";
    pub const RUNTIME_DISCONNECTED: &'static str = "RuntimeDisconnected";
    pub const RUNTIME_EOF: &'static str = "RuntimeEof";
    pub const RUNTIME_IDENTITY: &'static str = "RuntimeIdentity";
    pub const RUNTIME_INTERRUPTED: &'static str = "RuntimeInterrupted";
    pub const RUNTIME_PROTOCOL: &'static str = "RuntimeProtocol";
    pub const RUNTIME_QUESTION_LIMIT: &'static str = "RuntimeQuestionLimit";
    pub const UNKNOWN_SESSION: &'static str = "UnknownSession";

    /// What kind of failure this is, for an HTTP status or an exit code.
    pub fn class(&self) -> Class {
        Class::of(self.name)
    }
}

/// What kind of failure a name is: the one table HTTP statuses and exit codes
/// come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// The request or its arguments were wrong.
    Invalid,
    /// The command line was wrong.
    Invocation,
    Unauthorized,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    /// The session or runtime is busy or moved on.
    Conflict,
    TooLarge,
    /// A limit on views, sessions or connections is reached.
    Unavailable,
    Cancelled,
    /// A command went out and its answer did not come back: it may have acted.
    Uncertain,
    /// Anything else: lh could not do it.
    Failed,
}
impl Class {
    /// The class of the failure named `name`.
    pub fn of(name: &str) -> Self {
        match name {
            "NotFound" | Error::FILE_NOT_FOUND | Error::UNKNOWN_SESSION | "NotRegularFile" => {
                Self::NotFound
            }
            "MethodNotAllowed" => Self::MethodNotAllowed,
            "Unauthorized" => Self::Unauthorized,
            "InvalidHost" | "InvalidOrigin" => Self::Forbidden,
            "Busy" | "SessionBusy" | "QueueFull" | "SessionChanged" | "RuntimeChanged"
            | "RuntimeIncarnation" | "RuntimeStopping" => Self::Conflict,
            "ViewLimit" | "RuntimeSessionLimit" | "TooManyConnections" => Self::Unavailable,
            "BodyTooLong" | "RequestTooLong" | "PromptLimit" | "InputLimit" | "RecordLimit" => {
                Self::TooLarge
            }
            "UnknownCommand"
            | "InvalidArgument"
            | "InvalidRequest"
            | "InvalidPrompt"
            | "InvalidJson"
            | "InvalidUtf8"
            | "InvalidName"
            | "InvalidEffort"
            | "UnknownProfile"
            | "InvalidContentType"
            | "UnsupportedCommand"
            | "EditorUnavailable"
            | "NothingToRewind"
            | "InvalidSession"
            | "SessionProfileMismatch" => Self::Invalid,
            Error::INVALID_INVOCATION => Self::Invocation,
            Error::CANCELLED => Self::Cancelled,
            Error::RUNTIME_AMBIGUOUS | Error::RUNTIME_DISCONNECTED | Error::RUNTIME_PROTOCOL => {
                Self::Uncertain
            }
            _ => Self::Failed,
        }
    }
    /// The HTTP status a failure is answered with: what the caller did wrong,
    /// else that lh could not do it.
    pub fn http_status(self) -> u16 {
        match self {
            Self::Invalid | Self::Invocation => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::MethodNotAllowed => 405,
            Self::Conflict => 409,
            Self::TooLarge => 413,
            Self::Unavailable => 503,
            Self::Cancelled | Self::Uncertain | Self::Failed => 500,
        }
    }
    /// The exit code `lh` ends with: 2 for a wrong command line, 130 when
    /// cancelled, else 1.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Invocation => 2,
            Self::Cancelled => 130,
            _ => 1,
        }
    }
}

/// Characters of a quoted line.
const QUOTE: usize = 200;

/// One line: the name, its reason, and each fact, as a note or a `detail`
/// field shows it.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.head())?;
        for (label, value) in self.parts() {
            write!(f, " · {label} {value}")?;
        }
        if let Some((line, column)) = self.line() {
            write!(f, " · line {line}, column {column}")?;
        }
        Ok(())
    }
}

/// Names compare; facts describe.
impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}
impl Eq for Error {}

impl std::error::Error for Error {}

fn plain(text: &str) -> String {
    crate::text::escape(text, &[])
}

/// Lets `Read` and `Write` adapters fail with an error that survives `?`,
/// facts and all.
impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        io::Error::other(error)
    }
}
impl From<io::Error> for Error {
    #[track_caller]
    fn from(error: io::Error) -> Self {
        if error.get_ref().is_some_and(|inner| inner.is::<Error>()) {
            let inner = error.into_inner().map(|inner| inner.downcast::<Error>());
            return *inner.expect("checked").expect("checked");
        }
        let named = Self::new(match error.kind() {
            io::ErrorKind::NotFound => Self::FILE_NOT_FOUND,
            io::ErrorKind::AlreadyExists => Self::PATH_ALREADY_EXISTS,
            io::ErrorKind::PermissionDenied => "AccessDenied",
            io::ErrorKind::BrokenPipe => "BrokenPipe",
            io::ErrorKind::TimedOut => "Timeout",
            _ => "IoError",
        });
        match error.raw_os_error() {
            Some(code) => named.with(Fact::Os(code)),
            None => named,
        }
    }
}

/// The position only: serde's message can quote the values it read.
impl From<serde_json::Error> for Error {
    #[track_caller]
    fn from(error: serde_json::Error) -> Self {
        let json = Self::new("InvalidJson");
        match error.line() {
            0 => json,
            line => json.with(Fact::Line {
                line,
                column: error.column(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_gives_one_status_and_one_exit_code() {
        for (name, class, status, exit) in [
            ("FileNotFound", Class::NotFound, 404, 1),
            ("UnknownSession", Class::NotFound, 404, 1),
            ("MethodNotAllowed", Class::MethodNotAllowed, 405, 1),
            ("Unauthorized", Class::Unauthorized, 401, 1),
            ("InvalidOrigin", Class::Forbidden, 403, 1),
            ("SessionBusy", Class::Conflict, 409, 1),
            ("RuntimeStopping", Class::Conflict, 409, 1),
            // Stale history is a conflict, not a malformed request.
            ("SessionChanged", Class::Conflict, 409, 1),
            ("RuntimeChanged", Class::Conflict, 409, 1),
            ("InvalidArgument", Class::Invalid, 400, 1),
            ("NothingToRewind", Class::Invalid, 400, 1),
            ("ViewLimit", Class::Unavailable, 503, 1),
            ("PromptLimit", Class::TooLarge, 413, 1),
            ("InvalidPrompt", Class::Invalid, 400, 1),
            ("InvalidInvocation", Class::Invocation, 400, 2),
            ("Cancelled", Class::Cancelled, 500, 130),
            ("RuntimeAmbiguous", Class::Uncertain, 500, 1),
            ("RuntimeDisconnected", Class::Uncertain, 500, 1),
            ("RuntimeProtocol", Class::Uncertain, 500, 1),
            ("ConnectFailed", Class::Failed, 500, 1),
        ] {
            let error = Error::new(name);
            assert_eq!(error.class(), class, "{name}");
            assert_eq!(
                (class.http_status(), class.exit_code()),
                (status, exit),
                "{name}"
            );
        }
    }

    #[test]
    fn an_error_stays_small_and_a_bare_one_allocates_nothing() {
        assert!(size_of::<Error>() <= 32);
        assert!(Error::new("X").facts.is_none());
    }

    #[test]
    fn the_question_mark_names_its_own_line() {
        fn open() -> Result<()> {
            Err(io::Error::from(io::ErrorKind::NotFound))?;
            Ok(())
        }
        let line = line!() - 3;
        let error = open().unwrap_err();
        assert_eq!(
            (error.location().file(), error.location().line()),
            (file!(), line)
        );
        assert_eq!(error.name(), "FileNotFound");
        assert_eq!(error.facts(), []);
    }

    #[test]
    fn an_io_round_trip_keeps_the_facts() {
        let error = Error::new("InputLimit").with(Fact::Path("/a".into()));
        let back = Error::from(io::Error::from(error.clone()));
        assert_eq!(back.facts(), error.facts());
        assert_eq!(back.location(), error.location());
    }

    #[test]
    fn json_keeps_the_position_and_not_the_message() {
        let error = Error::from(serde_json::from_str::<u8>("\n  \"secret\"").unwrap_err());
        assert_eq!(error.name(), "InvalidJson");
        assert_eq!(
            error.facts(),
            [Fact::Line {
                line: 2,
                column: 10
            }]
        );
        assert!(!error.report(true).contains("secret"));
    }

    #[test]
    fn a_place_is_shown_as_the_host_named_it() {
        let error = Error::new("FileNotFound")
            .with(Fact::Os(2))
            .with(Fact::Path("/etc/lh/ca.pem".into()))
            .field("ca_file")
            .with(Fact::Path("~/lh/config.yaml".into()))
            .during("loading the configuration");
        assert_eq!(
            error.report(false),
            format!(
                "FileNotFound: {}\n  path: /etc/lh/ca.pem\n  in: field `ca_file` of ~/lh/config.yaml\n  while: loading the configuration",
                io::Error::from_raw_os_error(2)
            )
        );
        assert!(error.to_string().ends_with(
            " · path /etc/lh/ca.pem · in field `ca_file` of ~/lh/config.yaml · while loading the configuration"
        ));
        assert!(
            error
                .report(true)
                .ends_with(&format!("\n  at: {}", error.location()))
        );
    }

    #[test]
    fn a_quote_points_at_the_column() {
        let bytes = "{\n  \"é\": 1,,\n}".as_bytes();
        let error = Error::new("InvalidJson")
            .with(Fact::Line {
                line: 2,
                column: 11,
            })
            .with(Fact::Reason("expected value".into()))
            .quote(bytes)
            .with(Fact::Path("/c.json".into()));
        assert_eq!(
            error.report(false),
            "InvalidJson: expected value\n  path: /c.json\n  line: 2, column 11\n  2 |   \"é\": 1,,\n    |          ^"
        );
        // Past the end, or no line at all: no quote, nothing out of range.
        let far = Error::new("X")
            .with(Fact::Line {
                line: 9,
                column: 99,
            })
            .quote(bytes);
        assert_eq!(far.report(false), "X\n  line: 9, column 99");
        assert_eq!(Error::new("X").quote(bytes).report(false), "X");
    }

    #[test]
    fn facts_cannot_drive_the_terminal_or_repeat() {
        let error = Error::new("X")
            .with(Fact::Path("/a\u{1b}[2J".into()))
            .with(Fact::Path("/a\u{1b}[2J".into()));
        assert_eq!(error.report(false), "X\n  path: /a\\u{1b}[2J");
        // A reason is escaped like any shown text, bidi controls too.
        let reason = Error::new("X").with(Fact::Reason("a\u{202e}b\nc".into()));
        assert_eq!(reason.report(false), "X: a\\u{202e}b\\u{a}c");
    }

    #[test]
    fn names_compare_and_facts_do_not() {
        assert_eq!(
            Error::new("X").with(Fact::Path("/a".into())),
            Error::new("X")
        );
        assert_ne!(Error::new("X"), Error::new("Y"));
    }
}
