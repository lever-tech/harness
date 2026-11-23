//! OS-native, zero-dependency, event-driven route and interface watcher.
//!
//! Uses `PF_ROUTE` on macOS and `NETLINK_ROUTE` on Linux, polled via `poll()`
//! alongside a [`Flag::wake_fd`] shutdown descriptor. Route/interface bursts
//! are coalesced with a bounded debounce window before re-probing. When OS
//! permissions or sandbox restrictions prevent opening the route socket or
//! reading routing tables, the watcher degrades gracefully to
//! [`NetworkState::Online`] and never fails daemon startup.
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
const DRAIN_LIMIT: usize = 256;
/// Fixed stack buffer for one route/netlink message.
const MESSAGE_BUFFER: usize = 4096;
/// Debounce window after a relevant route/interface message so multi-message
/// DHCP/Wi-Fi/VPN transitions coalesce into a single probe and event.
const DEBOUNCE_MS: i32 = 120;
/// Maximum coalesced wakeups under continuous route churn before forcing a probe.
const MAX_COALESCE_POLLS: usize = 8;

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
    ///
    /// If the host is already offline at startup, the watcher thread itself
    /// emits [`NetworkEvent::Offline`] before its first `poll()`, preserving
    /// strict single-producer ordering.
    pub fn start(on_event: impl FnMut(NetworkEvent) + Send + 'static) -> Self {
        Self::from_parts(
            open_route_socket,
            probe,
            DEBOUNCE_MS,
            MAX_COALESCE_POLLS,
            on_event,
        )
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

    /// Internal constructor parameterized by socket opener, state probe, and
    /// coalescing bounds, used both by [`Watcher::start`] and deterministic
    /// `poll()` tests.
    fn from_parts(
        open: impl FnOnce() -> io::Result<OwnedFd>,
        probe_state: impl Fn() -> NetworkState + Send + 'static,
        debounce_ms: i32,
        max_coalesce_polls: usize,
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
                    debounce_ms,
                    max_coalesce_polls,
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

#[allow(clippy::too_many_arguments)]
fn watch_loop(
    socket: OwnedFd,
    wake_fd: RawFd,
    stop: &Flag,
    online: &AtomicBool,
    probe_state: impl Fn() -> NetworkState,
    debounce_ms: i32,
    max_coalesce_polls: usize,
    on_event: &mut impl FnMut(NetworkEvent),
) {
    let route_fd = socket.as_raw_fd();
    let mut current = NetworkState::from_bool(online.load(Ordering::Acquire));

    // Single-producer startup notification: if already offline before the
    // first poll(), emit Offline here so it can never race behind a later
    // Online event from the watcher thread.
    if current == NetworkState::Offline && !stop.load(Ordering::Acquire) {
        on_event(NetworkEvent::Offline);
    }

    let mut pending_polls: usize = 0;
    let mut abnormal_exit = false;

    while !stop.load(Ordering::Acquire) {
        let timeout = if pending_polls > 0 { debounce_ms } else { -1 };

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
        let status = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if status < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            abnormal_exit = true;
            break;
        }

        if stop.load(Ordering::Acquire) || (fds[1].revents & libc::POLLIN != 0) {
            break;
        }

        match handle_route_revents(fds[0].revents, || drain_messages(route_fd)) {
            RouteAction::AbnormalExit => {
                abnormal_exit = true;
                break;
            }
            RouteAction::Relevant => {
                pending_polls = pending_polls.saturating_add(1);
                if debounce_ms <= 0 || pending_polls >= max_coalesce_polls {
                    pending_polls = 0;
                    flush_probe(&probe_state, online, &mut current, on_event);
                }
                continue;
            }
            RouteAction::Continue => {
                if fds[0].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                    continue;
                }
            }
        }

        if status == 0 && pending_polls > 0 {
            pending_polls = 0;
            flush_probe(&probe_state, online, &mut current, on_event);
        }
    }

    // Never leave the daemon stuck Offline if the route socket errors out.
    if abnormal_exit && !stop.load(Ordering::Acquire) && current == NetworkState::Offline {
        online.store(true, Ordering::Release);
        on_event(NetworkEvent::Online);
    }
}

