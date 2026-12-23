//! What a client at a terminal tells beyond its screen: a ring, once for all
//! the clients of this machine, the person's own program for it, and the
//! command that brings the client back (OSC 7577, the Program Resume Protocol).
use super::{Invocation, config_path, state_dir};
use lh_core::{base64, time::Wall};
use lh_front::notify::Ring;
use lh_host::file::sha256;
use std::{
    ffi::OsStr,
    fmt::Write as _,
    fs::OpenOptions,
    io::{Read as _, Seek as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
};

const TOKEN: &str = "OSC7577_TOKEN";
static HELD: OnceLock<Option<String>> = OnceLock::new();

/// Takes the terminal's token out of the environment. Whoever holds it can
/// name a command the terminal will run by itself, so no shell of a model, no
/// daemon and no editor may inherit it. For `main`, before any thread.
pub fn take_token() {
    let token = std::env::var(TOKEN).ok().filter(|token| {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');

        (22..=64).contains(&token.len()) && token.bytes().all(plain)
    });
    // SAFETY: called first in `main`, while this is the only thread.
    unsafe { std::env::remove_var(TOKEN) };
    let _ = HELD.set(token);
}

/// The most bytes of a report that every terminal takes, and of its `argv`.
const REPORT: usize = 2048;
const WORDS: usize = 64;

/// The command that brings this client back, as the terminal holds it.
pub(super) struct Resume {
    token: String,
    pid: u32,
    cwd: String,
    /// What was last said: nothing, that there is none, or a command.
    said: Option<Option<Vec<String>>>,
}

impl Resume {
    /// Nothing where the terminal does not ask to be told.
    pub(super) fn here() -> Option<Self> {
        Some(Self {
            token: HELD.get()?.clone()?,
            pid: std::process::id(),
            cwd: std::env::current_dir().ok()?.to_str()?.to_owned(),
            said: None,
        })
    }

    /// The report that `argv` is the command now, or that there is none: only
    /// where it is not what was said last.
    pub(super) fn change(&mut self, argv: Option<Vec<String>>, now: Wall) -> Option<String> {
        if self.said.as_ref() == Some(&argv) || (self.said.is_none() && argv.is_none()) {
            return None;
        }
        let report = self.report(argv.as_deref(), now.millis() / 1000);

        self.said = Some(argv);
        Some(report)
    }

    /// The person left: nothing brings the client back.
    pub(super) fn clear(&mut self, now: Wall) -> Option<String> {
        self.change(None, now)
    }

    /// What was said may not stand: it is said again.
    pub(super) fn again(&mut self) {
        self.said = None;
    }

    fn report(&self, argv: Option<&[String]>, now: u64) -> String {
        let head = format!("pid={}:time={now}", self.pid);
        let encode = |text: &str| base64::standard(text.as_bytes());
        let command = argv
            .filter(|argv| argv.len() <= WORDS)
            .filter(|argv| {
                !argv
                    .iter()
                    .chain([&self.cwd])
                    .any(|word| word.contains(char::is_control))
            })
            .map(|argv| {
                let words: Vec<String> = argv.iter().map(|word| encode(word)).collect();

                self.signed(&format!(
                    "{head}:argv={}:cwd={}",
                    words.join(","),
                    encode(&self.cwd)
                ))
            })
            // With the escape that opens it and the two bytes that end it.
            .filter(|said| said.len() + 4 <= REPORT);

        // A command that cannot be said clears the one before it, which would
        // bring back something else.
        command.unwrap_or_else(|| self.signed(&format!("{head}:clear=1")))
    }

    fn signed(&self, body: &str) -> String {
        let digest = sha256(format!("{body}:{}", self.token).as_bytes());
        let mut mac = String::new();
        for byte in digest {
            let _ = write!(mac, "{byte:02x}");
        }

        format!("7577;{body}:mac={mac}")
    }
}

/// The command that opens `session` again from any environment: `reach` holds
/// the flags this client was given, and what lh found by a variable of this
/// environment is named beside them.
pub(super) fn argv(
    invocation: &Invocation<'_>,
    reach: Vec<String>,
    session: &str,
) -> Option<Vec<String>> {
    let program = std::env::args().next().filter(|name| name.contains('/'));
    let program = match program {
        Some(path) => lh_host::file::absolute(Path::new(&path))
            .ok()?
            .to_str()?
            .to_owned(),
        None => "lh".to_owned(),
    };
    let mut argv = vec![program];
    let set = |name: &str| std::env::var_os(name).is_some();
    let named = |flag: &str| reach.iter().any(|word| word == flag);

    if set("XDG_CONFIG_HOME") && !named("--config") {
        let path = config_path(invocation).ok().filter(|path| path.exists());

        if let Some(path) = path {
            argv.extend(["--config".to_owned(), path.to_str()?.to_owned()]);
        }
    }
    if set("XDG_STATE_HOME") && !named("--state-dir") && !invocation.has("host") {
        let dir = state_dir(invocation).ok()?;

        argv.extend(["--state-dir".to_owned(), dir.to_str()?.to_owned()]);
    }
    argv.extend(reach);
    argv.extend(["--session".to_owned(), session.to_owned()]);

    Some(argv)
}

/// How long one ring stands for every client of this machine that has it too.
const SAME_SECS: u64 = 15;

/// Whether `ring` is this client's to make: with many clients open, each
/// learns of a need at once, and one of them says it. Where it cannot be
/// known the ring is made: twice is better than never.
pub(super) fn first(state: &Path, ring: &Ring, now: Wall) -> bool {
    first_at(state, ring, now.millis() / 1000).unwrap_or(true)
}

fn first_at(state: &Path, ring: &Ring, now: u64) -> std::io::Result<bool> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state.join("rings"))?;
    file.lock()?;

    let digest = sha256(format!("{:?}\n{}", ring.session, ring.body).as_bytes());
    let mark: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut text = String::new();
    std::io::Read::by_ref(&mut file)
        .take(64 * 1024)
        .read_to_string(&mut text)?;

    let fresh = |line: &&str| {
        let at = line
            .split_once(' ')
            .and_then(|(at, _)| at.parse::<u64>().ok());

        at.is_some_and(|at| at <= now && now - at < SAME_SECS)
    };
    let mut lines: Vec<&str> = text.lines().filter(fresh).collect();
    if lines.iter().any(|line| line.ends_with(&mark)) {
        return Ok(false);
    }

    let own = format!("{now} {mark}");
    lines.push(&own);
    file.set_len(0)?;
    file.rewind()?;
    file.write_all((lines.join("\n") + "\n").as_bytes())?;

    Ok(true)
}

