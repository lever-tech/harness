//! `mk perf` measures the performance budgets that exist so far on a release build in a
//! temporary HOME whose provider is a loopback peer, asked once, by P3. It prints one
//! `budget:` row per measure against its target; a missed budget is a finding, not a
//! failure. Real time is the point here, so the measurement main is no test. The cfg(test)
//! regressions use only pure parsing, aggregation and supplied frame bytes and timestamps.
//!
//! P1 attaches a warm view to a real dense 20 MiB session. P2 times a key from the
//! terminal to the end of the frame that shows it. P4 measures what the view and its
//! runtime spend over 10 s with nothing to do. P3 times admission to request, from the
//! Enter that sends a prompt to the peer reading the request it makes.
use lh_host::client::{self, Action, Command, Greeting, GreetingReply, Identity, Reply};
use lh_testkit::terminal::{Frame, Observer};
use serde_json::json;
use std::{
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Keys P2 times.
const KEYS: usize = 40;
const KEY_BUDGET: Duration = Duration::from_millis(16);
const ADMISSION_BUDGET: Duration = Duration::from_millis(50);
/// How long P4 watches an idle view.
const IDLE: Duration = Duration::from_secs(10);
const FIRST_FRAME_BUDGET: Duration = Duration::from_millis(100);
const QUIET: Duration = Duration::from_millis(25);
const TAIL: &[u8] = b"P1-tail-sentinel";
/// Maximum raw terminal bytes printed on a failed setup proof.
const FAILURE_TAIL: usize = 4096;

fn main() {
    let binary = std::env::args()
        .nth(1)
        .expect("usage: perf PATH-TO-RELEASE-LH");
    let binary = std::env::var("LH_BIN").unwrap_or(binary);
    let tmp = lh_testkit::tempdir();
    // Declared before the views: their owned children are reaped first on unwind, then only a
    // live socket peer under this private root is stopped.
    let _panic_runtime = PanicRuntime(tmp.path());
    // The provider: it notes when each request has arrived, then answers.
    let peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/model", peer.local_addr().unwrap());
    let (asked, arrived) = mpsc::channel();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    thread::spawn(move || {
        for mut stream in peer.incoming().map_while(Result::ok) {
            lh_testkit::read_request(&mut stream);
            count.fetch_add(1, Ordering::SeqCst);
            let _ = asked.send(Instant::now());
            let _ = stream.write_all(&lh_testkit::response(&lh_testkit::chat(None)));
        }
    });
    configure(tmp.path(), &endpoint);
    // P1: fixture construction and cold owner validation are setup, not hidden in the attach
    // interval. Keep a real selected owner resident.
    let setup = Instant::now();
    let fixture = fixture(tmp.path(), &endpoint);
    let mut warm = Pty::start(&binary, tmp.path(), Some(&fixture));
    let fence = warm.observer.expect(TAIL);
    warm.require_frame(
        Duration::from_secs(30),
        fence,
        "P1 warm view has no tail frame",
    );
    warm.require_settled("P1 warm view never settled");
    let (owner, runtime) = warm_owner(&binary, tmp.path(), &fixture);
    let setup_ms = ms(setup.elapsed());
    let bytes = std::fs::metadata(fixture.join(lh_host::session::LOG))
        .unwrap()
        .len();
    let sent = Instant::now();
    let mut second = Pty::start(&binary, tmp.path(), Some(&fixture));
    let fence = second.observer.expect(TAIL);
    let first = second
        .frame(Duration::from_secs(30), fence)
        .map(|frame| (second.origin + frame.at).duration_since(sent));
    println!(
        "budget: P1 warm contentful attach: {} (target <= {} ms) {}; fixture {bytes} bytes; selected owner proven warm; cold setup {setup_ms:.2} ms excluded",
        first.map_or("no tail frame".into(), |took| format!("{:.2} ms", ms(took))),
        FIRST_FRAME_BUDGET.as_millis(),
        verdict(first.is_some_and(|took| took <= FIRST_FRAME_BUDGET)),
    );
    second.send(b"\x04");
    second.exit();
    // P2/P3 use a fresh prompt: the dense P1 history must not induce a compaction request or
    // change what admission-to-request measures.
    let mut view = Pty::start(&binary, tmp.path(), None);
    let fence = view.observer.expect(b"");
    view.require_frame(
        Duration::from_secs(10),
        fence,
        "the view drew no first frame",
    );
    view.require_settled("the view never settled");
    // Keep the runtime resident until this fresh view is attached, then retire P1's views and
    // dense owner. P4 measures one idle view, not two.
    drop(owner);
    warm.send(b"\x04");
    warm.exit();

    // P2: each key on its own, once the frame before it is written.
    let mut times = Vec::new();
    for keys in 1..=KEYS {
        view.require_settled("P2 baseline never settled");
        let fence = expect_key(&mut view.observer, keys);
        let sent = Instant::now();
        view.send(b"x");
        if let Some(frame) = view.frame(Duration::from_secs(1), fence) {
            times.push((view.origin + frame.at).duration_since(sent));
        }
    }
    times.sort();
    let median = times.get(times.len() / 2).copied().unwrap_or(Duration::MAX);
    let max = times.last().copied().unwrap_or(Duration::MAX);
    println!(
        "budget: P2 key to frame: median {:.2} ms, max {:.2} ms over {}/{KEYS} keys (target <= {} ms) {}",
        ms(median),
        ms(max),
        times.len(),
        KEY_BUDGET.as_millis(),
        verdict(times.len() == KEYS && max <= KEY_BUDGET),
    );

    // P4: settle, then measure the view and the runtime over the window.
    view.require_settled("P4 baseline never settled");
    let pid = view.child.id() as libc::pid_t;
    let before = (Sample::of(pid), Sample::of(runtime));
    thread::sleep(IDLE);
    let after = (Sample::of(pid), Sample::of(runtime));
    let written = view.drain();
    match (after.0.since(before.0), after.1.since(before.1)) {
        (Ok(view_used), Ok(runtime_used)) => println!(
            "budget: P4 idle {} s, view: {}; runtime: {}; {written} bytes drawn (target ~0: no wakeups without a cause) {}",
            IDLE.as_secs(),
            view_used,
            runtime_used,
            verdict(view_used.quiet() && runtime_used.quiet() && written == 0),
        ),
        (view_used, runtime_used) => println!(
            "budget: P4 idle {} s UNMEASURED: view {view_used:?}; runtime {runtime_used:?}; {written} bytes drawn (target ~0: no wakeups without a cause)",
            IDLE.as_secs(),
        ),
    }

    if written != 0 {
        let (captured, discarded) = view.observer.captured();
        eprintln!(
            "P4 captured ({} retained, {discarded} discarded): {}",
            captured.len(),
            captured
                .iter()
                .flat_map(|byte| std::ascii::escape_default(*byte))
                .map(char::from)
                .collect::<String>()
        );
    }

    // P3: one Enter, one request. A second wait only retries detection; it never resubmits or
    // changes the original admission timestamp.
    view.require_settled("P3 baseline never settled");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "setup contacted the provider"
    );
    let fence = view.observer.expect(b"");
    let sent = Instant::now();
    view.send(b"\r");
    let took = arrived
        .recv_timeout(Duration::from_secs(5))
        .or_else(|_| arrived.recv_timeout(Duration::from_secs(5)))
        .map(|at| at.duration_since(sent));
    println!(
        "budget: P3 admission to request on loopback: {} (target <= {} ms) {}",
        took.map_or("no request".into(), |took| format!("{:.2} ms", ms(took))),
        ADMISSION_BUDGET.as_millis(),
        verdict(took.is_ok_and(|took| took <= ADMISSION_BUDGET)),
    );
    view.frame(Duration::from_secs(5), fence);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "P3 must make exactly one request"
    );

    view.send(b"\x04");
    view.exit();
    // The runtime leaves once its last view has; one that stays is stopped.
    let start = Instant::now();
    // SAFETY: signal 0 only checks that the process exists.
    while unsafe { libc::kill(runtime, 0) } == 0 && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    // Reconfirm the live socket peer rather than signalling a recycled PID.
    if lh_testkit::runtime_socket(tmp.path())
        .and_then(|socket| lh_host::socket::runtime_pid(&socket))
        == Some(runtime)
    {
        // SAFETY: this is still the synthetic runtime's current socket peer.
        unsafe { libc::kill(runtime, libc::SIGTERM) };
    }
}