fn flush_probe(
    probe_state: &impl Fn() -> NetworkState,
    online: &AtomicBool,
    current: &mut NetworkState,
    on_event: &mut impl FnMut(NetworkEvent),
) {
    let next = probe_state();
    online.store(next.is_online(), Ordering::Release);

    let event = match (*current, next) {
        (NetworkState::Offline, NetworkState::Online) => Some(NetworkEvent::Online),
        (NetworkState::Online, NetworkState::Offline) => Some(NetworkEvent::Offline),
        (NetworkState::Online, NetworkState::Online) => Some(NetworkEvent::Changed),
        (NetworkState::Offline, NetworkState::Offline) => None,
    };
    *current = next;

    if let Some(event) = event {
        on_event(event);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrainOutcome {
    saw_relevant: bool,
    saw_enobufs: bool,
    fatal_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteAction {
    Continue,
    Relevant,
    AbnormalExit,
}

fn handle_route_revents(
    revents: libc::c_short,
    drain: impl FnOnce() -> DrainOutcome,
) -> RouteAction {
    if revents & (libc::POLLHUP | libc::POLLNVAL) != 0 {
        return RouteAction::AbnormalExit;
    }

    if revents & (libc::POLLIN | libc::POLLERR) != 0 {
        let outcome = drain();
        if outcome.fatal_error {
            return RouteAction::AbnormalExit;
        }
        if (revents & libc::POLLERR) != 0 && !outcome.saw_enobufs && !outcome.saw_relevant {
            return RouteAction::AbnormalExit;
        }
        if outcome.saw_relevant {
            return RouteAction::Relevant;
        }
    }

    RouteAction::Continue
}

fn drain_messages(fd: RawFd) -> DrainOutcome {
    drain_messages_with(|buf| {
        // SAFETY: `buf` is valid writable memory of length `buf.len()`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            Ok(n as usize)
        } else {
            Err(io::Error::last_os_error())
        }
    })
}

fn drain_messages_with(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> DrainOutcome {
    let mut buf = [0u8; MESSAGE_BUFFER];
    let mut outcome = DrainOutcome {
        saw_relevant: false,
        saw_enobufs: false,
        fatal_error: false,
    };

    for _ in 0..DRAIN_LIMIT {
        match read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if is_relevant_message(&buf[..n]) {
                    outcome.saw_relevant = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.raw_os_error() == Some(libc::ENOBUFS) => {
                // Netlink/route socket overflowed during a burst: something changed
                // and we must keep draining until EAGAIN.
                outcome.saw_enobufs = true;
                outcome.saw_relevant = true;
            }
            Err(_) => {
                outcome.fatal_error = true;
                break;
            }
        }
    }

    outcome
}

/// Probes whether the host currently has at least one non-loopback UP+RUNNING
/// interface with a non-link-local IP address and a non-scoped, non-reject
/// default route. Gracefully degrades to [`NetworkState::Online`] if OS
/// queries are restricted.
pub fn probe() -> NetworkState {
    match (has_non_loopback_up_interface(), has_default_route()) {
        (Ok(true), Ok(true)) => NetworkState::Online,
        (Ok(false), _) | (_, Ok(false)) => NetworkState::Offline,
        // Permission or sandbox restriction: never falsely claim Offline.
        (Err(_), _) | (_, Err(_)) => NetworkState::Online,
    }
}

/// Rejects loopback (`127.0.0.0/8`), unspecified (`0.0.0.0`), and IPv4
/// link-local (`169.254.0.0/16`) addresses.
fn is_usable_ipv4(octets: [u8; 4]) -> bool {
    let loopback = octets[0] == 127;
    let unspecified = octets == [0, 0, 0, 0];
    let link_local = octets[0] == 169 && octets[1] == 254;
    !loopback && !unspecified && !link_local
}

/// Rejects loopback (`::1`), unspecified (`::`), and IPv6 link-local
/// (`fe80::/10`) addresses (which stay UP on macOS `utun*`/`awdl0`/`llw0`
/// even when offline).
fn is_usable_ipv6(octets: [u8; 16]) -> bool {
    let unspecified = octets == [0u8; 16];
    let loopback = octets[..15] == [0u8; 15] && octets[15] == 1;
    let link_local = octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80;
    !unspecified && !loopback && !link_local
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
        match family {
            libc::AF_INET => {
                // SAFETY: `sa_family == AF_INET`, so `ifa_addr` points to a `sockaddr_in`.
                let sin: libc::sockaddr_in =
                    unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast()) };
                if is_usable_ipv4(sin.sin_addr.s_addr.to_ne_bytes()) {
                    return Ok(true);
                }
            }
            libc::AF_INET6 => {
                // SAFETY: `sa_family == AF_INET6`, so `ifa_addr` points to a `sockaddr_in6`.
                let sin6: libc::sockaddr_in6 =
                    unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast()) };
                if is_usable_ipv6(sin6.sin6_addr.s6_addr) {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }

    Ok(false)
}

#[cfg(target_os = "macos")]
const RTF_IFSCOPE: i32 = 0x0100_0000;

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
    const SYSCTL_ATTEMPTS: usize = 3;

    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_DUMP, 0];

    for _ in 0..SYSCTL_ATTEMPTS {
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

        // Leave headroom so a concurrent route insertion does not fail with ENOMEM.
        let cap = needed
            .saturating_add(needed / 8)
            .saturating_add(4096)
            .min(MAX_SYSCTL_BYTES);
        let mut buf = vec![0u8; cap];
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
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(err);
        }

        return Ok(parse_rt_dump(&buf[..len]));
    }

    Err(io::Error::from_raw_os_error(libc::ENOMEM))
}