/// Runs the person's own program for `ring`, and does not wait for it.
pub(super) fn run(command: &[String], ring: &Ring) -> Result<(), String> {
    let Some((program, args)) = command.split_first() else {
        return Ok(());
    };
    let mut child = Command::new(OsStr::new(program))
        .args(args)
        .args([word(&ring.title), word(&ring.body)])
        .env("LH_SESSION", ring.session.as_deref().unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("notify: could not run {program}: {error}"))?;

    // Someone has to hear it end, or it stays a zombie as long as the client.
    let _ = std::thread::Builder::new()
        .name("notify".into())
        .spawn(move || child.wait());
    Ok(())
}

/// `text` as one argument that is never an option: a model's words are no
/// flags of the person's program.
fn word(text: &str) -> String {
    let text: String = text.chars().filter(|ch| !ch.is_control()).collect();

    match text.starts_with('-') {
        true => format!(" {text}"),
        false => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Wall = Wall::from_millis(0);

    fn resume(cwd: &str) -> Resume {
        Resume {
            token: "dummy-token-replace-me".into(),
            pid: 74877,
            cwd: cwd.into(),
            said: None,
        }
    }

    /// The specification's own reports, with their real hashes.
    #[test]
    fn a_report_is_the_one_the_specification_states() {
        let resume = resume("/home/user/src/project");

        assert_eq!(
            resume.report(Some(&["lazygit".into()]), 1_795_543_200),
            "7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1"
        );
        let clear = "7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";
        assert_eq!(resume.report(None, 1_795_543_200), clear);

        // What cannot be said clears what was.
        for argv in [
            vec!["lh".to_owned(), "a\nb".into()],
            vec!["lh".to_owned(), "x".repeat(4096)],
            vec!["lh".to_owned(); 65],
        ] {
            assert_eq!(resume.report(Some(&argv), 1_795_543_200), clear);
        }
    }

    #[test]
    fn a_command_is_said_when_it_changes_and_when_the_terminal_comes_back() {
        let mut resume = resume("/");
        let one = Some(vec!["lh".to_owned(), "--session".into(), "a".into()]);

        assert_eq!(resume.change(None, NOW), None, "nothing was ever said");
        assert!(resume.change(one.clone(), NOW).is_some());
        assert_eq!(resume.change(one.clone(), NOW), None);
        resume.again();
        assert!(resume.change(one, NOW).is_some());
        assert!(
            resume
                .clear(NOW)
                .is_some_and(|said| said.contains("clear=1"))
        );
        assert_eq!(resume.clear(NOW), None);
    }

    #[test]
    fn one_need_rings_once_on_this_machine() {
        let dir = std::env::temp_dir().join(format!("lh-rings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ring = |session: &str, title: &str| Ring {
            session: Some(session.into()),
            title: title.into(),
            body: "asks you".into(),
        };

        assert!(first_at(&dir, &ring("a", "one"), 100).unwrap());
        assert!(!first_at(&dir, &ring("a", "as another client calls it"), 101).unwrap());
        assert!(first_at(&dir, &ring("b", "one"), 101).unwrap());
        assert!(first_at(&dir, &ring("a", "one"), 100 + SAME_SECS).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_models_words_are_no_option_of_the_persons_program() {
        assert_eq!(word("--exec=x"), " --exec=x");
        assert_eq!(word("fix\nlogin"), "fixlogin");
    }
}
