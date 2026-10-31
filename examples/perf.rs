//! `mk perf`: the performance budgets that exist so far, measured on a
//! release build in a temporary HOME whose provider is a loopback peer,
//! asked once, by P3. Prints one `budget:` row per measure against its target; a
//! missed budget is a finding, not a failure. Real time is the point here, so
//! this is no test.
//!
//! P2 key to frame: from a key written to the terminal to the end of the
//! frame that shows it. P4 idle CPU: what the view and its runtime spend over
//! 10 s with nothing to do. P3 admission to request: from the Enter that
//! sends a prompt to the peer reading the request it makes.
use serde_json::json;
use std::{
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// Keys P2 times.
const KEYS: usize = 40;
const KEY_BUDGET: Duration = Duration::from_millis(16);
const ADMISSION_BUDGET: Duration = Duration::from_millis(50);
/// How long P4 watches an idle view.
const IDLE: Duration = Duration::from_secs(10);
/// The end of every frame the view writes while it waits in Insert mode: the
/// cursor shown again.
const FRAME_END: &[u8] = b"\x1b[?25h";

fn main() {
    let binary = std::env::args()
        .nth(1)
        .expect("usage: perf PATH-TO-RELEASE-LH");
    let tmp = lh_testkit::tempdir();
    // The provider: it notes when each request has arrived, then answers.
    let peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/model", peer.local_addr().unwrap());
    let (asked, arrived) = mpsc::channel();
    thread::spawn(move || {
        for mut stream in peer.incoming().map_while(Result::ok) {
            lh_testkit::read_request(&mut stream);
            let _ = asked.send(Instant::now());
            let _ = stream.write_all(&lh_testkit::response(&lh_testkit::chat(None)));
        }
    });
    configure(tmp.path(), &endpoint);
    let mut view = Pty::start(&binary, tmp.path());
    view.frame(Duration::from_secs(10))
        .expect("the view drew no first frame");
    let runtime = lh_testkit::runtime_socket(tmp.path())
        .and_then(|socket| lh_testkit::runtime_pid(&socket))
        .expect("the view's runtime");

    // P2: each key on its own, once the frame before it is written.
    let mut times = Vec::new();
    for _ in 0..KEYS {
        view.drain();
        let sent = Instant::now();
        view.send(b"x");
        if view.frame(Duration::from_secs(1)).is_some() {
            times.push(sent.elapsed());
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
        verdict(times.len() == KEYS && median <= KEY_BUDGET),
    );

    // P4: settle, then measure the view and the runtime over the window.
    thread::sleep(Duration::from_secs(1));
    view.drain();
    let pid = view.child.id() as libc::pid_t;
    let before = (Usage::of(pid), Usage::of(runtime));
    thread::sleep(IDLE);
    let after = (Usage::of(pid), Usage::of(runtime));
    let written = view.drain();
    let (view_used, runtime_used) = (after.0 - before.0, after.1 - before.1);
    println!(
        "budget: P4 idle {} s, view: {}; runtime: {}; {written} bytes drawn (target ~0: no wakeups without a cause) {}",
        IDLE.as_secs(),
        view_used,
        runtime_used,
        verdict(view_used.quiet() && runtime_used.quiet() && written == 0),
    );

    // P3: the prompt P2 typed, sent.
    view.drain();
    let sent = Instant::now();
    view.send(b"\r");
    let took = arrived
        .recv_timeout(Duration::from_secs(5))
        .map(|at| at - sent);
    println!(
        "budget: P3 admission to request on loopback: {} (target <= {} ms) {}",
        took.map_or("no request".into(), |took| format!("{:.2} ms", ms(took))),
        ADMISSION_BUDGET.as_millis(),
        verdict(took.is_ok_and(|took| took <= ADMISSION_BUDGET)),
    );
    view.frame(Duration::from_secs(5));

    view.send(b"\x04");
    view.exit();
    // The runtime leaves once its last view has; one that stays is stopped.
    let start = Instant::now();
    // SAFETY: signal 0 only checks that the process exists.
    while unsafe { libc::kill(runtime, 0) } == 0 && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: the runtime's PID came from its socket's peer just now.
    unsafe { libc::kill(runtime, libc::SIGTERM) };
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
    lh_testkit::write(
        &dir.join("config.yaml"),
        lh_testkit::config(
            json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true}),
        ),
    );
}