/// Pure parser for macOS `NET_RT_DUMP` routing table dumps.
///
/// Rejects interface-scoped (`RTF_IFSCOPE`), host (`RTF_HOST`), reject
/// (`RTF_REJECT`), and blackhole (`RTF_BLACKHOLE`) routes, and handles both
/// full and compressed BSD routing `sockaddr` payloads safely via `sa_len`.
#[cfg(target_os = "macos")]
fn parse_rt_dump(buf: &[u8]) -> bool {
    let hdr_size = std::mem::size_of::<libc::rt_msghdr>();
    let mut offset = 0usize;

    while offset + hdr_size <= buf.len() {
        // SAFETY: unaligned read of plain C struct within `buf`.
        let rtm: libc::rt_msghdr =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
        let msglen = usize::from(rtm.rtm_msglen);
        if msglen < hdr_size || offset + msglen > buf.len() {
            break;
        }

        let up = (rtm.rtm_flags & libc::RTF_UP) != 0;
        let excluded = (rtm.rtm_flags
            & (libc::RTF_HOST | RTF_IFSCOPE | libc::RTF_REJECT | libc::RTF_BLACKHOLE))
            != 0;
        let has_dst = (rtm.rtm_addrs & libc::RTA_DST) != 0;

        if up && !excluded && has_dst {
            let entry_end = offset + msglen;
            let mut pos = offset + hdr_size;
            // Need at least `sa_len` + `sa_family` (2 bytes) for `RTA_DST`.
            if pos + 2 <= entry_end {
                let dst_len = usize::from(buf[pos]);
                let dst_family = i32::from(buf[pos + 1]);
                let addr_spec = match dst_family {
                    // `sockaddr_in`: sa_len(1), sa_family(1), sin_port(2), sin_addr(4).
                    libc::AF_INET => Some((4usize, 4usize)),
                    // `sockaddr_in6`: sa_len(1), sa_family(1), sin6_port(2),
                    // sin6_flowinfo(4), sin6_addr(16).
                    libc::AF_INET6 => Some((8usize, 16usize)),
                    _ => None,
                };

                if let Some((addr_offset, addr_len)) = addr_spec
                    && dst_len <= entry_end - pos
                    && is_compressed_zero_addr(&buf[pos..pos + dst_len], addr_offset, addr_len)
                {
                    if (rtm.rtm_addrs & libc::RTA_NETMASK) == 0 {
                        return true;
                    }

                    pos = pos.saturating_add(bsd_sa_step(dst_len));

                    let mut valid = true;
                    if (rtm.rtm_addrs & libc::RTA_GATEWAY) != 0 {
                        if pos < entry_end {
                            let gw_len = usize::from(buf[pos]);
                            if gw_len <= entry_end - pos {
                                pos = pos.saturating_add(bsd_sa_step(gw_len));
                            } else {
                                valid = false;
                            }
                        } else {
                            valid = false;
                        }
                    }

                    if valid && pos < entry_end {
                        let mask_len = usize::from(buf[pos]);
                        if mask_len <= entry_end - pos
                            && is_compressed_zero_addr(
                                &buf[pos..pos + mask_len],
                                addr_offset,
                                addr_len,
                            )
                        {
                            return true;
                        }
                    }
                }
            }
        }

        offset += msglen;
    }

    false
}

