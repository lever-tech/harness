//! A program and its arguments, as a config names an MCP server or a session
//! keeps its shell. Resolving and running one is the host's.
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize, Serializer};
use std::path::PathBuf;

/// Bytes of a shell's whole text, as a session record keeps it.
pub const LAUNCHER_LIMIT: usize = 4096;
/// A program and its arguments, as a config names an MCP server or a session
/// keeps the shell its commands run through, such as `["bash", "-c"]` or
/// `["ssh", "-T", "host"]`. The program is never empty, and no part holds a
/// NUL.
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
    pub(crate) fn bytes(&self) -> usize {
        self.program.as_os_str().len() + (self.args.iter()).map(String::len).sum::<usize>()
    }
    pub fn words(&self) -> Vec<String> {
        let program = self.program.to_string_lossy().into_owned();
        std::iter::once(program)
            .chain(self.args.iter().cloned())
            .collect()
    }
    /// The shell `text` names: one word per line, empty lines dropped, one a
    /// session can keep.
    pub fn read(text: &str) -> Result<Self> {
        let words: Vec<String> = (text.lines())
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        let argv = Self::try_from(words)?;
        argv.shell()?;
        Ok(argv)
    }
    /// Whether a session can keep it as its shell: no empty program, no NUL,
    /// at most `LAUNCHER_LIMIT` bytes, and a program named by path named
    /// absolute and plain: no `.` or `..` part, no doubled or trailing `/`.
    pub fn shell(&self) -> Result<()> {
        use std::path::Component;
        self.validate()?;
        let program = &self.program;
        let plain = || {
            program.is_absolute()
                && (program.components())
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
                && program.components().collect::<PathBuf>().as_os_str() == program.as_os_str()
        };
        if self.bytes() > LAUNCHER_LIMIT || (program.to_str().unwrap().contains('/') && !plain()) {
            return Err(Error::new("InvalidArgv"));
        }
        Ok(())
    }
    /// The shell as one row shows it: its words, shell-quoted, in order.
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

/// One of a session's shells: the name of its tool, and what the tool's
/// commands run through, each as the last argument.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    pub name: String,
    pub launcher: Argv,
}

/// The name of the one shell of a profile that names none.
pub const SHELL_NAME: &str = "shell";

/// The shells a profile may have at most: each is a tool, whose own
/// description every request carries.
pub const SHELL_LIMIT: usize = 16;

/// Whether a session can keep `shells`: at most `SHELL_LIMIT`, each under
/// a name of its own, with a launcher it can keep. It may have none.
pub fn kept(shells: &[Shell]) -> bool {
    let named = |shell: &Shell| crate::conversation::shell_named(&shell.name);
    let once = |(index, shell): (usize, &Shell)| {
        (shells[..index].iter()).all(|other| other.name != shell.name)
    };

    shells.len() <= SHELL_LIMIT
        && shells.iter().all(named)
        && shells.iter().enumerate().all(once)
        && shells.iter().all(|shell| shell.launcher.shell().is_ok())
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

    #[test]
    fn a_session_keeps_up_to_sixteen_shells_each_under_its_own_name() {
        let shell = |name: &str, program: &str| Shell {
            name: name.into(),
            launcher: Argv::try_from(vec![program.to_owned(), "-c".to_owned()]).unwrap(),
        };
        let many =
            |n: usize| -> Vec<Shell> { (0..n).map(|i| shell(&format!("s{i}"), "sh")).collect() };

        assert!(kept(&[shell("shell", "sh"), shell("db", "psql")]));
        assert!(kept(&many(SHELL_LIMIT)));
        assert!(kept(&[]));

        for bad in [
            many(SHELL_LIMIT + 1),
            vec![shell("db", "sh"), shell("db", "psql")],
            vec![shell("mcp", "sh")],
            vec![shell("agent", "sh")],
            vec![shell("a b", "sh")],
            vec![shell("sh", "./relative")],
            vec![shell("sh", &"s".repeat(LAUNCHER_LIMIT + 1))],
        ] {
            assert!(!kept(&bad), "{bad:?}");
        }
    }

    #[test]
    fn a_shell_reads_one_word_per_line() {
        let argv = |words: &[&str]| {
            Argv::try_from(words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>()).unwrap()
        };
        // A word may hold a space or a quote: a line ends only at a newline.
        for words in [
            &["/bin/sh", "-c"][..],
            &["ssh", "-T", "box 1"][..],
            &["sh", "-c", "cd /srv && exec \"$@\"", "sh", "bash", "-c"][..],
        ] {
            let text = words.join("\n");
            assert_eq!(text.lines().collect::<Vec<_>>(), words);
            assert_eq!(Argv::read(&text).unwrap(), argv(words));
        }
        // Empty lines are dropped, as a trailing newline leaves one.
        let read = Argv::read("env\n\n-C\n/srv\n").unwrap();
        assert_eq!(read, argv(&["env", "-C", "/srv"]));
        // No program, a NUL, and more bytes than a record keeps are refused.
        for bad in ["", "\n\n", "/bin/sh\nbad\0arg", "/bin/sh\n"] {
            assert_eq!(Argv::read(bad).is_ok(), bad == "/bin/sh\n", "{bad:?}");
        }
        let long = |n| format!("/bin/sh\n{}", "a".repeat(n));
        assert_eq!(
            Argv::read(&long(LAUNCHER_LIMIT)).unwrap_err().name(),
            "InvalidArgv"
        );
        assert!(Argv::read(&long(LAUNCHER_LIMIT - 8)).is_ok());
    }
}
