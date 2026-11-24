//! Whether the host has a route out, asked without sending a packet:
//! connecting a UDP socket only picks a route and a source address.
use std::net::UdpSocket;

/// Documentation addresses (RFC 5737, RFC 3849): a default route covers
/// them, and nothing is ever sent to them.
const TARGETS: [(&str, &str); 2] = [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")];

/// False only when a family says it has no route and none has one. A
/// socket the system refuses, as in a sandbox, says nothing either way.
pub fn reachable() -> bool {
    let routes = TARGETS.map(|(local, target)| {
        let socket = UdpSocket::bind(local).ok()?;

        match socket.connect(target) {
            Ok(()) => Some(true),
            Err(error) => match error.raw_os_error() {
                Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::EADDRNOTAVAIL) => Some(false),
                _ => None,
            },
        }
    });

    routes.contains(&Some(true)) || !routes.contains(&Some(false))
}