/// A repaint of the preceding input cannot prove this key appeared.
fn expect_key(observer: &mut Observer, keys: usize) -> u64 {
    assert!((1..=KEYS).contains(&keys));
    observer.expect(&[b'x'; KEYS][..keys])
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
fn verdict(met: bool) -> &'static str {
    if met { "met" } else { "MISSED" }
}

fn configure(root: &Path, endpoint: &str) {
    let dir = root.join("config/lh");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yaml");
    lh_testkit::write(
        &path,
        lh_testkit::config(
            json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true,"cache_warming":"off"}),
        ),
    );
    // Diagnose configuration/profile drift before spawning a PTY or waiting for content. Do not
    // silently retarget the independent fixture Settings.
    let cfg = lh_host::config::Config::load(&path, None)
        .expect("perf setup: synthetic configuration is invalid");
    assert_eq!(
        cfg.name, "fixture",
        "perf setup: default differs from fixture Settings.profile"
    );
}

/// A real ~20 MiB current-format session, generated without provider calls or the production
/// journal writer/fold. Sentinels and length are independent.
fn fixture(root: &Path, endpoint: &str) -> PathBuf {
    let path = root.join("state/lh/sessions/p1");
    lh_host::file::create_dir(&path).unwrap();
    let directory = lh_host::file::Directory::open(&path).unwrap();
    let mut log = directory
        .file(lh_host::session::LOG, lh_host::file::Open::New)
        .unwrap();
    let mut bytes = 0;
    let mut append = |value: serde_json::Value| {
        let line = serde_json::to_vec(&value).unwrap();
        log.write_all(&line).unwrap();
        log.write_all(b"\n").unwrap();
        bytes += line.len() + 1;
        bytes
    };
    append(
        json!({"type":"session", "version":lh_host::session::VERSION,
        "shell":["/bin/sh", "-c"], "created_ms":0}),
    );
    append(
        json!({"type":"frame", "endpoint":endpoint, "wire":"chat_completions",
        "model":"fixture", "effort":null, "max_tokens":null, "instructions":"fixture",
        "tools":[], "extra_body":null, "cache_ttl":null}),
    );
    append(
        json!({"type":"settings", "name":null, "profile":"fixture", "effort":null, "shell":null}),
    );
    let text = "dense fixture content with ordinary rows\n".repeat(800);
    let mut turn = 0;
    loop {
        append(json!({"type":"started", "at_ms":turn}));
        append(json!({"type":"message", "message":{"role":"user",
            "content":format!("P1-first-sentinel-{turn}\n{text}")}}));
        let n = append(json!({"type":"message", "message":{"role":"assistant", "content":text}}));
        append(
            json!({"type":"done", "outcome":"completed", "error":null, "total_ms":0,"ended_unix_ms":0,"by_phase":{"queued":0}}),
        );
        turn += 1;
        if n >= 20 * 1024 * 1024 {
            break;
        }
    }
    append(json!({"type":"started", "at_ms":turn}));
    append(json!({"type":"message", "message":{"role":"user", "content":"last fixture prompt"}}));
    append(json!({"type":"message", "message":{"role":"assistant", "content":"P1-tail-sentinel"}}));
    append(
        json!({"type":"done", "outcome":"completed", "error":null, "total_ms":0,"ended_unix_ms":0,"by_phase":{"queued":0}}),
    );
    log.sync_all().unwrap();
    path
}
/// Opens the selected session and requests validated resident facts using the selected *lh
/// binary's* identity, not the perf executable's build identity. The returned socket keeps that
/// selected owner resident throughout P1.
fn warm_owner(binary: &str, root: &Path, path: &Path) -> (UnixStream, libc::pid_t) {
    let binary = std::fs::canonicalize(binary).expect("selected lh executable");
    let executable = Identity {
        path: binary.as_os_str().as_bytes().into(),
        digest: lh_host::file::sha256(&std::fs::read(&binary).unwrap()),
    };
    let socket = root.join("state/lh").join(executable.socket_name());
    let pid = lh_host::socket::runtime_pid(&socket).expect("P1 selected runtime peer");
    let mut stream = UnixStream::connect(socket).expect("P1 selected runtime connection");
    assert!(matches!(
        client::read(&mut stream, client::WAIT).unwrap(),
        GreetingReply::Continue
    ));
    client::write(
        &mut stream,
        &serde_json::to_vec(&Greeting {
            executable: executable.clone(),
            incarnation: String::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let GreetingReply::Ready(greeting) = client::read(&mut stream, client::WAIT).unwrap() else {
        panic!("P1 runtime rejected executable provenance")
    };
    client::matches(&greeting, &executable).unwrap();
    let mut call = |id, action| {
        client::write(
            &mut stream,
            &serde_json::to_vec(&Command {
                incarnation: greeting.incarnation.clone(),
                id,
                action,
            })
            .unwrap(),
        )
        .unwrap();
        client::read::<Reply>(&mut stream, Duration::from_secs(30)).unwrap()
    };
    assert!(matches!(
        call(
            1,
            Action::Open {
                path: path.as_os_str().as_bytes().into(),
                sessions: root.join("state/lh/sessions").as_os_str().as_bytes().into(),
                name: None,
            }
        ),
        Reply::Opened { .. }
    ));
    let Reply::Read(lh_core::projection::Reply::Facts(facts)) = call(
        2,
        Action::Read {
            request: lh_core::projection::Read::Facts,
        },
    ) else {
        panic!("P1 selected owner has no validated facts")
    };
    assert!(
        facts.header.is_some() && !facts.open && facts.messages > 500,
        "P1 selected owner was not loaded"
    );
    assert_eq!(
        facts.end,
        std::fs::metadata(path.join(lh_host::session::LOG))
            .unwrap()
            .len()
    );
    (stream, pid)
}

/// What one process spent, with platform-specific evidence kept explicit.
#[derive(Clone, Copy, Debug)]
struct Usage {
    cpu: Duration,
    activity: Activity,
}
#[derive(Clone, Copy, Debug)]
enum Activity {
    #[cfg(target_os = "macos")]
    Kernel { switches: u64, wakeups: u64 },
    #[cfg(target_os = "linux")]
    Threads(linux::Switches),
}
#[cfg(target_os = "macos")]
type Sample = Usage;
#[cfg(target_os = "linux")]
use linux::Sample;

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cpu {:.2} ms, ", ms(self.cpu))?;
        match self.activity {
            #[cfg(target_os = "macos")]
            Activity::Kernel { switches, wakeups } => write!(
                f,
                "{switches} context switches, {wakeups} kernel package-idle/interrupt wakeups"
            ),
            #[cfg(target_os = "linux")]
            Activity::Threads(counts) => write!(
                f,
                "{} voluntary / {} involuntary context switches across all threads (voluntary is a wakeup proxy; actual wakeups unavailable)",
                counts.voluntary, counts.involuntary
            ),
        }
    }
}
impl Usage {
    /// About nothing: no more than one switch a second, and under a millisecond of CPU a second.
    /// Linux has a switch proxy, not wakeups.
    fn quiet(&self) -> bool {
        let seconds = IDLE.as_secs();
        let quiet = match self.activity {
            #[cfg(target_os = "macos")]
            Activity::Kernel { switches, wakeups } => switches <= seconds && wakeups <= seconds,
            #[cfg(target_os = "linux")]
            Activity::Threads(counts) => counts
                .voluntary
                .checked_add(counts.involuntary)
                .is_some_and(|switches| switches <= seconds),
        };
        quiet && self.cpu <= Duration::from_millis(seconds)
    }
    #[cfg(target_os = "macos")]
    fn since(self, before: Self) -> Result<Self, &'static str> {
        let Activity::Kernel { switches, wakeups } = self.activity;
        let Activity::Kernel {
            switches: old_switches,
            wakeups: old_wakeups,
        } = before.activity;
        Ok(Self {
            cpu: self
                .cpu
                .checked_sub(before.cpu)
                .ok_or("CPU counter regressed")?,
            activity: Activity::Kernel {
                switches: switches
                    .checked_sub(old_switches)
                    .ok_or("switch counter regressed")?,
                wakeups: wakeups
                    .checked_sub(old_wakeups)
                    .ok_or("wakeup counter regressed")?,
            },
        })
    }
    #[cfg(target_os = "macos")]
    #[allow(deprecated)]
    fn of(pid: libc::pid_t) -> Usage {
        // SAFETY: plain C storage, filled by the calls below.
        let (mut task, mut rusage, mut base): (
            libc::proc_taskinfo,
            libc::rusage_info_v2,
            libc::mach_timebase_info,
        ) = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&task) as libc::c_int;
        // SAFETY: valid storage of the size given for this flavor.
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut task).cast(), size)
        };
        // SAFETY: valid storage for the V2 flavor.
        let used =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut rusage).cast()) };
        // SAFETY: valid storage for the timebase.
        let timed = unsafe { libc::mach_timebase_info(&mut base) };
        assert!(
            read == size && used == 0 && timed == 0 && base.numer != 0 && base.denom != 0,
            "P4 setup: cannot read process metrics for {pid}"
        );
        let ticks = u128::from(task.pti_total_user) + u128::from(task.pti_total_system);
        Usage {
            cpu: Duration::from_nanos(
                u64::try_from(ticks * u128::from(base.numer) / u128::from(base.denom))
                    .expect("P4 setup: CPU duration overflow"),
            ),
            activity: Activity::Kernel {
                switches: task.pti_csw as u64,
                wakeups: rusage
                    .ri_pkg_idle_wkups
                    .checked_add(rusage.ri_interrupt_wkups)
                    .expect("P4 setup: wakeup counter overflow"),
            },
        }
    }
}

