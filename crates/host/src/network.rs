//! OS-native, zero-dependency, event-driven route and interface watcher.
//!
//! Uses `PF_ROUTE` on macOS and `NETLINK_ROUTE` on Linux, polled via `poll()`
//! alongside a [`Flag::wake_fd`] shutdown descriptor. When OS permissions or
//! sandbox restrictions prevent opening the route socket or reading routing
//! tables, the watcher degrades gracefully to [`NetworkState::Online`] and
//! never fails daemon startup.
use crate::cancel::Flag;
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

/// Maximum messages drained from a route socket per poll wakeup.
const DRAIN_LIMIT: usize = 64;
/// Fixed stack buffer for one route/netlink message.
const MESSAGE_BUFFER: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkState {
    Online,
    Offline,
}

impl NetworkState {
    pub fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }

    fn from_bool(online: bool) -> Self {
        match online {
            true => Self::Online,
            false => Self::Offline,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkEvent {
    /// Connectivity came up.
    Online,
    /// Connectivity went down.
    Offline,
    /// Route or interface changed while staying online.
    Changed,
}

impl NetworkEvent {
    pub fn is_online(self) -> bool {
        !matches!(self, Self::Offline)
    }
}

type EventCallback = Box<dyn FnMut(NetworkEvent) + Send>;

/// Deterministic event injector for offline unit and daemon integration tests.
#[derive(Clone)]
pub struct MockNetwork {
    online: Arc<AtomicBool>,
    callback: Arc<Mutex<EventCallback>>,
}

impl MockNetwork {
    pub fn emit(&self, event: NetworkEvent) {
        self.online.store(event.is_online(), Ordering::Release);
        let mut callback = self
            .callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        callback(event);
    }

    pub fn state(&self) -> NetworkState {
        NetworkState::from_bool(self.online.load(Ordering::Acquire))
    }
}

/// Event-driven network watcher with a bounded lifecycle: stopped and joined
/// cleanly on [`Watcher::stop`] or [`Drop`].
pub struct Watcher {
    stop: Arc<Flag>,
    online: Arc<AtomicBool>,
    active: bool,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// Starts watching OS route/interface changes. Never fails: if the OS
    /// route socket cannot be opened or polled, degrades to
    /// [`NetworkState::Online`] with no background thread.
    pub fn start(on_event: impl FnMut(NetworkEvent) + Send + 'static) -> Self {
        Self::from_parts(open_route_socket, probe, on_event)
    }

    /// Creates an injectable mock watcher that never touches OS network
    /// interfaces or spawns threads.
    pub fn mock(
        initial: NetworkState,
        on_event: impl FnMut(NetworkEvent) + Send + 'static,
    ) -> (Self, MockNetwork) {
        let online = Arc::new(AtomicBool::new(initial.is_online()));
        let mock = MockNetwork {
            online: online.clone(),
            callback: Arc::new(Mutex::new(Box::new(on_event))),
        };
        let watcher = Self {
            stop: Arc::new(Flag::new(false)),
            online,
            active: false,
            thread: None,
        };
        (watcher, mock)
    }

    /// Internal constructor parameterized by socket opener and state probe,
    /// used both by [`Watcher::start`] and deterministic `poll()` tests.
    fn from_parts(
        open: impl FnOnce() -> io::Result<OwnedFd>,
        probe_state: impl Fn() -> NetworkState + Send + 'static,
        mut on_event: impl FnMut(NetworkEvent) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(Flag::new(false));
        let Ok(socket) = open() else {
            return Self {
                stop,
                online: Arc::new(AtomicBool::new(true)),
                active: false,
                thread: None,
            };
        };

        let Ok(wake_fd) = stop.wake_fd() else {
            return Self {
                stop,
                online: Arc::new(AtomicBool::new(true)),
                active: false,
                thread: None,
            };
        };

        let initial = probe_state();
        let online = Arc::new(AtomicBool::new(initial.is_online()));
        let state_ref = online.clone();
        let flag = stop.clone();

        let spawned = std::thread::Builder::new()
            .name("network-watcher".into())
            .spawn(move || {
                watch_loop(
                    socket,
                    wake_fd,
                    &flag,
                    &state_ref,
                    probe_state,
                    &mut on_event,
                );
            });

        match spawned {
            Ok(thread) => Self {
                stop,
                online,
                active: true,
                thread: Some(thread),
            },
            Err(_) => Self {
                stop,
                online: Arc::new(AtomicBool::new(true)),
                active: false,
                thread: None,
            },
        }
    }

    /// Current observed connectivity state.
    pub fn state(&self) -> NetworkState {
        NetworkState::from_bool(self.online.load(Ordering::Acquire))
    }

    /// Whether the OS watcher thread is actively monitoring route events.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Signals the watcher to stop and joins its thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.active = false;
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn watch_loop(
    socket: OwnedFd,
    wake_fd: RawFd,
    stop: &Flag,
    online: &AtomicBool,
    probe_state: impl Fn() -> NetworkState,
    on_event: &mut impl FnMut(NetworkEvent),
) {
    let route_fd = socket.as_raw_fd();
    let mut current = NetworkState::from_bool(online.load(Ordering::Acquire));

    while !stop.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: route_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // SAFETY: both descriptors are valid for the duration of poll().
        let status = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if status < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if stop.load(Ordering::Acquire) || (fds[1].revents & libc::POLLIN != 0) {
            break;
        }

        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }

        if fds[0].revents & libc::POLLIN != 0 {
            let relevant = drain_messages(route_fd);
            if !relevant {
                continue;
            }

            let next = probe_state();
            online.store(next.is_online(), Ordering::Release);

            let event = match (current, next) {
                (NetworkState::Offline, NetworkState::Online) => Some(NetworkEvent::Online),
                (NetworkState::Online, NetworkState::Offline) => Some(NetworkEvent::Offline),
                (NetworkState::Online, NetworkState::Online) => Some(NetworkEvent::Changed),
                (NetworkState::Offline, NetworkState::Offline) => None,
            };
            current = next;

            if let Some(event) = event {
                on_event(event);
            }
        }
    }
}

fn drain_messages(fd: RawFd) -> bool {
    let mut buf = [0u8; MESSAGE_BUFFER];
    let mut saw_relevant = false;

    for _ in 0..DRAIN_LIMIT {
        // SAFETY: `buf` is valid writable memory of length `MESSAGE_BUFFER`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        if is_relevant_message(&buf[..n as usize]) {
            saw_relevant = true;
        }
    }

    saw_relevant
}