/// What one process spent: CPU time, context switches, and wakeups where the
/// system counts them.
#[derive(Clone, Copy, Default)]
struct Usage {
    cpu: Duration,
    switches: u64,
    wakeups: u64,
}
impl std::ops::Sub for Usage {
    type Output = Usage;
    fn sub(self, before: Usage) -> Usage {
        Usage {
            cpu: self.cpu.saturating_sub(before.cpu),
            switches: self.switches.saturating_sub(before.switches),
            wakeups: self.wakeups.saturating_sub(before.wakeups),
        }
    }
}
impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cpu {:.2} ms, {} context switches, {} wakeups",
            ms(self.cpu),
            self.switches,
            self.wakeups
        )
    }
}
impl Usage {
    /// About nothing: no more than one switch a second, and under a
    /// millisecond of CPU a second.
    fn quiet(&self) -> bool {
        let seconds = IDLE.as_secs();
        self.switches <= seconds && self.cpu <= Duration::from_millis(seconds)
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
        unsafe { libc::mach_timebase_info(&mut base) };
        if read != size || used != 0 || base.denom == 0 {
            return Usage::default();
        }
        let ticks = task.pti_total_user + task.pti_total_system;
        Usage {
            cpu: Duration::from_nanos(ticks * u64::from(base.numer) / u64::from(base.denom)),
            switches: task.pti_csw as u64,
            wakeups: rusage.ri_pkg_idle_wkups + rusage.ri_interrupt_wkups,
        }
    }
    #[cfg(target_os = "linux")]
    fn of(pid: libc::pid_t) -> Usage {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // Fields after the command's closing parenthesis: utime and stime
        // are the 12th and 13th of them.
        let fields: Vec<u64> = (stat.rsplit_once(')').map_or("", |(_, rest)| rest))
            .split_whitespace()
            .map(|field| field.parse().unwrap_or(0))
            .collect();
        // SAFETY: sysconf takes no pointers.
        let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
        let ticks = fields.get(11).copied().unwrap_or(0) + fields.get(12).copied().unwrap_or(0);
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let count = |name: &str| {
            (status.lines())
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };
        let voluntary = count("voluntary_ctxt_switches:");
        Usage {
            cpu: Duration::from_millis(ticks * 1000 / tick),
            switches: voluntary + count("nonvoluntary_ctxt_switches:"),
            wakeups: voluntary,
        }
    }
}

/// The view in a terminal of its own.
struct Pty {
    master: File,
    _slave: File,
    child: Child,
}
impl Pty {
    fn start(binary: &str, root: &Path) -> Pty {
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
        command
            // Real time: the spinner and the runtime's timers run as a
            // user's would.
            .env_remove("LH_CLOCK")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        let slave_fd = slave.as_raw_fd();
        // SAFETY: setsid and TIOCSCTTY are async-signal-safe and allocate
        // nothing; `slave_fd` stays open across the fork until exec.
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
        }
    }
    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }
    /// What the view wrote and nobody read yet, as a count of bytes.
    fn drain(&mut self) -> usize {
        let mut bytes = [0; 65536];
        let mut total = 0;
        while let Ok(n @ 1..) = self.master.read(&mut bytes) {
            total += n;
        }
        total
    }
    /// Wait up to `wait` for the end of a frame.
    fn frame(&mut self, wait: Duration) -> Option<()> {
        let end = Instant::now() + wait;
        let mut seen = Vec::new();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let mut fd = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis() as libc::c_int) };
            if ready <= 0 {
                return None;
            }
            let mut bytes = [0; 65536];
            while let Ok(n @ 1..) = self.master.read(&mut bytes) {
                seen.extend_from_slice(&bytes[..n]);
            }
            if seen
                .windows(FRAME_END.len())
                .any(|window| window == FRAME_END)
            {
                return Some(());
            }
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
