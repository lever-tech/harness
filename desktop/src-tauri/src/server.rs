//! The server this window is, when the person's ricing names none: a
//! `lh serve` of this machine's, which this app starts with the window and
//! ends with it.
//!
//! `lh serve` is a pipe to the `lh daemon` every client of this machine
//! shares — it connects to the owner already running, or starts one — so the
//! sessions this window shows are the terminal's and the browser tab's, live,
//! because there is one owner and it was already there. What this app owns is
//! one `lh serve` and nothing else: the daemon outlives every window, and a
//! terminal's session is still living in it when the last one closes.
//!
//! It listens on `127.0.0.1:0`: a port the kernel picks, so two windows and a
//! dozen runs never contend for one, and a key in the path keeps the machine's
//! other users and the browser's other pages out.

use std::{
    ffi::OsString,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

/// Where the managed server listens: a port of this machine's, of the
/// kernel's choosing.
const LISTEN: &str = "127.0.0.1:0";

/// How long `lh serve` has to say where it listens. It binds and prints before
/// it takes anyone, so this is a startup that hung rather than a slow one.
const STARTUP: Duration = Duration::from_secs(10);

/// The directories a checkout of this repository puts its build of `lh` in,
/// nearest first.
const BUILDS: [&str; 2] = ["debug", "release"];

/// How far above this app's own binary a checkout's root can be: the app is
/// built into `desktop/src-tauri/target/debug`, which is four below it.
const CLIMB: usize = 4;

/// The lines of the server's own error stream kept for a startup that failed:
/// enough for what it says, and not the whole of a log.
const KEPT: usize = 16;

/// The name of the program this app starts: `lh`, and `lh.exe` where a program
/// says so.
fn name() -> String {
    format!("lh{}", std::env::consts::EXE_SUFFIX)
}

/// The `lh` this app starts, in the order a machine says where it is: `LH_BIN`,
/// the `lh` beside this app, the one a checkout of this repository built, and
/// the one on `PATH`. `None` where the machine has none, and the window then
/// opens without a server, as it does without a ricing.
pub fn binary() -> Option<PathBuf> {
    resolve(
        std::env::var_os("LH_BIN"),
        std::env::current_exe().ok().as_deref(),
        option_env!("CARGO_MANIFEST_DIR").map(Path::new),
        std::env::var_os("PATH"),
    )
}

/// The same rule with the machine handed in, so a test can say which.
fn resolve(
    asked: Option<OsString>,
    exe: Option<&Path>,
    manifest: Option<&Path>,
    path: Option<OsString>,
) -> Option<PathBuf> {
    // What the machine says outright, and nothing else is looked at: a person
    // who names a binary meant that one, even if it is not there yet.
    if let Some(bin) = asked
        .map(PathBuf::from)
        .filter(|bin| !bin.as_os_str().is_empty())
    {
        return Some(bin);
    }

    // A bundle carries both: the app, and the `lh` beside it.
    let beside = exe.and_then(Path::parent).map(|dir| dir.join(name()));

    // A checkout's own build, which is what `cargo run --manifest-path
    // desktop/src-tauri/Cargo.toml` is: the app's manifest directory is two
    // below the root, and its own binary four.
    let builds = |root: &Path| BUILDS.map(move |build| root.join("target").join(build));

    let roots = manifest
        .map(|dir| dir.join("..").join(".."))
        .into_iter()
        .chain(
            exe.and_then(Path::parent)
                .into_iter()
                .flat_map(|dir| dir.ancestors().take(CLIMB + 1).map(Path::to_path_buf)),
        );

    let built = roots
        .flat_map(|root| builds(&root))
        .map(|dir| dir.join(name()));

    beside
        .into_iter()
        .chain(built)
        .find(|bin| runnable(bin))
        .or_else(|| on_path(path, &name()))
}

/// Whether `path` is a file this machine can run: the executable bit is what a
/// `cargo build` sets and what a directory does not have.
fn runnable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };

    if !meta.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    true
}

/// Where `PATH` says a program is: the first directory holding one this machine
/// can run, in the order the directories are given. An empty entry is no
/// directory, and the working directory is never one of them.
fn on_path(path: Option<OsString>, name: &str) -> Option<PathBuf> {
    std::env::split_paths(&path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|bin| runnable(bin))
}