/// Advances past one BSD routing `sockaddr` using 4-byte alignment (or 4 bytes
/// when `sa_len == 0`).
#[cfg(target_os = "macos")]
fn bsd_sa_step(sa_len: usize) -> usize {
    if sa_len == 0 { 4 } else { (sa_len + 3) & !3 }
}

/// Checks whether the address field starting at `addr_offset` (of width
/// `addr_len`) in a possibly-compressed BSD `sockaddr` slice is all zeros.
/// Bytes omitted past `sa.len()` are implicitly zero in BSD routing dumps.
#[cfg(target_os = "macos")]
fn is_compressed_zero_addr(sa: &[u8], addr_offset: usize, addr_len: usize) -> bool {
    if sa.len() <= addr_offset {
        return true;
    }
    let end = sa.len().min(addr_offset + addr_len);
    sa[addr_offset..end].iter().all(|&b| b == 0)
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
        if parse_proc_route(&text) {
            return Ok(true);
        }
    }

    if let Ok(file) = std::fs::File::open("/proc/net/ipv6_route") {
        opened_any = true;
        let mut text = String::new();
        let _ = file.take(MAX_PROC_BYTES).read_to_string(&mut text);
        if parse_proc_ipv6_route(&text) {
            return Ok(true);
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

/// Pure parser for Linux `/proc/net/route`.
///
/// Requires a non-loopback interface, `0.0.0.0/0` destination & mask, `RTF_UP`
/// (`0x1`), and neither `RTF_HOST` (`0x4`) nor `RTF_REJECT` (`0x200`).
#[cfg(any(target_os = "linux", test))]
fn parse_proc_route(text: &str) -> bool {
    const RTF_UP: u32 = 0x1;
    const RTF_HOST: u32 = 0x4;
    const RTF_REJECT: u32 = 0x200;

    for line in text.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let iface = cols.next();
        let dest = cols.next();
        let _gw = cols.next();
        let flags = cols.next().and_then(|f| u32::from_str_radix(f, 16).ok());
        // Skip RefCnt, Use, Metric to reach Mask (column 7).
        let mask = cols.nth(3);

        if iface.is_some_and(|name| name != "lo")
            && dest == Some("00000000")
            && mask == Some("00000000")
            && flags.is_some_and(|f| (f & RTF_UP) != 0 && (f & (RTF_HOST | RTF_REJECT)) == 0)
        {
            return true;
        }
    }

    false
}

/// Pure parser for Linux `/proc/net/ipv6_route`.
///
/// Requires `::/0`, `RTF_UP` (`0x1`), no `RTF_REJECT` (`0x200`), and a
/// non-loopback device (excluding Linux's permanent `ip6_null_entry` on `lo`).
#[cfg(any(target_os = "linux", test))]
fn parse_proc_ipv6_route(text: &str) -> bool {
    const RTF_UP: u32 = 0x1;
    const RTF_REJECT: u32 = 0x200;

    for line in text.lines() {
        let mut cols = line.split_whitespace();
        let dest = cols.next();
        let prefix = cols.next();
        // Skip src, src_prefix, next_hop, metric, refcnt, use -> flags (col 8).
        let flags = cols.nth(6).and_then(|f| u32::from_str_radix(f, 16).ok());
        let device = cols.next();

        if dest == Some("00000000000000000000000000000000")
            && prefix == Some("00")
            && device.is_some_and(|name| name != "lo")
            && flags.is_some_and(|f| (f & RTF_UP) != 0 && (f & RTF_REJECT) == 0)
        {
            return true;
        }
    }

    false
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
            0,
            0,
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
            0,
            0,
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

    #[test]
    fn poll_loop_coalesces_burst_and_degrades_to_online_on_socket_hangup() {
        let (read, write) = pipe_pair();
        let simulated = Arc::new(AtomicBool::new(false));
        let probe_flag = simulated.clone();
        let (tx, rx) = mpsc::channel();

        // Starts Offline: single producer emits Offline before first poll().
        let mut watcher = Watcher::from_parts(
            move || Ok(read),
            move || NetworkState::from_bool(probe_flag.load(Ordering::Acquire)),
            20,
            8,
            move |event| {
                let _ = tx.send(event);
            },
        );

        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Offline
        );
        assert_eq!(watcher.state(), NetworkState::Offline);

        // Burst of 5 route messages while transitioning to Online coalesces into one event.
        simulated.store(true, Ordering::Release);
        for _ in 0..5 {
            poke(&write);
        }
        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Online
        );
        assert!(rx.try_recv().is_err(), "burst should coalesce to one event");

        // Transition back to Offline, then close the write end (POLLHUP):
        // abnormal loop exit must degrade back to Online rather than sticking Offline.
        simulated.store(false, Ordering::Release);
        poke(&write);
        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Offline
        );
        drop(write);
        assert_eq!(
            rx.recv_timeout(lh_testkit::HANG).unwrap(),
            NetworkEvent::Online
        );
        assert_eq!(watcher.state(), NetworkState::Online);

        watcher.stop();
    }

    #[test]
    fn interface_address_filter_rejects_link_local_loopback_and_unspecified() {
        assert!(!is_usable_ipv4([127, 0, 0, 1]));
        assert!(!is_usable_ipv4([0, 0, 0, 0]));
        assert!(!is_usable_ipv4([169, 254, 10, 20]));
        assert!(is_usable_ipv4([192, 168, 1, 10]));
        assert!(is_usable_ipv4([10, 0, 0, 2]));

        assert!(!is_usable_ipv6([0; 16]));
        assert!(!is_usable_ipv6([
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1
        ]));
        // fe80::1 (link-local, e.g. macOS utun/awdl0/llw0)
        assert!(!is_usable_ipv6([
            0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1
        ]));
        // febf::1 (top of fe80::/10)
        assert!(!is_usable_ipv6([
            0xfe, 0xbf, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1
        ]));
        // 2001:db8::1 (global unicast)
        assert!(is_usable_ipv6([
            0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1
        ]));
    }

    #[test]
    fn linux_proc_route_parsers_reject_loopback_reject_and_host_routes() {
        let v4_only_lo_and_reject = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
lo\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0
eth0\t00000000\t0101A8C0\t0203\t0\t0\t100\t00000000\t0\t0\t0
eth0\t00000000\t0101A8C0\t0005\t0\t0\t100\t00000000\t0\t0\t0
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000080\t0\t0\t0
";
        assert!(!parse_proc_route(v4_only_lo_and_reject));

        let v4_real_default = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
";
        assert!(parse_proc_route(v4_real_default));

        // Linux permanent `ip6_null_entry` on `lo` with RTF_UP | RTF_REJECT (0x201).
        let v6_lo_reject = "\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200201 lo
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000201 eth0
";
        assert!(!parse_proc_ipv6_route(v6_lo_reject));

        let v6_real_default = "\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000001 00000000 00000003 eth0
";
        assert!(parse_proc_ipv6_route(v6_real_default));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rt_dump_parser_filters_ifscope_reject_blackhole_and_handles_compressed_sockaddr() {
        fn build_entry(flags: i32, sa_bytes: &[u8]) -> Vec<u8> {
            let hdr_size = std::mem::size_of::<libc::rt_msghdr>();
            let total = hdr_size + sa_bytes.len();
            // SAFETY: zero-initialized plain C struct.
            let mut rtm: libc::rt_msghdr = unsafe { std::mem::zeroed() };
            rtm.rtm_msglen = total as u16;
            rtm.rtm_version = libc::RTM_VERSION as u8;
            rtm.rtm_flags = flags;
            rtm.rtm_addrs = libc::RTA_DST;

            let mut out = vec![0u8; total];
            // SAFETY: copying `rt_msghdr` bytes into `out[..hdr_size]`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&rtm as *const libc::rt_msghdr).cast::<u8>(),
                    out.as_mut_ptr(),
                    hdr_size,
                );
            }
            out[hdr_size..].copy_from_slice(sa_bytes);
            out
        }

        // Full IPv4 0.0.0.0 sockaddr_in (16 bytes).
        let mut v4_zero = [0u8; 16];
        v4_zero[0] = 16;
        v4_zero[1] = libc::AF_INET as u8;

        // Interface-scoped, reject, and blackhole default routes must all be ignored.
        let mut ignored = Vec::new();
        ignored.extend(build_entry(
            libc::RTF_UP | libc::RTF_GATEWAY | RTF_IFSCOPE,
            &v4_zero,
        ));
        ignored.extend(build_entry(libc::RTF_UP | libc::RTF_REJECT, &v4_zero));
        ignored.extend(build_entry(libc::RTF_UP | libc::RTF_BLACKHOLE, &v4_zero));
        assert!(!parse_rt_dump(&ignored));

        // Compressed IPv6 default route with sa_len == 4 (< size_of::<sockaddr_in6>()).
        let compressed_v6_zero = [4u8, libc::AF_INET6 as u8, 0, 0];
        let valid_compressed = build_entry(libc::RTF_UP | libc::RTF_GATEWAY, &compressed_v6_zero);
        assert!(parse_rt_dump(&valid_compressed));

        // Non-zero IPv4 destination (10.0.0.0) with compressed sa_len == 5 must NOT match.
        let compressed_v4_nonzero = [5u8, libc::AF_INET as u8, 0, 0, 10];
        let nonzero_entry = build_entry(libc::RTF_UP | libc::RTF_GATEWAY, &compressed_v4_nonzero);
        assert!(!parse_rt_dump(&nonzero_entry));
    }

    #[test]
    fn pollerr_with_enobufs_recovers_while_other_errors_and_hup_exit() {
        use std::collections::VecDeque;

        // Linux NETLINK_ROUTE sets POLLERR when sk_err == ENOBUFS; draining
        // ENOBUFS followed by WouldBlock must keep the watcher alive and trigger
        // a re-probe.
        let mut seq = VecDeque::from([
            Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
            Err(io::Error::from(io::ErrorKind::WouldBlock)),
        ]);
        let action = handle_route_revents(libc::POLLERR, || {
            drain_messages_with(|_| seq.pop_front().unwrap())
        });
        assert_eq!(action, RouteAction::Relevant);

        // Non-ENOBUFS read error under POLLERR must exit abnormally.
        let mut seq = VecDeque::from([Err(io::Error::from_raw_os_error(libc::EIO))]);
        let action = handle_route_revents(libc::POLLERR, || {
            drain_messages_with(|_| seq.pop_front().unwrap())
        });
        assert_eq!(action, RouteAction::AbnormalExit);

        // Sticky POLLERR with immediate WouldBlock (no ENOBUFS, no data) must
        // exit abnormally instead of spinning.
        let mut seq = VecDeque::from([Err(io::Error::from(io::ErrorKind::WouldBlock))]);
        let action = handle_route_revents(libc::POLLERR, || {
            drain_messages_with(|_| seq.pop_front().unwrap())
        });
        assert_eq!(action, RouteAction::AbnormalExit);

        // POLLHUP and POLLNVAL exit immediately without draining.
        let mut called = false;
        assert_eq!(
            handle_route_revents(libc::POLLHUP, || {
                called = true;
                DrainOutcome {
                    saw_relevant: true,
                    saw_enobufs: true,
                    fatal_error: false,
                }
            }),
            RouteAction::AbnormalExit
        );
        assert!(!called);
        assert_eq!(
            handle_route_revents(libc::POLLNVAL, || {
                called = true;
                DrainOutcome {
                    saw_relevant: true,
                    saw_enobufs: true,
                    fatal_error: false,
                }
            }),
            RouteAction::AbnormalExit
        );
        assert!(!called);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rt_dump_parser_requires_zero_netmask_when_rta_netmask_present() {
        fn push_sa(buf: &mut Vec<u8>, sa: &[u8]) {
            buf.extend_from_slice(sa);
            let step = bsd_sa_step(sa.first().copied().map(usize::from).unwrap_or(0));
            if sa.len() < step {
                buf.resize(buf.len() + (step - sa.len()), 0);
            }
        }

        fn build_addrs_entry(flags: i32, addrs: i32, sockaddrs: &[&[u8]]) -> Vec<u8> {
            let hdr_size = std::mem::size_of::<libc::rt_msghdr>();
            let mut payload = Vec::new();
            for sa in sockaddrs {
                push_sa(&mut payload, sa);
            }
            let total = hdr_size + payload.len();
            // SAFETY: zero-initialized plain C struct.
            let mut rtm: libc::rt_msghdr = unsafe { std::mem::zeroed() };
            rtm.rtm_msglen = total as u16;
            rtm.rtm_version = libc::RTM_VERSION as u8;
            rtm.rtm_flags = flags;
            rtm.rtm_addrs = addrs;

            let mut out = vec![0u8; total];
            // SAFETY: copying `rt_msghdr` bytes into `out[..hdr_size]`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&rtm as *const libc::rt_msghdr).cast::<u8>(),
                    out.as_mut_ptr(),
                    hdr_size,
                );
            }
            out[hdr_size..].copy_from_slice(&payload);
            out
        }

        let mut v4_zero = [0u8; 16];
        v4_zero[0] = 16;
        v4_zero[1] = libc::AF_INET as u8;

        let mut v4_gw = [0u8; 16];
        v4_gw[0] = 16;
        v4_gw[1] = libc::AF_INET as u8;
        v4_gw[4..8].copy_from_slice(&[192, 168, 1, 1]);

        // 0.0.0.0/8 (compressed netmask with 255.0.0.0) must NOT count as default route.
        let v4_slash8_mask = [5u8, 0, 0, 0, 255];
        let v4_non_default = build_addrs_entry(
            libc::RTF_UP | libc::RTF_GATEWAY,
            libc::RTA_DST | libc::RTA_GATEWAY | libc::RTA_NETMASK,
            &[&v4_zero, &v4_gw, &v4_slash8_mask],
        );
        assert!(!parse_rt_dump(&v4_non_default));

        // 0.0.0.0/0 with sa_len == 0 netmask MUST count as default route.
        let zero_len_mask = [0u8, 0, 0, 0];
        let v4_default_zero_len = build_addrs_entry(
            libc::RTF_UP | libc::RTF_GATEWAY,
            libc::RTA_DST | libc::RTA_GATEWAY | libc::RTA_NETMASK,
            &[&v4_zero, &v4_gw, &zero_len_mask],
        );
        assert!(parse_rt_dump(&v4_default_zero_len));

        // ::/96 (non-zero IPv6 netmask) must NOT count as default route.
        let mut v6_zero = [0u8; 28];
        v6_zero[0] = 28;
        v6_zero[1] = libc::AF_INET6 as u8;

        let mut v6_gw = [0u8; 28];
        v6_gw[0] = 28;
        v6_gw[1] = libc::AF_INET6 as u8;
        v6_gw[8] = 0xfe;
        v6_gw[9] = 0x80;
        v6_gw[23] = 1;

        let mut v6_slash96_mask = [0u8; 20];
        v6_slash96_mask[0] = 20;
        v6_slash96_mask[1] = 0; // kernel often leaves sa_family = AF_UNSPEC
        v6_slash96_mask[8..20].fill(0xff);
        let v6_non_default = build_addrs_entry(
            libc::RTF_UP | libc::RTF_GATEWAY,
            libc::RTA_DST | libc::RTA_GATEWAY | libc::RTA_NETMASK,
            &[&v6_zero, &v6_gw, &v6_slash96_mask],
        );
        assert!(!parse_rt_dump(&v6_non_default));

        // ::/0 with full zero IPv6 netmask MUST count as default route.
        let v6_zero_mask = [4u8, 0, 0, 0];
        let v6_default = build_addrs_entry(
            libc::RTF_UP | libc::RTF_GATEWAY,
            libc::RTA_DST | libc::RTA_GATEWAY | libc::RTA_NETMASK,
            &[&v6_zero, &v6_gw, &v6_zero_mask],
        );
        assert!(parse_rt_dump(&v6_default));
    }
}