/// Pure procfs parsing/aggregation also compiles in the macOS test harness.
#[cfg(any(target_os = "linux", test))]
mod linux {
    use std::{collections::BTreeMap, time::Duration};

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct Switches {
        pub(super) voluntary: u64,
        pub(super) involuntary: u64,
    }
    pub(super) type Threads = BTreeMap<u32, Switches>;

    fn number(text: &str) -> Result<u64, &'static str> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("invalid unsigned metric");
        }
        text.parse().map_err(|_| "metric overflow")
    }
    pub(super) fn counter(text: &str, name: &str) -> Result<u64, &'static str> {
        let mut values = text.lines().filter_map(|line| line.strip_prefix(name));
        let value = number(values.next().ok_or("missing metric")?.trim())?;
        if values.next().is_some() {
            return Err("duplicate metric");
        }
        Ok(value)
    }
    pub(super) fn switches(status: &str) -> Result<Switches, &'static str> {
        Ok(Switches {
            voluntary: counter(status, "voluntary_ctxt_switches:")?,
            involuntary: counter(status, "nonvoluntary_ctxt_switches:")?,
        })
    }
    pub(super) fn cpu(stat: &str, hz: u64) -> Result<Duration, &'static str> {
        if hz == 0 {
            return Err("invalid clock frequency");
        }
        // comm can contain spaces and ')'. utime/stime follow the last ')'
        // as fields 12/13, counting the state field as 1.
        let (_, rest) = stat.rsplit_once(')').ok_or("invalid process stat")?;
        let mut fields = rest.split_whitespace().skip(11);
        let user = number(fields.next().ok_or("missing user CPU metric")?)?;
        let system = number(fields.next().ok_or("missing system CPU metric")?)?;
        let ticks = user.checked_add(system).ok_or("CPU counter overflow")?;
        Ok(Duration::new(
            ticks / hz,
            ((u128::from(ticks % hz) * 1_000_000_000) / u128::from(hz)) as u32,
        ))
    }
    pub(super) fn delta(
        before: &Threads,
        after: &Threads,
        old_forks: u64,
        forks: u64,
    ) -> Result<Switches, &'static str> {
        // Equal endpoint TID sets alone miss a thread born AND reaped between samples, or a reused
        // TID. Linux's global 'processes' counter counts fork/clone, including threads. Any change
        // invalidates this evidence; unrelated system activity can conservatively make P4
        // unmeasured.
        if forks != old_forks {
            return Err("process/thread creation; complete lifecycle evidence unavailable");
        }
        if before.is_empty() || before.keys().ne(after.keys()) {
            return Err("thread set changed or empty");
        }
        let mut total = Switches::default();
        for (id, old) in before {
            let new = after[id];
            let voluntary = new
                .voluntary
                .checked_sub(old.voluntary)
                .ok_or("thread voluntary counter regressed")?;
            let involuntary = new
                .involuntary
                .checked_sub(old.involuntary)
                .ok_or("thread involuntary counter regressed")?;
            total.voluntary = total
                .voluntary
                .checked_add(voluntary)
                .ok_or("voluntary switch sum overflow")?;
            total.involuntary = total
                .involuntary
                .checked_add(involuntary)
                .ok_or("involuntary switch sum overflow")?;
        }
        total
            .voluntary
            .checked_add(total.involuntary)
            .ok_or("switch sum overflow")?;
        Ok(total)
    }

    #[cfg(target_os = "linux")]
    pub(super) struct Sample {
        cpu: Duration,
        threads: Threads,
        forks: u64,
    }
    #[cfg(target_os = "linux")]
    impl Sample {
        pub(super) fn of(pid: libc::pid_t) -> Self {
            use std::{collections::BTreeSet, path::Path};
            let forks = || {
                counter(
                    &std::fs::read_to_string("/proc/stat")
                        .expect("P4 setup: system creation counter unavailable"),
                    "processes ",
                )
                .expect("P4 setup: invalid system creation counter")
            };
            let ids = |path: &Path| -> BTreeSet<u32> {
                std::fs::read_dir(path)
                    .expect("P4 setup: task list unavailable")
                    .map(|entry| {
                        entry
                            .expect("P4 setup: task entry unavailable")
                            .file_name()
                            .into_string()
                            .expect("P4 setup: invalid task name")
                            .parse()
                            .expect("P4 setup: invalid task id")
                    })
                    .collect()
            };
            let first_forks = forks();
            let root = std::path::PathBuf::from(format!("/proc/{pid}"));
            let tasks = root.join("task");
            let first_ids = ids(&tasks);
            let threads = first_ids
                .iter()
                .map(|id| {
                    let status = std::fs::read_to_string(tasks.join(id.to_string()).join("status"))
                        .expect("P4 setup: thread disappeared or status unavailable");
                    (
                        *id,
                        switches(&status).expect("P4 setup: invalid thread switch evidence"),
                    )
                })
                .collect();
            // This remains process-wide CPU, not a leader-thread CPU estimate.
            let stat = std::fs::read_to_string(root.join("stat"))
                .expect("P4 setup: process stat unavailable");
            // SAFETY: sysconf takes no pointers.
            let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
                .expect("P4 setup: invalid process clock frequency");
            let cpu = cpu(&stat, hz).expect("P4 setup: invalid process CPU evidence");
            assert_eq!(
                first_ids,
                ids(&tasks),
                "P4 setup: thread set changed during sampling"
            );
            assert_eq!(
                first_forks,
                forks(),
                "P4 setup: process/thread creation during sampling"
            );
            Self {
                cpu,
                threads,
                forks: first_forks,
            }
        }
        pub(super) fn since(self, before: Self) -> Result<super::Usage, &'static str> {
            Ok(super::Usage {
                cpu: self
                    .cpu
                    .checked_sub(before.cpu)
                    .ok_or("CPU counter regressed")?,
                activity: super::Activity::Threads(delta(
                    &before.threads,
                    &self.threads,
                    before.forks,
                    self.forks,
                )?),
            })
        }
    }
}

