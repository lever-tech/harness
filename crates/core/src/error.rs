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
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fmt::{self, Write},
    io,
    panic::Location,
    path::PathBuf,
    sync::Mutex,
};

#[derive(Clone, Debug)]
pub struct Error {
    name: &'static str,
    /// Where in lh it was made: for a bug report, not for the user.
    at: &'static Location<'static>,
    /// Most errors carry none, and allocate nothing. Boxed for a thin
    /// pointer: every `Result` carries this field.
    facts: Option<Box<Context>>,
}

#[derive(Clone, Debug, Default)]
struct Context {
    facts: Vec<Fact>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
    Provider(crate::diagnostic::Provider),
    /// The place involved, as the host named it: a path with its home
    /// directory shown as `~`. A later one is where it was named.
    Path(String),
    /// The configuration field that names the next path.
    Field(&'static str),
    /// A position in the file, both from 1.
    Line {
        line: usize,
        column: usize,
    },
    /// That line as written, from a file the user writes.
    Quote(String),
    /// The parser's reason, from a file the user writes.
    Reason(String),
    /// What another lh said went wrong, as its own `report` wrote it. Its
    /// lines are kept; each is shown as plain text.
    Told(String),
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
        self.facts.as_deref().map_or(&[], |context| &context.facts)
    }

