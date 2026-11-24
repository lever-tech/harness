//! Whether the host has a route out, asked without sending a packet:
//! connecting a UDP socket only picks a route and a source address.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

/// Documentation addresses (RFC 5737, RFC 3849): a default route covers
/// them, and nothing is ever sent to them.
const TARGETS: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9),
    SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
        9,
    ),
];

/// Whether there is a route to `peer`, the address last connected for the
/// origin, or to anywhere: a peer of one family says nothing of the other.
pub fn reachable(peer: Option<SocketAddr>) -> bool {
    online(peer.into_iter().chain(TARGETS).map(route))
}

/// False only when a route is refused and none found. A socket the system
/// refuses, as in a sandbox, says nothing.
fn online(routes: impl Iterator<Item = Option<bool>>) -> bool {
    let routes: Vec<_> = routes.collect();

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

#[test]
fn offline_only_when_a_route_is_refused_and_none_found() {
    let cases = [
        (&[Some(false), Some(true), Some(false)][..], true),
        (&[None, None], true),
        (&[Some(false), None, Some(false)], false),
    ];

    for (routes, expected) in cases {
        assert_eq!(online(routes.iter().copied()), expected, "{routes:?}");
    }
}
