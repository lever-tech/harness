//! Whether the host has a route out, asked without sending a packet:
//! connecting a UDP socket only picks a route and a source address.
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

/// Documentation addresses (RFC 5737, RFC 3849): a default route covers
/// them, and nothing is ever sent to them.
const TARGETS: [SocketAddr; 2] = [
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9),
    SocketAddr::new(
        std::net::IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
        9,
    ),
];

/// Whether there is a route to `peer`, the address last connected for the
/// origin; without one, to anywhere. False only when one is refused and
/// none found. A socket the system refuses, as in a sandbox, says nothing.
pub fn reachable(peer: Option<SocketAddr>) -> bool {
    let routes: Vec<_> = match peer {
        Some(peer) => vec![route(peer)],
        None => TARGETS.map(route).to_vec(),
    };

    routes.contains(&Some(true)) || !routes.contains(&Some(false))
}

fn route(target: SocketAddr) -> Option<bool> {
    let local = match target {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = UdpSocket::bind(local).ok()?;

    match socket.connect(target) {
        Ok(()) => Some(true),
        Err(error) => match error.raw_os_error() {
            Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::EADDRNOTAVAIL) => Some(false),
            _ => None,
        },
    }
}