/// The address `lh serve` prints, and nothing else it might say: one `http` URL
/// of a loopback port, with the key it admits by in the path. A line that is
/// not one is another line of the server's own, and not an error.
pub fn address(line: &str) -> Option<String> {
    let url = tauri::Url::parse(line.trim()).ok()?;

    if url.scheme() != "http" {
        return None;
    }

    if !matches!(url.host_str()?, "127.0.0.1" | "localhost" | "[::1]") || url.port().is_none() {
        return None;
    }

    // The key is what admits the page, and it is the whole of the path: an
    // address without one is a socket's or a proxy's, and not one this app
    // opens.
    let key = url.path().trim_matches('/');

    if key.is_empty() || key.contains('/') {
        return None;
    }

    Some(url.to_string())
}

/// The `lh serve` this app started, and the address it said it is at.
#[derive(Debug)]
pub struct Managed {
    child: Child,
    bin: PathBuf,
    url: String,
}

impl Managed {
    /// Starts `lh serve` on a port of the kernel's choosing, and waits for it to
    /// say the address it is at. An error names what was tried and what was
    /// found: no `lh` on this machine, one that ended before it printed, or one
    /// that said nothing within `STARTUP`.
    pub fn start() -> Result<Self, String> {
        let bin = binary().ok_or_else(|| {
            format!(
                "no `{}` on this machine: set LH_BIN, or put one on PATH",
                name()
            )
        })?;

        Self::at(&bin)
    }

    /// The same for a named binary.
    pub fn at(bin: &Path) -> Result<Self, String> {
        Self::within(bin, STARTUP)
    }

    /// The same, with the startup's own bound: a test does not wait ten
    /// seconds to see what one that never answers is told.
    fn within(bin: &Path, within: Duration) -> Result<Self, String> {
        let mut child = Command::new(bin)
            .args(["serve", "--listen", LISTEN])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("starting {}: {error}", bin.display()))?;

        let (said, kept) = pipes(&mut child);

        match listening(&said, Instant::now() + within) {
            Ok(url) => Ok(Self {
                child,
                bin: bin.to_owned(),
                url,
            }),
            Err(why) => {
                let _ = child.kill();
                let _ = child.wait();

                let told = tail(&kept);

                Err(match told.is_empty() {
                    true => why,
                    false => format!("{why}: {told}"),
                })
            }
        }
    }

    /// The binary this app started, as it was found.
    pub fn bin(&self) -> &Path {
        &self.bin
    }

    /// Where it listens, as it said: the address the page is opened on.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Ends it, and reaps it. What it is a pipe to is not touched: the daemon
    /// is every client's, and a terminal's session is still living in it.
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the server said of itself on its error stream, kept for the one failure
/// worth reading it for.
type Kept = Arc<Mutex<Vec<String>>>;

/// The child's two streams, read as they are said: its address is one line of
/// its own on stdout, and what it says on stderr is kept for a startup that
/// failed. Both are read to their end, so neither can fill and stall the child.
fn pipes(child: &mut Child) -> (mpsc::Receiver<String>, Kept) {
    let out = child
        .stdout
        .take()
        .expect("a stdout pipe this app asked for");
    let err = child
        .stderr
        .take()
        .expect("a stderr pipe this app asked for");

    let kept: Kept = Arc::default();
    let (said, told) = mpsc::channel();

    thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { return };

            if said.send(line).is_err() {
                return;
            }
        }
    });

    let mine = Arc::clone(&kept);

    thread::spawn(move || {
        for line in BufReader::new(err).lines() {
            let Ok(line) = line else { return };

            let mut kept = mine.lock().unwrap_or_else(PoisonError::into_inner);

            kept.push(line);

            let over = kept.len().saturating_sub(KEPT);

            kept.drain(..over);
        }
    });

    (told, kept)
}