/// Panic cleanup is scoped to the freshly created synthetic root. Never use process names,
/// process groups, or a PID file to find a runtime to signal.
struct PanicRuntime<'a>(&'a Path);
impl Drop for PanicRuntime<'_> {
    fn drop(&mut self) {
        if thread::panicking()
            && let Some(pid) = lh_testkit::runtime_socket(self.0)
                .and_then(|socket| lh_host::socket::runtime_pid(&socket))
        {
            // SAFETY: this is a current socket peer under our private root,
            // not an old/recycled PID or another user's runtime.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

/// The view in a terminal of its own.
struct Pty {
    master: File,
    _slave: File,
    child: Child,
    observer: Observer,
    origin: Instant,
}
impl Pty {
    fn start(binary: &str, root: &Path, session: Option<&Path>) -> Pty {
        let origin = Instant::now();
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: descriptor outputs and a valid winsize; no name or termios.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        assert_eq!(opened, 0, "openpty");
        // SAFETY: openpty transferred ownership of both descriptors.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // SAFETY: flags on descriptors this process owns.
        unsafe {
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
        }
        let mut command = lh_testkit::lh(binary, root);
        if let Some(session) = session {
            command.arg("--session").arg(session);
        }
        command
            // Real time: the spinner and the runtime's timers run as a
            // user's would.
            .env_remove("LH_CLOCK")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        let slave_fd = slave.as_raw_fd();
        // SAFETY: setsid and TIOCSCTTY are async-signal-safe and allocate nothing; `slave_fd` stays
        // open across the fork until exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 || libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("lh starts");
        Pty {
            master,
            _slave: slave,
            child,
            observer: Observer::default(),
            origin,
        }
    }
    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }
    fn require_frame(&mut self, wait: Duration, fence: u64, stage: &str) -> Frame {
        self.frame(wait, fence)
            .unwrap_or_else(|| self.failed(stage))
    }
    fn require_settled(&mut self, stage: &str) {
        if self.settle().is_none() {
            self.failed(stage);
        }
    }
    fn failed(&mut self, stage: &str) -> ! {
        let status = self.child.try_wait();
        let (captured, discarded) = self.observer.captured();
        let tail = &captured[captured.len().saturating_sub(FAILURE_TAIL)..];
        let escaped: String = tail
            .iter()
            .flat_map(|byte| std::ascii::escape_default(*byte))
            .map(char::from)
            .collect();
        panic!(
            "{stage}; child {status:?}; PTY tail ({} shown, {} retained, {discarded} discarded): {escaped}",
            tail.len(),
            captured.len()
        );
    }
    /// Drain finite quanta without throwing away observation state. Sustained output cannot trap a
    /// call here forever, and nothing is discarded unread.
    fn drain(&mut self) -> usize {
        let mut bytes = [0; 65536];
        let mut total = 0;
        for _ in 0..64 {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    self.observer.feed(&bytes[..n], self.origin.elapsed());
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("PTY observation failed: {error}"),
            }
        }
        total
    }
    fn poll(&self, wait: Duration) {
        let mut fd = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd owned by this view.
        let ready =
            unsafe { libc::poll(&mut fd, 1, wait.as_millis().min(i32::MAX as u128) as i32) };
        assert!(
            ready >= 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted,
            "PTY poll failed"
        );
    }
    fn frame(&mut self, wait: Duration, fence: u64) -> Option<Frame> {
        let end = Instant::now() + wait;
        loop {
            self.drain();
            if let Some(frame) = self.observer.frame_after(fence) {
                return Some(frame);
            }
            // A startup failure is evidence now, not a reason to spend the entire timeout waiting
            // for a frame from an exited owned child.
            if self.child.try_wait().expect("PTY child status").is_some() {
                return None;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            self.poll(left);
        }
    }
    fn settle(&mut self) -> Option<()> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            if self.child.try_wait().expect("PTY child status").is_some() {
                return None;
            }
            if self.observer.quiet(self.origin.elapsed(), QUIET) {
                return Some(());
            }
            if Instant::now() >= end {
                return None;
            }
            self.poll(QUIET);
        }
    }
    fn exit(&mut self) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            self.drain();
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Child owns this exact process; an already-reaped handle cannot signal a recycled PID.
        // Reap before the synthetic runtime/root guard drops.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::{KEYS, Observer, expect_key, linux};
    use linux::{Switches, Threads};
    use std::time::Duration;

    fn counts(voluntary: u64, involuntary: u64) -> Switches {
        Switches {
            voluntary,
            involuntary,
        }
    }

    #[test]
    fn p2_requires_every_accumulated_key_in_one_complete_post_fence_frame() {
        let input = [b'x'; KEYS];
        for keys in 1..=KEYS {
            let mut observer = Observer::default();
            let fence = expect_key(&mut observer, keys);
            // A new frame containing only the preceding input is insufficient.
            observer.feed(b"\x1b[?2026h", Duration::ZERO);
            observer.feed(&input[..keys - 1], Duration::ZERO);
            observer.feed(b"\x1b[?2026l", Duration::ZERO);
            assert!(observer.frame_after(fence).is_none(), "key {keys}");
            observer.feed(b"\x1b[?2026h", Duration::from_millis(1));
            observer.feed(&input[..keys], Duration::from_millis(1));
            assert!(
                observer.frame_after(fence).is_none(),
                "unfinished key {keys}"
            );
            observer.feed(b"\x1b[?2026l", Duration::from_millis(2));
            assert_eq!(
                observer.frame_after(fence).unwrap().at,
                Duration::from_millis(2)
            );
        }
    }

    #[test]
    fn p2_accumulated_content_does_not_relax_the_frame_start_fence() {
        let mut observer = Observer::default();
        observer.feed(b"\x1b[?2026h", Duration::ZERO);
        let fence = expect_key(&mut observer, 2);
        observer.feed(b"xx\x1b[?2026l", Duration::from_millis(1));
        assert!(observer.frame_after(fence).is_none());
        // Separate frames cannot pool their individual x bytes either.
        observer.feed(b"\x1b[?2026hx\x1b[?2026l", Duration::from_millis(2));
        observer.feed(b"\x1b[?2026hx\x1b[?2026l", Duration::from_millis(3));
        assert!(observer.frame_after(fence).is_none());
        observer.feed(b"\x1b[?2026hxx\x1b[?2026l", Duration::from_millis(4));
        assert!(observer.frame_after(fence).is_some());
    }

    #[test]
    fn linux_cpu_is_process_wide_and_preserves_sub_millisecond_precision() {
        let stat = |user: &str, system: &str| {
            format!("7 (name ) with spaces) S 1 2 3 4 5 6 7 8 9 10 {user} {system}")
        };
        assert_eq!(
            linux::cpu(&stat("12", "3"), 100),
            Ok(Duration::from_millis(150))
        );
        assert_eq!(
            linux::cpu(&stat("1", "2"), 1024),
            Ok(Duration::from_nanos(2_929_687))
        );
        for bad in ["", "7 (bad)", "7 bad S 1 2 3"] {
            assert!(linux::cpu(bad, 100).is_err());
        }
        assert!(linux::cpu(&stat("1", "2"), 0).is_err());
        assert!(linux::cpu(&stat("-1", "2"), 100).is_err());
        assert!(linux::cpu(&stat("+1", "2"), 100).is_err());
        assert!(linux::cpu(&stat("18446744073709551615", "1"), 100).is_err());
    }

    #[test]
    fn linux_requires_both_unique_unsigned_thread_switch_counters() {
        let valid = "Name:\tworker\nnonvoluntary_ctxt_switches:\t7\nvoluntary_ctxt_switches:\t12\n";
        assert_eq!(linux::switches(valid), Ok(counts(12, 7)));
        for status in [
            "",
            "voluntary_ctxt_switches: 12\n",
            "nonvoluntary_ctxt_switches: 7\n",
            "voluntary_ctxt_switches: -1\nnonvoluntary_ctxt_switches: 7\n",
            "voluntary_ctxt_switches: +1\nnonvoluntary_ctxt_switches: 7\n",
            "voluntary_ctxt_switches: 18446744073709551616\nnonvoluntary_ctxt_switches: 7\n",
            "voluntary_ctxt_switches: 12\nvoluntary_ctxt_switches: 13\nnonvoluntary_ctxt_switches: 7\n",
            "voluntary_ctxt_switches: 12\nnonvoluntary_ctxt_switches: 7\nnonvoluntary_ctxt_switches: 8\n",
        ] {
            assert!(linux::switches(status).is_err(), "{status:?}");
        }
        assert_eq!(
            linux::counter("cpu 0 0\nprocesses 42\n", "processes "),
            Ok(42)
        );
        assert!(linux::counter("cpu 0 0\n", "processes ").is_err());
        assert!(linux::counter("processes 42\nprocesses 43\n", "processes ").is_err());
    }

    #[test]
    fn linux_aggregates_worker_evidence_even_when_the_leader_never_switches() {
        let before = Threads::from([(1, counts(10, 1)), (2, counts(20, 2))]);
        let after = Threads::from([(1, counts(10, 1)), (2, counts(60, 9))]);
        assert_eq!(linux::delta(&before, &after, 100, 100), Ok(counts(40, 7)));
        assert_eq!(linux::delta(&before, &before, 100, 100), Ok(counts(0, 0)));
    }

    #[test]
    fn linux_rejects_missing_threads_and_unobserved_birth_reap_or_tid_reuse() {
        let before = Threads::from([(1, counts(10, 1)), (2, counts(20, 2))]);
        let missing = Threads::from([(1, counts(10, 1))]);
        let added = Threads::from([(1, counts(10, 1)), (2, counts(20, 2)), (3, counts(0, 0))]);
        assert!(linux::delta(&before, &missing, 100, 100).is_err());
        assert!(linux::delta(&before, &added, 100, 100).is_err());
        // Endpoint sets can be identical after a short-lived thread or TID reuse. Creation evidence
        // must still invalidate the interval.
        assert!(linux::delta(&before, &before, 100, 101).is_err());
        assert!(linux::delta(&before, &before, 100, 99).is_err());
        assert!(linux::delta(&Threads::new(), &Threads::new(), 100, 100).is_err());
    }

    #[test]
    fn linux_rejects_per_thread_regression_and_all_sum_overflows() {
        let before = Threads::from([(1, counts(10, 10)), (2, counts(20, 20))]);
        for after in [
            Threads::from([(1, counts(9, 10)), (2, counts(100, 100))]),
            Threads::from([(1, counts(10, 9)), (2, counts(100, 100))]),
        ] {
            assert!(linux::delta(&before, &after, 100, 100).is_err());
        }
        let zero = Threads::from([(1, counts(0, 0)), (2, counts(0, 0))]);
        for overflow in [
            Threads::from([(1, counts(u64::MAX, 0)), (2, counts(1, 0))]),
            Threads::from([(1, counts(0, u64::MAX)), (2, counts(0, 1))]),
            Threads::from([(1, counts(u64::MAX, 0)), (2, counts(0, 1))]),
        ] {
            assert!(linux::delta(&zero, &overflow, 100, 100).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_idle_budget_uses_all_switches_and_labels_only_a_proxy() {
        let usage = |cpu, voluntary, involuntary| super::Usage {
            cpu,
            activity: super::Activity::Threads(counts(voluntary, involuntary)),
        };
        let at_budget = usage(Duration::from_millis(10), 5, 5);
        assert!(at_budget.quiet());
        assert!(!usage(Duration::from_millis(10), 5, 6).quiet());
        assert!(!usage(Duration::from_millis(11), 0, 0).quiet());
        let label = at_budget.to_string();
        assert!(label.contains("5 voluntary / 5 involuntary"));
        assert!(label.contains("wakeup proxy; actual wakeups unavailable"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_keeps_kernel_wakeups_and_refuses_regressing_evidence() {
        let sample = |cpu, switches, wakeups| super::Usage {
            cpu,
            activity: super::Activity::Kernel { switches, wakeups },
        };
        let before = sample(Duration::from_millis(1), 10, 20);
        let usage = sample(Duration::from_millis(11), 20, 30)
            .since(before)
            .unwrap();
        assert!(usage.quiet());
        assert!(
            usage
                .to_string()
                .contains("10 kernel package-idle/interrupt wakeups")
        );
        assert!(!usage.to_string().contains("proxy"));
        assert!(
            !sample(Duration::from_millis(11), 20, 31)
                .since(before)
                .unwrap()
                .quiet()
        );
        for regressed in [
            sample(Duration::ZERO, 20, 30),
            sample(Duration::from_millis(11), 9, 30),
            sample(Duration::from_millis(11), 20, 19),
        ] {
            assert!(regressed.since(before).is_err());
        }
    }
}