    /// The error with `fact`, unless it has it: a cause passed up
    /// through two layers that both know the path names it once.
    pub fn with(mut self, fact: Fact) -> Self {
        let facts = &mut self.facts.get_or_insert_default().facts;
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
        let mut lines = bytes.split(|&b| b == b'\n');
        let Some(text) = line.checked_sub(1).and_then(|before| lines.nth(before)) else {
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
                Fact::Told(report) => {
                    let lines: Vec<_> = report.lines().map(plain).collect();
                    let _ = write!(out, ": {}", lines.join("\n"));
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
                Fact::Provider(provider) => {
                    let mut cause = Vec::new();
                    if provider.status != 0 {
                        cause.push(provider.status.to_string());
                    }
                    cause.extend(provider.error_type.iter().chain(&provider.code).cloned());
                    cause.extend(provider.message.iter().cloned());
                    if let Some(id) = &provider.request_id {
                        cause.push(format!("request {id}"));
                    }
                    ("provider", cause.join(": "))
                }
                Fact::Detail(label, value) => (*label, plain(value)),
                Fact::Line { .. }
                | Fact::Quote(_)
                | Fact::Reason(_)
                | Fact::Told(_)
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
    pub const CONNECT_FAILED: &'static str = "ConnectFailed";
    pub const CONNECT_LIMIT: &'static str = "ConnectLimit";
    pub const CONTEXT_TOO_LARGE: &'static str = "ContextTooLarge";
    pub const DUPLICATE_TOOL_CALL: &'static str = "DuplicateToolCall";
    pub const EMPTY_RESPONSE: &'static str = "EmptyResponse";
    pub const FILE_NOT_FOUND: &'static str = "FileNotFound";
    /// A reply that answered nothing because it ended inside its reasoning.
    pub const REASONING_ONLY: &'static str = "ReasoningOnly";
    pub const HTTP_STATUS: &'static str = "HttpStatus";
    pub const INCOMPLETE_RESPONSE: &'static str = "IncompleteResponse";
    pub const INCOMPLETE_STREAM: &'static str = "IncompleteStream";
    pub const INVALID_INVOCATION: &'static str = "InvalidInvocation";
    pub const INVALID_TOOL_CALL: &'static str = "InvalidToolCall";
    pub const LOOKUP_FAILED: &'static str = "LookupFailed";
    pub const PATH_ALREADY_EXISTS: &'static str = "PathAlreadyExists";
    pub const PROVIDER_ERROR: &'static str = "ProviderError";
    pub const PROVIDER_REJECTED: &'static str = "ProviderRejected";
    pub const QUOTA_EXCEEDED: &'static str = "QuotaExceeded";
    pub const REQUEST_TIMEOUT: &'static str = "RequestTimeout";
    pub(crate) const RUNTIME_AMBIGUOUS: &'static str = "RuntimeAmbiguous";
    pub(crate) const RUNTIME_DISCONNECTED: &'static str = "RuntimeDisconnected";
    pub(crate) const RUNTIME_PROTOCOL: &'static str = "RuntimeProtocol";
    pub const STALLED: &'static str = "Stalled";
    pub const SUSPENDED: &'static str = "Suspended";
    pub const TOOL_LIMIT: &'static str = "ToolLimit";
    pub const TRANSPORT_FAILED: &'static str = "TransportFailed";
    pub const UNKNOWN_SESSION: &'static str = "UnknownSession";
}

/// What kind of failure a name is, including its command-line exit code.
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
    pub fn of(name: &str) -> Self {
        match name {
            "NotFound" | Error::FILE_NOT_FOUND | Error::UNKNOWN_SESSION | "NotRegularFile" => {
                Self::NotFound
            }
            "MethodNotAllowed" => Self::MethodNotAllowed,
            "Unauthorized" => Self::Unauthorized,
            "InvalidHost" | "InvalidOrigin" => Self::Forbidden,
            "Busy" | "SessionBusy" | "QueueFull" | "SessionChanged" | "RuntimeChanged"
            | "RuntimeIncarnation" | "RuntimeStopping" | "InputPending" | "InputChanged"
            | "StaleInput" | "InputPendingLimit" => Self::Conflict,
            "ViewLimit" | "RuntimeSessionLimit" | "TooManyConnections" => Self::Unavailable,
            "BodyTooLong" | "RequestTooLong" | "PromptLimit" | "InputLimit" | "RecordLimit" => {
                Self::TooLarge
            }
            "UnknownCommand"
            | "InvalidArgument"
            | "InvalidRequest"
            | "InvalidPrompt"
            | "InvalidInputIdentity"
            | "InvalidJson"
            | "InvalidUtf8"
            | "InvalidName"
            | "InvalidEffort"
            | "UnknownProfile"
            | "InvalidContentType"
            | "UnsupportedCommand"
            | "InvalidArgv"
            // A request the session cannot take where it stands: nothing to
            // go back to, to go on with, to summarize or to warm, and no place
            // the conversation can stand. A refusal, not a failure.
            | "NothingToRewind"
            | "NotAPoint"
            | "NothingToContinue"
            | "NothingToCompact"
            | "NothingToWarm"
            | "CallsPending"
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

/// A name or label that came over a wire, as the `&'static str` an error
/// holds: each distinct one is kept once, and only a bounded few, so a name
/// the receiver does not know stays itself.
pub(crate) fn intern(text: &str) -> Option<&'static str> {
    static KEPT: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let plain =
        (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
    if !plain {
        return None;
    }
    let mut kept = crate::lock(&KEPT);
    if let Some(&name) = kept.get(text) {
        return Some(name);
    }
    (kept.len() < 1024).then(|| {
        let name: &'static str = Box::leak(text.into());
        kept.insert(name);
        name
    })
}

/// A fact as it crosses a process boundary, in both directions: what is
/// written is what is read. `Files` has no place here, so it stays on its
/// side; a label goes as text and comes back kept once.
#[derive(Deserialize, Serialize)]
enum Wire {
    Provider(crate::diagnostic::Provider),
    Path(String),
    Field(String),
    Line { line: usize, column: usize },
    Quote(String),
    Reason(String),
    Told(String),
    Os(i32),
    Status(u16),
    Detail(String, String),
}
impl Wire {
    /// `fact` as it crosses, or none for the one that does not.
    fn of(fact: &Fact) -> Option<Self> {
        Some(match fact {
            Fact::Provider(provider) => Self::Provider(provider.clone()),
            Fact::Path(place) => Self::Path(place.clone()),
            Fact::Field(name) => Self::Field((*name).to_owned()),
            &Fact::Line { line, column } => Self::Line { line, column },
            Fact::Quote(text) => Self::Quote(text.clone()),
            Fact::Reason(reason) => Self::Reason(reason.clone()),
            Fact::Told(report) => Self::Told(report.clone()),
            &Fact::Os(code) => Self::Os(code),
            &Fact::Status(status) => Self::Status(status),
            Fact::Detail(name, value) => Self::Detail((*name).to_owned(), value.clone()),
            Fact::Files(_) => return None,
        })
    }

    /// The fact that crossed, or the part of it that is not one.
    fn fact(self) -> std::result::Result<Fact, &'static str> {
        let label = |text: &str| intern(text).ok_or("label");
        Ok(match self {
            Self::Provider(provider) if provider.valid() => Fact::Provider(provider),
            Self::Provider(_) => return Err("provider"),
            Self::Path(place) => Fact::Path(place),
            Self::Field(name) => Fact::Field(label(&name)?),
            Self::Line { line, column } => Fact::Line { line, column },
            Self::Quote(text) => Fact::Quote(text),
            Self::Reason(reason) => Fact::Reason(reason),
            Self::Told(report) => Fact::Told(report),
            Self::Os(code) => Fact::Os(code),
            Self::Status(status) => Fact::Status(status),
            Self::Detail(name, value) => Fact::Detail(label(&name)?, value),
        })
    }
}

/// Across a process boundary an error keeps its name and the facts that
/// locate its cause; a session's `Files` travel in its run's diagnostic.
impl Serialize for Error {
    fn serialize<S: serde::Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        let facts: Vec<Wire> = self.facts().iter().filter_map(Wire::of).collect();
        (self.name, facts).serialize(to)
    }
}
impl<'de> Deserialize<'de> for Error {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> std::result::Result<Self, D::Error> {
        let (name, facts) = <(String, Vec<Wire>)>::deserialize(from)?;
        let name = intern(&name).ok_or_else(|| serde::de::Error::custom("label"))?;
        let mut error = Error::new(name);
        for fact in facts {
            error = error.with(fact.fact().map_err(serde::de::Error::custom)?);
        }
        Ok(error)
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
    fn an_error_crosses_a_wire_with_its_facts_but_not_its_files() {
        let sent = Error::new("UnsupportedVersion")
            .with(Fact::Path("~/s".into()))
            .with(Fact::Detail("found", "9".into()))
            .with(Fact::Files("/s".into()));
        let wire = serde_json::to_string(&sent).unwrap();
        let came: Error = serde_json::from_str(&wire).unwrap();
        let report = "UnsupportedVersion\n  path: ~/s\n  found: 9";
        assert_eq!(came.report(false), report);
        assert!(!came.facts().iter().any(|f| matches!(f, Fact::Files(_))));
        // A name is a plain token, kept once.
        let (once, again) = (intern("Unheard").unwrap(), intern("Unheard").unwrap());
        assert!(std::ptr::eq(once, again));
        for bad in ["", "a\nb", &"x".repeat(65)] {
            assert!(intern(bad).is_none(), "{bad:?}");
            let wire = serde_json::json!([bad, []]);
            assert!(serde_json::from_value::<Error>(wire).is_err());
        }
    }

    #[test]
    fn every_fact_that_crosses_a_wire_comes_back_as_it_went() {
        let provider = crate::diagnostic::Provider {
            status: 429,
            message: Some("slow down".into()),
            ..Default::default()
        };
        let facts = [
            Fact::Provider(provider),
            Fact::Path("~/s".into()),
            Fact::Field("api_key_command"),
            Fact::Line { line: 3, column: 7 },
            Fact::Quote("a: b".into()),
            Fact::Reason("why".into()),
            Fact::Told("Y: a\n  path: p".into()),
            Fact::Os(2),
            Fact::Status(503),
            Fact::Detail("exit", "1".into()),
        ];
        for fact in facts {
            let sent = Error::new("X").with(fact.clone());
            let wire = serde_json::to_string(&sent).unwrap();
            let came: Error = serde_json::from_str(&wire).unwrap_or_else(|e| panic!("{wire}: {e}"));
            assert_eq!(came.facts(), [fact], "{wire}");
        }
    }

    #[test]
    fn a_class_gives_one_exit_code() {
        for (name, class, exit) in [
            ("FileNotFound", Class::NotFound, 1),
            ("UnknownSession", Class::NotFound, 1),
            ("MethodNotAllowed", Class::MethodNotAllowed, 1),
            ("Unauthorized", Class::Unauthorized, 1),
            ("InvalidOrigin", Class::Forbidden, 1),
            ("SessionBusy", Class::Conflict, 1),
            ("RuntimeStopping", Class::Conflict, 1),
            // Stale history is a conflict, not a malformed request.
            ("SessionChanged", Class::Conflict, 1),
            ("RuntimeChanged", Class::Conflict, 1),
            ("InvalidArgument", Class::Invalid, 1),
            // A request the session cannot take where it stands is refused,
            // and is no failure of lh's.
            ("NothingToRewind", Class::Invalid, 1),
            ("NotAPoint", Class::Invalid, 1),
            ("NothingToContinue", Class::Invalid, 1),
            ("NothingToCompact", Class::Invalid, 1),
            ("NothingToWarm", Class::Invalid, 1),
            ("CallsPending", Class::Invalid, 1),
            ("ViewLimit", Class::Unavailable, 1),
            ("PromptLimit", Class::TooLarge, 1),
            ("InvalidPrompt", Class::Invalid, 1),
            ("InvalidInvocation", Class::Invocation, 2),
            ("Cancelled", Class::Cancelled, 130),
            ("RuntimeAmbiguous", Class::Uncertain, 1),
            ("RuntimeDisconnected", Class::Uncertain, 1),
            ("RuntimeProtocol", Class::Uncertain, 1),
            ("ConnectFailed", Class::Failed, 1),
        ] {
            assert_eq!(Class::of(name), class, "{name}");
            assert_eq!(class.exit_code(), exit, "{name}");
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
        let at = (error.location().file(), error.location().line());
        assert_eq!(at, (file!(), line));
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
        let (line, column) = (2, 10);
        assert_eq!(error.facts(), [Fact::Line { line, column }]);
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
        let at = format!("\n  at: {}", error.location());
        assert!(error.report(true).ends_with(&at));
    }

    #[test]
    fn a_quote_points_at_the_column() {
        let bytes = "{\n  \"é\": 1,,\n}".as_bytes();
        let at = |line, column| Fact::Line { line, column };
        let error = Error::new("InvalidJson")
            .with(at(2, 11))
            .with(Fact::Reason("expected value".into()))
            .quote(bytes)
            .with(Fact::Path("/c.json".into()));
        assert_eq!(
            error.report(false),
            "InvalidJson: expected value\n  path: /c.json\n  line: 2, column 11\n  2 |   \"é\": 1,,\n    |          ^"
        );
        // Past the end, or no line at all: no quote, nothing out of range.
        let far = Error::new("X").with(at(9, 99)).quote(bytes);
        assert_eq!(far.report(false), "X\n  line: 9, column 99");
        assert_eq!(Error::new("X").quote(bytes).report(false), "X");
        // A line of 0 is none a file has, as another lh may still send one.
        let none = Error::new("X").with(at(0, 1)).quote(bytes);
        assert_eq!(none.report(false), "X\n  line: 0, column 1");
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

        // Another lh's report keeps its lines, and nothing else it holds.
        let told = Error::new("X").with(Fact::Told("Y: a\u{1b}b\n  path: p".into()));
        assert_eq!(told.report(false), "X: Y: a\\u{1b}b\n  path: p");
    }

    #[test]
    fn names_compare_and_facts_do_not() {
        let with_fact = Error::new("X").with(Fact::Path("/a".into()));
        assert_eq!(with_fact, Error::new("X"));
        assert_ne!(Error::new("X"), Error::new("Y"));
    }
}
