//! A program and its arguments, as a config names an MCP server or a profile's
//! launcher, and what a session record keeps of it. Reading, resolving, and
//! running one is the host's.
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize, Serializer};
use std::path::PathBuf;

/// Bytes of a launcher's whole text, as `/environment` bounds what an editor
/// may hand back and a session record keeps.
pub const LAUNCHER_LIMIT: usize = 4096;
/// A program and its arguments, as a config names an MCP server or a
/// profile's `environment` for the commands to run through, such as
/// `["bash", "-c"]` or `["ssh", "-T", "host"]`. The program is never empty,
/// and no part holds a NUL.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Vec<String>")]
pub struct Argv {
    pub program: PathBuf,
    pub args: Vec<String>,
}
impl TryFrom<Vec<String>> for Argv {
    type Error = Error;
    fn try_from(mut argv: Vec<String>) -> Result<Self> {
        if argv.is_empty() {
            return Err(Error::new("InvalidArgv"));
        }
        let program = argv.remove(0).into();
        let argv = Self {
            program,
            args: argv,
        };
        argv.validate()?;
        Ok(argv)
    }
}
impl Serialize for Argv {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        let program = self.program.to_str().unwrap();
        serializer.collect_seq(std::iter::once(program).chain(self.args.iter().map(String::as_str)))
    }
}
impl Argv {
    /// Check Rust-constructed values too, without losing a program's bytes.
    pub fn validate(&self) -> Result<()> {
        let program = self.program.to_str().ok_or(Error::new("InvalidArgv"))?;
        if program.is_empty()
            || program.contains('\0')
            || self.args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(Error::new("InvalidArgv"));
        }
        Ok(())
    }
    /// The bytes its program and arguments take together.
    pub fn bytes(&self) -> usize {
        self.program.as_os_str().len() + (self.args.iter()).map(String::len).sum::<usize>()
    }
    /// The program and its arguments, as a config writes them.
    pub fn words(&self) -> Vec<String> {
        let program = self.program.to_string_lossy().into_owned();
        std::iter::once(program)
            .chain(self.args.iter().cloned())
            .collect()
    }
    /// The launcher as one row shows it: its words, shell-quoted, one after
    /// the next.
    pub fn line(&self) -> String {
        (self.words().iter())
            .map(|word| crate::text::shell_word(word))
            .collect::<Vec<_>>()
            .join(" ")
    }
    /// Whether a command it runs, as one last argument, may start with `-`:
    /// only when the argv ends in `--`, which ends a program's options. A
    /// shell reads a dash after `-c` as an option of its own, and `--` as
    /// the name of a script.
    pub fn takes_dash(&self) -> bool {
        matches!(self.args.last().map(String::as_str), Some("--"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argv_has_a_program_and_takes_a_dash_only_when_it_ends_in_dashes() {
        let parse = |argv: &[&str]| {
            Argv::try_from(argv.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        for bad in [&[][..], &[""], &["/bin/sh", "-c\0"]] {
            assert_eq!(parse(bad).unwrap_err().name(), "InvalidArgv");
        }
        for (argv, dash) in [
            (&["/bin/bash", "-c"][..], false),
            (&["ssh", "-T", "box", "--"], true),
            (&["ssh", "-T", "box"], false),
            (&["lh-telegram"], false),
            (&["sh", "--", "-c"], false),
        ] {
            assert_eq!(parse(argv).unwrap().takes_dash(), dash, "{argv:?}");
        }
    }
}
