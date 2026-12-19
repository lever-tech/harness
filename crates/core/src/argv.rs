//! A program and its arguments, as a config names an MCP server or a session
//! keeps its shell. Resolving and running one is the host's.
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Bytes of a shell's whole text, as a session record keeps it.
pub const LAUNCHER_LIMIT: usize = 4096;
/// Variables a shell's environment may name at most.
pub const ENV_LIMIT: usize = 64;
/// Bytes of a shell's environment, keys and values together.
pub const ENV_BYTES_LIMIT: usize = 16384;
/// Seconds a shell's command may take when neither its call nor the profile's
/// shell names one.
pub const SHELL_TIMEOUT_S: u32 = 60;
/// Bytes of a shell's output the model reads when neither its call nor the
/// profile's shell names one.
pub const SHELL_OUTPUT_BYTES: u32 = 32768;
/// What a shell reads where its `{input}` is: its command, mid-argv.
pub const INPUT: &str = "{input}";
/// A word of a shell's argv that reads as the id of the session a command
/// runs for, when it runs: a wrapper keys what it keeps per session on it.
pub const SESSION: &str = "$session";
/// A program and its arguments, as a config names an MCP server or a session
/// keeps the shell its commands run through, such as `["bash", "-c"]` or
/// `["ssh", "-T", "host"]`. Made only by `new`: the program is text and never
/// empty, and no part holds a NUL.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Vec<String>")]
pub struct Argv {
    program: PathBuf,
    args: Vec<String>,
}
impl TryFrom<Vec<String>> for Argv {
    type Error = Error;
    fn try_from(mut argv: Vec<String>) -> Result<Self> {
        if argv.is_empty() {
            return Err(Error::new("InvalidArgv"));
        }
        let program = argv.remove(0).into();
        Self::new(program, argv)
    }
}
impl Serialize for Argv {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}
impl Argv {
    pub fn new(program: PathBuf, args: Vec<String>) -> Result<Self> {
        named(&program)?;
        if args.iter().any(|arg| arg.contains('\0')) {
            return Err(Error::new("InvalidArgv"));
        }
        Ok(Self { program, args })
    }
    pub fn program(&self) -> &Path {
        &self.program
    }
    pub fn args(&self) -> &[String] {
        &self.args
    }
    /// The same arguments run through another program, checked as the first
    /// was. A refused one leaves the argv as it is.
    pub fn set_program(&mut self, program: PathBuf) -> Result<()> {
        named(&program)?;
        self.program = program;
        Ok(())
    }
    /// The program as the text it was made from.
    fn text(&self) -> &str {
        (self.program.to_str()).expect("an argv is made from a program that is text")
    }
    fn iter(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.text()).chain(self.args.iter().map(String::as_str))
    }
    pub(crate) fn bytes(&self) -> usize {
        self.iter().map(str::len).sum()
    }
    pub fn words(&self) -> Vec<String> {
        self.iter().map(str::to_owned).collect()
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
        let program = &self.program;
        let plain = || {
            program.is_absolute()
                && (program.components())
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
                && program.components().collect::<PathBuf>().as_os_str() == program.as_os_str()
        };
        if self.bytes() > LAUNCHER_LIMIT || (self.text().contains('/') && !plain()) {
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
    /// The argv a command of the session `id` runs through: each whole word
    /// `$session` is that id. The session keeps the word, not the id, so a
    /// copy of it runs as itself.
    pub fn for_session(&self, id: &str) -> Self {
        let word = |arg: &String| match arg == SESSION {
            true => id.to_owned(),
            false => arg.clone(),
        };

        Self {
            program: self.program.clone(),
            args: self.args.iter().map(word).collect(),
        }
    }
    /// Whether a command it runs, as one last argument, may start with `-`:
    /// only when the argv ends in `--`, which ends a program's options. A
    /// shell reads a dash after `-c` as an option of its own, and `--` as
    /// the name of a script.
    pub fn takes_dash(&self) -> bool {
        matches!(self.args.last().map(String::as_str), Some("--"))
    }
}

/// Whether `program` can be an argv's: text, not empty, and without a NUL.
fn named(program: &Path) -> Result<()> {
    match program.to_str() {
        Some(text) if !text.is_empty() && !text.contains('\0') => Ok(()),
        _ => Err(Error::new("InvalidArgv")),
    }
}

/// Where a shell takes a command: as its launcher's last argument, or on its
/// stdin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InputMode {
    /// The command is the last argument, as `bash -c` reads it.
    #[default]
    Arg,
    /// The command is written to the shell's stdin, so `bash` alone runs it.
    Stdin,
}
impl InputMode {
    /// Whether the command is the launcher's last argument. A shell reading
    /// stdin would take that argument as an option of its own, or as the name
    /// of a script.
    pub fn is_arg(&self) -> bool {
        *self == Self::Arg
    }
}

/// One of a session's shells: the name of its tool, what the tool's commands
/// run through, and where and how they run.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    pub name: String,
    pub launcher: Argv,
    /// The directory every command of the shell runs in; the host's own when
    /// it names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Where the command goes: the launcher's last argument, unless the shell
    /// reads its stdin.
    #[serde(default, skip_serializing_if = "InputMode::is_arg")]
    pub input: InputMode,
    /// Variables the shell's commands get besides lh's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}