/// The address the child says it listens at, read from its own lines until
/// `until`.
fn listening(said: &mpsc::Receiver<String>, until: Instant) -> Result<String, String> {
    loop {
        let left = until.saturating_duration_since(Instant::now());

        match said.recv_timeout(left) {
            Ok(line) => {
                if let Some(address) = address(&line) {
                    return Ok(address);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!("it said no address within {}s", STARTUP.as_secs()));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("it ended before it said an address".to_owned());
            }
        }
    }
}

/// What the child said of itself, in the words it said it in.
fn tail(kept: &Kept) -> String {
    kept.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    /// A directory of this test's own, gone when the test is.
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static NEXT: AtomicUsize = AtomicUsize::new(0);

            let path = std::env::temp_dir().join(format!(
                "lever-harness-desktop-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));

            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("a directory of this test's own");

            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// A file at `name` under this directory, runnable where `mode` says so.
        fn file(&self, name: &str, body: &str, runnable: bool) -> PathBuf {
            let _held = programs();

            let path = self.0.join(name);

            fs::create_dir_all(path.parent().expect("a file has a directory"))
                .expect("the file's directory");
            fs::write(&path, body).expect("a file");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                let mode = if runnable { 0o755 } else { 0o644 };

                fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                    .expect("the file's mode");
            }

            #[cfg(not(unix))]
            let _ = runnable;

            path
        }

        /// A stand-in for `lh`: a script that is handed `serve --listen …` and
        /// answers as one does.
        fn server(&self, body: &str) -> PathBuf {
            self.file(&name(), &format!("#!/bin/sh\n{body}\n"), true)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// One test at a time writes a program or starts one. `fork` copies the
    /// whole table of descriptors, so a program another thread is still writing
    /// reaches its child open for writing, and that child's `exec` fails
    /// `ETXTBSY` — a race of the kernel's, and this lock is the whole of the
    /// fix: nothing is open for writing when anything forks.
    fn programs() -> std::sync::MutexGuard<'static, ()> {
        static PROGRAMS: Mutex<()> = Mutex::new(());

        PROGRAMS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A managed server for `bin`, started under that lock.
    fn started(bin: &Path) -> Result<Managed, String> {
        let _held = programs();

        Managed::at(bin)
    }

    /// The same, with a bound of the test's own.
    fn bounded(bin: &Path, within: Duration) -> Result<Managed, String> {
        let _held = programs();

        Managed::within(bin, within)
    }

    /// Whether `pid` is still a process this machine has: a reaped child is
    /// gone from here, and one left behind is not.
    #[cfg(target_os = "linux")]
    fn alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    /// A process that says nothing and lives until it is ended.
    fn sleeping() -> Managed {
        let _held = programs();

        let child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("a process to end");

        Managed {
            child,
            bin: PathBuf::from("sleep"),
            url: String::new(),
        }
    }

    #[test]
    fn what_the_machine_names_is_the_one_started() {
        let bin = resolve(
            Some(OsString::from("/somewhere/else/lh")),
            Some(Path::new("/app/lever-harness-desktop")),
            Some(Path::new("/checkout/desktop/src-tauri")),
            Some(OsString::from("/usr/bin")),
        );

        // Named, and not checked: a person who names a binary meant that one.
        assert_eq!(bin, Some(PathBuf::from("/somewhere/else/lh")));
    }

    #[test]
    fn an_empty_name_is_no_name() {
        let temp = Temp::new();
        let beside = temp.file(&name(), "#!/bin/sh\n", true);

        let bin = resolve(
            Some(OsString::new()),
            Some(&temp.path().join("lever-harness-desktop")),
            None,
            None,
        );

        assert_eq!(bin, Some(beside), "the one beside the app answered");
    }

    #[test]
    fn the_one_beside_the_app_comes_before_a_checkouts_own() {
        let temp = Temp::new();
        let beside = temp.file(&name(), "#!/bin/sh\n", true);

        // The checkout's build is one this test made, and beside it, and the
        // one beside the app is still the one started.
        let built = temp.path().join("target").join("debug").join(name());

        fs::create_dir_all(built.parent().expect("a build's directory"))
            .expect("the build's directory");
        temp.file("target/debug/lh", "#!/bin/sh\n", true);

        let bin = resolve(
            None,
            Some(&temp.path().join("lever-harness-desktop")),
            Some(temp.path()),
            None,
        );

        assert_eq!(bin, Some(beside), "a bundle is not a checkout");
        assert!(
            runnable(&built),
            "and the checkout's own is there to be found"
        );
    }

    #[test]
    fn a_checkout_found_by_its_manifest_is_the_one_started() {
        let temp = Temp::new();
        // The manifest directory is `desktop/src-tauri`, and the build is two
        // above it: this test makes the app's own directory three deep.
        let manifest = temp.path().join("desktop").join("src-tauri");
        fs::create_dir_all(&manifest).expect("the manifest's directory");
        let built = temp.path().join("target").join("debug").join(name());

        fs::create_dir_all(built.parent().expect("a build's directory"))
            .expect("the build's directory");
        fs::write(&built, "#!/bin/sh\n").expect("a build");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&built, fs::Permissions::from_mode(0o755)).expect("a build's mode");
        }

        let bin = resolve(
            None,
            Some(
                &manifest
                    .join("target")
                    .join("debug")
                    .join("lever-harness-desktop"),
            ),
            Some(&manifest),
            None,
        );

        // The address is the manifest's, `../..` and all: it is the file that
        // is asked for, not a path with the detour taken out of it.
        let found = fs::canonicalize(bin.expect("the checkout's own build")).expect("a file");
        let wanted = fs::canonicalize(&built).expect("a file");

        assert_eq!(found, wanted);
    }

    #[test]
    fn a_release_build_answers_where_no_debug_one_does() {
        let temp = Temp::new();
        let manifest = temp.path().join("desktop").join("src-tauri");
        let built = temp.path().join("target").join("release").join(name());

        fs::create_dir_all(built.parent().expect("a build's directory"))
            .expect("the build's directory");
        fs::write(&built, "#!/bin/sh\n").expect("a build");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&built, fs::Permissions::from_mode(0o755)).expect("a build's mode");
        }

        let bin = resolve(
            None,
            Some(&manifest.join("lever-harness-desktop")),
            Some(&manifest),
            None,
        );

        assert_eq!(bin, Some(built), "release, when there is no debug");
    }

    #[test]
    fn a_file_that_is_no_program_is_no_binary() {
        let temp = Temp::new();
        // Beside the app, and not runnable: what a checkout of the page leaves.
        let beside = temp.file(&name(), "#!/bin/sh\n", false);
        let named = temp.file("bin/lh", "#!/bin/sh\n", true);

        let bin = resolve(
            None,
            Some(&temp.path().join("lever-harness-desktop")),
            None,
            Some(temp.path().join("bin").into_os_string()),
        );

        assert!(!runnable(&beside), "a file without the bit is no program");
        assert_eq!(
            bin,
            Some(named),
            "the one PATH names, and not the one beside"
        );
    }

    #[test]
    fn path_answers_last_and_only_where_it_holds_a_program() {
        let temp = Temp::new();
        let first = temp.path().join("first");
        let second = temp.path().join("second");

        fs::create_dir_all(&first).expect("a directory");
        fs::create_dir_all(&second).expect("a directory");
        let named = temp.file("second/lh", "#!/bin/sh\n", true);

        let path = Some(OsString::from(format!(
            "{}:{}",
            first.display(),
            second.display()
        )));

        assert_eq!(on_path(path, &name()), Some(named));

        // No entry holds one, and an empty entry is no directory.
        let none = Some(OsString::from(format!("{}::", first.display())));

        assert_eq!(on_path(none, &name()), None);
        assert_eq!(on_path(None, &name()), None);
    }

    #[test]
    fn a_machine_with_no_lh_says_so() {
        let temp = Temp::new();

        assert_eq!(
            resolve(
                None,
                Some(&temp.path().join("lever-harness-desktop")),
                None,
                Some(temp.path().join("empty").into_os_string()),
            ),
            None
        );
    }

    #[test]
    fn the_address_is_the_one_line_of_the_servers_own() {
        let key = "ztPGuRpaYE--g9ltYsigQvOYuUy2I_MmqqvXr94d9Xw";
        let url = format!("http://127.0.0.1:44935/{key}/");

        assert_eq!(address(&url).as_deref(), Some(url.as_str()));
        assert_eq!(
            address(&format!("  {url}\r\n")).as_deref(),
            Some(url.as_str()),
            "a line is read as a line"
        );
        let named = format!("http://localhost:10804/{key}/");

        assert_eq!(address(&named).as_deref(), Some(named.as_str()));
    }

    #[test]
    fn a_line_that_is_no_address_is_no_address() {
        for line in [
            "",
            "/tmp/lh/serve.sock",
            "http://127.0.0.1:44935/",
            "http://127.0.0.1:44935/a/b/",
            "http://127.0.0.1/abcdef/",
            "http://192.168.1.2:44935/abcdef/",
            "https://127.0.0.1:44935/abcdef/",
            "lh serve: listening",
        ] {
            assert_eq!(address(line), None, "{line:?} is no address");
        }
    }

    #[test]
    fn the_address_it_says_is_the_one_read_back() {
        let temp = Temp::new();
        let key = "ztPGuRpaYE--g9ltYsigQvOYuUy2I_MmqqvXr94d9Xw";
        let bin = temp.server(&format!("echo http://127.0.0.1:44935/{key}/"));

        let managed = started(&bin).expect("a server that said its address");

        assert_eq!(managed.url(), format!("http://127.0.0.1:44935/{key}/"));
        assert_eq!(managed.bin(), bin);
    }

    #[test]
    fn a_line_before_the_address_is_no_answer() {
        let temp = Temp::new();
        let bin = temp.server("echo something of its own\necho http://127.0.0.1:44935/abcdefghij/");

        let managed = started(&bin).expect("the address is further down");

        assert_eq!(managed.url(), "http://127.0.0.1:44935/abcdefghij/");
    }

    #[test]
    fn a_startup_that_ends_says_what_it_said() {
        let temp = Temp::new();
        let bin = temp.server("echo 'daemon: could not start' >&2\nexit 3");

        let why = started(&bin).expect_err("a server that ended");

        assert!(why.contains("before it said an address"), "{why}");
        assert!(why.contains("daemon: could not start"), "{why}");
    }

    #[test]
    fn a_startup_that_says_nothing_is_ended_and_named() {
        let temp = Temp::new();
        let pidfile = temp.path().join("pid");
        let bin = temp.server(&format!("echo $$ > '{}'\nexec sleep 60", pidfile.display()));

        let why =
            bounded(&bin, Duration::from_millis(200)).expect_err("a server that said nothing");

        assert!(why.contains("said no address"), "{why}");

        // The one it started is not left behind: a startup that failed is
        // ended and reaped, as one that is dropped is.
        let pid: u32 = fs::read_to_string(&pidfile)
            .expect("the pid it wrote")
            .trim()
            .parse()
            .expect("a pid");

        #[cfg(target_os = "linux")]
        assert!(!alive(pid), "a startup that failed left its server behind");
        #[cfg(not(target_os = "linux"))]
        let _ = pid;
    }

    #[test]
    fn a_binary_that_is_not_one_is_named() {
        let why = started(Path::new("/nonexistent/lh")).expect_err("no such binary");

        assert!(why.contains("/nonexistent/lh"), "{why}");
    }

    #[test]
    fn a_managed_server_is_ended_and_reaped() {
        let mut managed = sleeping();
        let pid = managed.child.id();

        managed.stop();

        assert!(
            matches!(managed.child.try_wait(), Ok(Some(_))),
            "it was reaped"
        );
        #[cfg(target_os = "linux")]
        assert!(!alive(pid), "and it is gone");
    }

    #[test]
    fn a_managed_server_goes_when_its_window_does() {
        let managed = sleeping();
        let pid = managed.child.id();

        drop(managed);

        #[cfg(target_os = "linux")]
        assert!(!alive(pid), "no `lh serve` is left behind");
        #[cfg(not(target_os = "linux"))]
        let _ = pid;
    }

    #[test]
    fn stopping_twice_is_stopping_once() {
        let mut managed = sleeping();

        managed.stop();
        managed.stop();

        assert!(matches!(managed.child.try_wait(), Ok(Some(_))));
    }
}
