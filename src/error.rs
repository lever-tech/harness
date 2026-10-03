//! Public diagnostics are names, never response bodies, URLs or credentials.
//! One exception: a failed request's own `error.message`, bounded to a line and
//! shown only, so a provider can say why (see `turn::model`).
use std::{fmt, io};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error(&'static str);

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    pub const fn name(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Error {}

/// Lets `Read` and `Write` adapters fail with a name that survives `?`.
impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        io::Error::other(error)
    }
}
impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        if let Some(inner) = error.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
            return *inner;
        }
        Self(match error.kind() {
            io::ErrorKind::NotFound => "FileNotFound",
            io::ErrorKind::AlreadyExists => "PathAlreadyExists",
            io::ErrorKind::PermissionDenied => "AccessDenied",
            io::ErrorKind::BrokenPipe => "BrokenPipe",
            io::ErrorKind::TimedOut => "Timeout",
            _ => "IoError",
        })
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self("InvalidJson")
    }
}