impl Shell {
    /// The shell as one row shows it: its launcher's line, then the directory
    /// it runs in and what reads the command. `home` is the directory the host
    /// that runs it calls home, shown as `~`.
    pub fn display(&self, home: Option<&Path>) -> String {
        let mut line = self.through(home);

        if self.input == InputMode::Stdin {
            line.push_str(" (stdin)");
        }

        line
    }
    /// What its commands run through: its launcher's line, then the
    /// directory it runs in.
    pub fn through(&self, home: Option<&Path>) -> String {
        let mut line = self.launcher.line();

        if let Some(cwd) = &self.cwd {
            line.push_str(&format!(" (cwd: {})", crate::path::shown(cwd, home)));
        }

        line
    }
}

/// The name of the one shell of a profile that names none.
pub const SHELL_NAME: &str = "shell";

/// The shells a profile may have at most: each is a tool, whose own
/// description every request carries.
pub const SHELL_LIMIT: usize = 16;

/// Whether a session can keep `shells`: at most `SHELL_LIMIT`, each under
/// a name of its own, with a launcher, a directory and an environment it can
/// keep. It may have none.
pub fn kept(shells: &[Shell]) -> bool {
    let named = |shell: &Shell| crate::conversation::shell_named(&shell.name);
    let once = |(index, shell): (usize, &Shell)| {
        (shells[..index].iter()).all(|other| other.name != shell.name)
    };
    let sound = |shell: &Shell| {
        shell.launcher.shell().is_ok() && cwd_kept(&shell.cwd) && env_kept(&shell.env)
    };

    shells.len() <= SHELL_LIMIT
        && shells.iter().all(named)
        && shells.iter().enumerate().all(once)
        && shells.iter().all(sound)
}

/// Whether a session can keep a shell's directory: absolute, plain text, no
/// NUL, and at most `LAUNCHER_LIMIT` bytes.
fn cwd_kept(cwd: &Option<PathBuf>) -> bool {
    let Some(path) = cwd else {
        return true;
    };
    let plain = path.to_str().is_some_and(|text| !text.contains('\0'));

    path.is_absolute() && plain && path.as_os_str().len() <= LAUNCHER_LIMIT
}