/// Probes whether the host currently has at least one non-loopback UP+RUNNING
/// interface with an IP address and a default route. Gracefully degrades to
/// [`NetworkState::Online`] if OS queries are restricted.
pub fn probe() -> NetworkState {
    match (has_non_loopback_up_interface(), has_default_route()) {
        (Ok(true), Ok(true)) => NetworkState::Online,
        (Ok(false), _) | (_, Ok(false)) => NetworkState::Offline,
        // Permission or sandbox restriction: never falsely claim Offline.
        (Err(_), _) | (_, Err(_)) => NetworkState::Online,
    }
}

fn has_non_loopback_up_interface() -> io::Result<bool> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` allocates a linked list freed by `freeifaddrs`.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }

    struct Guard(*mut libc::ifaddrs);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: pointer came from `getifaddrs`.
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }
    let _guard = Guard(list);

    let mut cur = list;
    let mut count = 0usize;
    const MAX_IFADDRS: usize = 4096;

    while !cur.is_null() && count < MAX_IFADDRS {
        count += 1;
        // SAFETY: `cur` is a valid node in the list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;

        let flags = ifa.ifa_flags as i32;
        let up = (flags & libc::IFF_UP) != 0;
        let running = (flags & libc::IFF_RUNNING) != 0;
        let loopback = (flags & libc::IFF_LOOPBACK) != 0;

        if !up || !running || loopback || ifa.ifa_addr.is_null() {
            continue;
        }

        // SAFETY: `ifa_addr` is non-null and points to a valid `sockaddr`.
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family == libc::AF_INET || family == libc::AF_INET6 {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(target_os = "macos")]
fn open_route_socket() -> io::Result<OwnedFd> {
    // SAFETY: standard POSIX socket creation.
    let raw = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created owned file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    // SAFETY: valid owned fd with standard fcntl flags.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd_flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFD);
        if fd_flags < 0
            || libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(fd)
}

#[cfg(target_os = "macos")]
fn is_relevant_message(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        // Test pipes or short synthetic payloads still trigger a probe.
        return true;
    }

    let msg_type = bytes[3] as i32;
    matches!(
        msg_type,
        libc::RTM_ADD
            | libc::RTM_DELETE
            | libc::RTM_CHANGE
            | libc::RTM_NEWADDR
            | libc::RTM_DELADDR
            | libc::RTM_IFINFO
    )
}

#[cfg(target_os = "macos")]
fn has_default_route() -> io::Result<bool> {
    const MAX_SYSCTL_BYTES: usize = 2 * 1024 * 1024;
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_DUMP, 0];
    let mut needed: libc::size_t = 0;

    // SAFETY: querying required buffer size with null output pointer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut needed,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }

    if needed == 0 {
        return Ok(false);
    }
    if needed > MAX_SYSCTL_BYTES {
        return Err(io::Error::other("routing table exceeds bound"));
    }

    let mut buf = vec![0u8; needed];
    let mut len = buf.len();

    // SAFETY: `buf` has `len` writable bytes.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }

    let hdr_size = std::mem::size_of::<libc::rt_msghdr>();
    let mut offset = 0usize;

    while offset + hdr_size <= len {
        // SAFETY: unaligned read of plain C struct within `buf[..len]`.
        let rtm: libc::rt_msghdr =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
        let msglen = usize::from(rtm.rtm_msglen);
        if msglen < hdr_size || offset + msglen > len {
            break;
        }

        let up = (rtm.rtm_flags & libc::RTF_UP) != 0;
        let host = (rtm.rtm_flags & libc::RTF_HOST) != 0;
        let has_dst = (rtm.rtm_addrs & libc::RTA_DST) != 0;

        if up && !host && has_dst {
            let sa_offset = offset + hdr_size;
            if sa_offset + std::mem::size_of::<libc::sockaddr>() <= offset + msglen {
                // SAFETY: within `buf[..len]`.
                let sa: libc::sockaddr =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(sa_offset).cast()) };
                match i32::from(sa.sa_family) {
                    libc::AF_INET
                        if sa_offset + std::mem::size_of::<libc::sockaddr_in>()
                            <= offset + msglen =>
                    {
                        // SAFETY: within `buf[..len]`.
                        let sin: libc::sockaddr_in =
                            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(sa_offset).cast()) };
                        if sin.sin_addr.s_addr == 0 {
                            return Ok(true);
                        }
                    }
                    libc::AF_INET6
                        if sa_offset + std::mem::size_of::<libc::sockaddr_in6>()
                            <= offset + msglen =>
                    {
                        // SAFETY: within `buf[..len]`.
                        let sin6: libc::sockaddr_in6 =
                            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(sa_offset).cast()) };
                        if sin6.sin6_addr.s6_addr == [0u8; 16] {
                            return Ok(true);
                        }
                    }
                    _ => {}
                }
            }
        }

        offset += msglen;
    }

    Ok(false)
}

#[cfg(target_os = "linux")]
fn open_route_socket() -> io::Result<OwnedFd> {
    // SAFETY: standard Linux netlink socket creation.
    let raw = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_ROUTE,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created owned file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    // SAFETY: zero-initialized plain C struct.
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = 0;
    addr.nl_groups = (libc::RTMGRP_LINK
        | libc::RTMGRP_IPV4_IFADDR
        | libc::RTMGRP_IPV6_IFADDR
        | libc::RTMGRP_IPV4_ROUTE
        | libc::RTMGRP_IPV6_ROUTE) as u32;

    // SAFETY: binding valid netlink socket with initialized sockaddr_nl.
    let bound = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if bound < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(fd)
}

#[cfg(target_os = "linux")]
fn is_relevant_message(_bytes: &[u8]) -> bool {
    true
}

#[cfg(target_os = "linux")]
fn has_default_route() -> io::Result<bool> {
    use std::io::Read;

    const MAX_PROC_BYTES: u64 = 256 * 1024;

    let mut opened_any = false;

    if let Ok(file) = std::fs::File::open("/proc/net/route") {
        opened_any = true;
        let mut text = String::new();
        let _ = file.take(MAX_PROC_BYTES).read_to_string(&mut text);
        for line in text.lines().skip(1) {
            let mut cols = line.split_whitespace();
            let _iface = cols.next();
            let dest = cols.next();
            let _gw = cols.next();
            let flags = cols.next().and_then(|f| u32::from_str_radix(f, 16).ok());
            if dest == Some("00000000") && flags.is_some_and(|f| (f & 0x1) != 0) {
                return Ok(true);
            }
        }
    }

    if let Ok(file) = std::fs::File::open("/proc/net/ipv6_route") {
        opened_any = true;
        let mut text = String::new();
        let _ = file.take(MAX_PROC_BYTES).read_to_string(&mut text);
        for line in text.lines() {
            let mut cols = line.split_whitespace();
            let dest = cols.next();
            let prefix = cols.next();
            let flags = cols.nth(6).and_then(|f| u32::from_str_radix(f, 16).ok());
            if dest == Some("00000000000000000000000000000000")
                && prefix == Some("00")
                && flags.is_some_and(|f| (f & 0x1) != 0)
            {
                return Ok(true);
            }
        }
    }

    if !opened_any {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "proc route tables unavailable",
        ));
    }

    Ok(false)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open_route_socket() -> io::Result<OwnedFd> {
    Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn is_relevant_message(_bytes: &[u8]) -> bool {
    true
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn has_default_route() -> io::Result<bool> {
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn pipe_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a valid 2-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: newly created read descriptor from pipe().
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: newly created write descriptor from pipe().
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        // Non-blocking read end so drain_messages does not block.
        // SAFETY: valid owned descriptor.
        unsafe {
            let flags = libc::fcntl(read.as_raw_fd(), libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
        }
        (read, write)
    }

    fn poke(fd: &OwnedFd) {
        let byte = [1u8];
        // SAFETY: valid write end of pipe.
        let n = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), byte.len()) };
        assert_eq!(n, 1);
    }

    #[test]
    fn graceful_degradation_when_socket_cannot_open() {
        let (tx, rx) = mpsc::channel();
        let mut watcher = Watcher::from_parts(
            || Err(io::Error::from_raw_os_error(libc::EPERM)),
            || NetworkState::Offline,
            move |event| {
                let _ = tx.send(event);
            },
        );

        assert_eq!(watcher.state(), NetworkState::Online);
        assert!(!watcher.is_active());
        watcher.stop();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mock_watcher_delivers_deterministic_events() {
        let (tx, rx) = mpsc::channel();
        let (watcher, mock) = Watcher::mock(NetworkState::Online, move |event| {
            let _ = tx.send(event);
        });

        assert_eq!(watcher.state(), NetworkState::Online);
        mock.emit(NetworkEvent::Offline);
        assert_eq!(watcher.state(), NetworkState::Offline);
        mock.emit(NetworkEvent::Online);
        assert_eq!(watcher.state(), NetworkState::Online);
        mock.emit(NetworkEvent::Changed);
        assert_eq!(watcher.state(), NetworkState::Online);

        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            events,
            vec![
                NetworkEvent::Offline,
                NetworkEvent::Online,
                NetworkEvent::Changed,
            ]
        );
    }

    #[test]
    fn poll_loop_emits_transitions_and_stops_cleanly() {
        let (read, write) = pipe_pair();
        let simulated = Arc::new(AtomicBool::new(true));
        let probe_flag = simulated.clone();
        let (tx, rx) = mpsc::channel();

        let mut watcher = Watcher::from_parts(
            move || Ok(read),
            move || NetworkState::from_bool(probe_flag.load(Ordering::Acquire)),
            move |event| {
                let _ = tx.send(event);
            },
        );

        assert!(watcher.is_active());
        assert_eq!(watcher.state(), NetworkState::Online);

        // Online -> Offline
        simulated.store(false, Ordering::Release);
        poke(&write);
        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Offline
        );
        assert_eq!(watcher.state(), NetworkState::Offline);

        // Offline -> Online
        simulated.store(true, Ordering::Release);
        poke(&write);
        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Online
        );
        assert_eq!(watcher.state(), NetworkState::Online);

        // Online -> Online route change
        poke(&write);
        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Changed
        );
        assert_eq!(watcher.state(), NetworkState::Online);

        // Shutdown wakes poll() via Flag::wake_fd() and joins promptly.
        watcher.stop();
        assert!(!watcher.is_active());
    }
}