/// Whether a config or a session can keep a shell's environment: at most
/// `ENV_LIMIT` variables, `ENV_BYTES_LIMIT` bytes of both together, each with a
/// name that is not empty and holds no `=` or NUL, and a value that holds no
/// NUL.
pub fn env_kept(env: &BTreeMap<String, String>) -> bool {
    let named = |key: &String| !key.is_empty() && !key.contains('=') && !key.contains('\0');
    let plain = |value: &String| !value.contains('\0');
    let bytes = (env.iter())
        .map(|(key, value)| key.len() + value.len())
        .sum::<usize>();

    env.len() <= ENV_LIMIT
        && bytes <= ENV_BYTES_LIMIT
        && env.iter().all(|(key, value)| named(key) && plain(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_word_session_reads_as_the_id_and_nothing_else_changes() {
        let words = [
            "my-box",
            "$session",
            "--name=$session",
            "$sessions",
            "{input}",
        ];
        let argv = Argv::try_from(words.map(str::to_owned).to_vec()).unwrap();

        let run = argv.for_session("044x7q53/scout");

        assert_eq!(
            run.words(),
            [
                "my-box",
                "044x7q53/scout",
                "--name=$session",
                "$sessions",
                "{input}"
            ]
        );
        // What the session keeps is untouched.
        assert_eq!(argv.args()[0], "$session");
    }

    #[test]
    fn an_argv_has_a_program_and_takes_a_dash_only_when_it_ends_in_dashes() {
        let parse = |argv: &[&str]| {
            Argv::try_from(argv.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        for bad in [&[][..], &[""], &["sh\0"], &["/bin/sh", "-c\0"]] {
            assert_eq!(parse(bad).unwrap_err().name(), "InvalidArgv");
        }
        // Another program is checked as the first was, and a refused one
        // changes nothing.
        let mut argv = parse(&["sh", "-c"]).unwrap();
        for bad in ["", "sh\0"] {
            assert_eq!(
                argv.set_program(bad.into()).unwrap_err().name(),
                "InvalidArgv"
            );
            assert_eq!(argv.words(), ["sh", "-c"]);
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bytes = std::ffi::OsString::from_vec(vec![b'/', 0xff]);
            assert!(argv.set_program(bytes.clone().into()).is_err());
            assert!(Argv::new(bytes.into(), Vec::new()).is_err());
        }
        argv.set_program("/bin/sh".into()).unwrap();
        assert_eq!(argv.words(), ["/bin/sh", "-c"]);
        assert_eq!(serde_json::to_string(&argv).unwrap(), r#"["/bin/sh","-c"]"#);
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
            cwd: None,
            input: InputMode::Arg,
            env: BTreeMap::new(),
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

    /// A shell named `db` running `psql`, with what the test gives it.
    fn shell(cwd: Option<&str>, input: InputMode, env: &[(&str, &str)]) -> Shell {
        let env = (env.iter())
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>();

        Shell {
            name: "db".into(),
            launcher: Argv::try_from(vec!["psql".to_owned()]).unwrap(),
            cwd: cwd.map(Into::into),
            input,
            env,
        }
    }

    #[test]
    fn a_shell_takes_its_command_as_an_argument_unless_it_reads_stdin() {
        assert_eq!(InputMode::default(), InputMode::Arg);
        assert!(InputMode::Arg.is_arg());
        assert!(!InputMode::Stdin.is_arg());
        // One lowercase word, so a record and a config read the same.
        assert_eq!(serde_json::to_string(&InputMode::Arg).unwrap(), "\"arg\"");
        assert_eq!(
            serde_json::to_string(&InputMode::Stdin).unwrap(),
            "\"stdin\""
        );
        for (text, mode) in [("\"arg\"", InputMode::Arg), ("\"stdin\"", InputMode::Stdin)] {
            assert_eq!(serde_json::from_str::<InputMode>(text).unwrap(), mode);
        }
        for bad in ["\"Stdin\"", "\"command\"", "\"\""] {
            assert!(serde_json::from_str::<InputMode>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_shell_writes_only_what_it_adds_and_reads_it_back() {
        let plain = shell(None, InputMode::Arg, &[]);
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"name": "db", "launcher": ["psql"]})
        );

        let full = shell(Some("/srv/db"), InputMode::Stdin, &[("PGDATABASE", "srv")]);
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "db",
                "launcher": ["psql"],
                "cwd": "/srv/db",
                "input": "stdin",
                "env": {"PGDATABASE": "srv"},
            })
        );
        assert_eq!(serde_json::from_value::<Shell>(json).unwrap(), full);
        assert_eq!(
            serde_json::from_value::<Shell>(serde_json::to_value(&plain).unwrap()).unwrap(),
            plain
        );
    }

    #[test]
    fn a_shell_shows_its_launcher_then_where_it_runs_and_what_reads_the_command() {
        let shell = |cwd: Option<&str>, input: InputMode| {
            let mut shell = shell(cwd, input, &[]);
            shell.launcher = Argv::try_from(vec!["/bin/bash".to_owned(), "-c".to_owned()]).unwrap();

            shell
        };

        assert_eq!(shell(None, InputMode::Arg).display(None), "/bin/bash -c");
        assert_eq!(
            shell(Some("/srv"), InputMode::Arg).display(None),
            "/bin/bash -c (cwd: /srv)"
        );
        assert_eq!(
            shell(None, InputMode::Stdin).display(None),
            "/bin/bash -c (stdin)"
        );
        assert_eq!(
            shell(Some("/srv/a b"), InputMode::Stdin).display(None),
            "/bin/bash -c (cwd: /srv/a b) (stdin)"
        );
        assert_eq!(
            shell(Some("/home/user/a"), InputMode::Arg).display(Some(Path::new("/home/user"))),
            "/bin/bash -c (cwd: ~/a)"
        );
    }

    #[test]
    fn a_shell_keeps_an_absolute_directory_and_a_plain_bounded_environment() {
        let good = |shell: Shell| assert!(kept(std::slice::from_ref(&shell)), "{shell:?}");
        let bad = |shell: Shell| assert!(!kept(std::slice::from_ref(&shell)), "{shell:?}");

        good(shell(None, InputMode::Arg, &[]));
        good(shell(Some("/"), InputMode::Stdin, &[("PGDATABASE", "srv")]));
        good(shell(
            Some(&format!("/{}", "a".repeat(LAUNCHER_LIMIT - 1))),
            InputMode::Arg,
            &[],
        ));

        // A directory is absolute, plain text, no NUL, and bounded.
        for cwd in [
            "srv",
            "./srv",
            "/srv/a\0b",
            &format!("/{}", "a".repeat(LAUNCHER_LIMIT)),
        ] {
            bad(shell(Some(cwd), InputMode::Arg, &[]));
        }

        // A variable has a name, holds no `=` or NUL, and its bytes are
        // bounded, counting keys and values together.
        for env in [
            &[("", "value")][..],
            &[("PG=DATABASE", "srv")][..],
            &[("PGDATA\0BASE", "srv")][..],
            &[("PGDATABASE", "s\0rv")][..],
        ] {
            bad(shell(Some("/srv"), InputMode::Arg, env));
        }

        let sized = |bytes: usize| -> Shell {
            let value = "v".repeat(bytes - 1);
            shell(Some("/srv"), InputMode::Arg, &[("K", &value)])
        };
        good(sized(ENV_BYTES_LIMIT));
        bad(sized(ENV_BYTES_LIMIT + 1));

        let counted = |n: usize| -> Shell {
            let mut shell = shell(Some("/srv"), InputMode::Arg, &[]);
            shell.env = (0..n).map(|i| (format!("V{i}"), String::new())).collect();

            shell
        };
        good(counted(ENV_LIMIT));
        bad(counted(ENV_LIMIT + 1));
    }
}
