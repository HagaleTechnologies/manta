//! MAN-320 (D11): the UDP socket a `[[wsjtx_relay]]` listens on, bound in
//! `manta-cli` and handed to `manta_server::relay::wsjtx::run`, so
//! `manta-server` gains no dependency edge. An IPv4 multicast group sets
//! `SO_REUSEADDR`, binds and joins the group, so it shares the port with
//! other reuse-enabled consumers; a unicast address is a plain bind, so a
//! taken port is a clear startup error rather than a silently shared one.
//!
//! MAN-471: on macOS the multicast listener binds the group address itself
//! (`group:port`), not `0.0.0.0:port`. BSD sockets refuse a second wildcard
//! bind to a port a peer holds unless both set `SO_REUSEPORT`; a bind to
//! the group address is a distinct local address, which `SO_REUSEADDR`
//! alone permits, and still receives the group's datagrams. Elsewhere the
//! wildcard bind with `SO_REUSEADDR` already shares the port.

use anyhow::{anyhow, Result};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};

/// Binds `addr` for a WSJT-X relay, nonblocking (tokio adopts it). The
/// error is the whole operator-facing message (devex 3).
pub(crate) fn bind_wsjtx_socket(addr: SocketAddr) -> Result<UdpSocket> {
    bind(addr).map_err(|e| {
        anyhow!(
            "[[wsjtx_relay]] cannot listen on {addr}: {e} -- another program may own the port; \
             set WSJT-X's UDP Server to a multicast group (e.g. 224.0.0.1) and listen there"
        )
    })
}

fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let socket = match addr {
        SocketAddr::V4(v4) if v4.ip().is_multicast() => {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            s.set_reuse_address(true)?;
            s.bind(&SocketAddrV4::new(multicast_bind_ip(*v4.ip()), v4.port()).into())?;
            s.join_multicast_v4(v4.ip(), &Ipv4Addr::UNSPECIFIED)?;
            UdpSocket::from(s)
        }
        _ => UdpSocket::bind(addr)?,
    };
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// The local address a multicast listener binds: the group itself on
/// macOS (see the module doc), the wildcard elsewhere.
fn multicast_bind_ip(group: Ipv4Addr) -> Ipv4Addr {
    if cfg!(target_os = "macos") {
        group
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_wsjtx_socket_binds_a_unicast_address() {
        let s = bind_wsjtx_socket("127.0.0.1:0".parse().unwrap()).unwrap();
        let local = s.local_addr().unwrap();
        assert_eq!(local.ip(), std::net::IpAddr::from([127, 0, 0, 1]));
        assert_ne!(local.port(), 0);
        // Nonblocking: an empty socket reports WouldBlock instead of waiting.
        let mut buf = [0u8; 16];
        let e = s.recv_from(&mut buf).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[cfg(unix)]
    #[test]
    fn bind_wsjtx_socket_joins_an_ipv4_multicast_group() {
        let s = bind_wsjtx_socket("224.0.0.1:0".parse().unwrap()).unwrap();
        let local = s.local_addr().unwrap();
        assert_eq!(
            local.ip(),
            std::net::IpAddr::from(multicast_bind_ip(Ipv4Addr::new(224, 0, 0, 1)))
        );
        assert_ne!(local.port(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn bind_wsjtx_socket_shares_a_multicast_port_with_a_reuse_enabled_peer() {
        let peer = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        peer.set_reuse_address(true).unwrap();
        peer.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
            .unwrap();
        let peer_addr = peer.local_addr().unwrap().as_socket_ipv4().unwrap();

        let relay = bind_wsjtx_socket(
            SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 1), peer_addr.port()).into(),
        )
        .unwrap();
        let group = Ipv4Addr::new(224, 0, 0, 1);
        assert_eq!(
            relay.local_addr().unwrap(),
            SocketAddr::V4(SocketAddrV4::new(
                multicast_bind_ip(group),
                peer_addr.port()
            ))
        );
        // Inspect the flag rather than waiting for an empty multicast receive.
        assert!(socket2::SockRef::from(&relay).nonblocking().unwrap());
        // The peer still owns its binding after the relay has joined it.
        assert_eq!(
            peer.local_addr().unwrap().as_socket_ipv4().unwrap(),
            peer_addr
        );
    }

    /// MAN-514: the bind-only tests above never read a datagram. This one sends to the
    /// group beside a WSJT-X-shaped peer (wildcard, `SO_REUSEADDR` only) and checks that
    /// both sockets receive every send. Ignored: loopback multicast is unreliable on CI
    /// runners. On a Mac, run `cargo test -p manta-cli --locked --bin manta relay_socket
    /// -- --include-ignored --nocapture`; the procedure and pass rules are in
    /// docs/DECISIONS/2027-01-01-man514-macos-multicast-relay-delivery.md.
    #[cfg(unix)]
    #[test]
    #[ignore = "loopback multicast is unreliable on CI runners; run by hand on a Mac (MAN-514)"]
    fn bind_wsjtx_socket_receives_group_datagrams_beside_a_reuse_enabled_peer() {
        const SENDS: usize = 5;
        let group = Ipv4Addr::new(224, 0, 0, 1);

        // The WSJT-X-shaped peer: address reuse only, wildcard bind, joined.
        let peer = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        peer.set_reuse_address(true).unwrap();
        peer.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
            .unwrap();
        peer.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)
            .unwrap();
        let peer = UdpSocket::from(peer);
        let port = peer.local_addr().unwrap().port();

        let relay = bind_wsjtx_socket(SocketAddrV4::new(group, port).into()).unwrap();
        relay.set_nonblocking(false).unwrap();
        let timeout = Some(std::time::Duration::from_secs(2));
        relay.set_read_timeout(timeout).unwrap();
        peer.set_read_timeout(timeout).unwrap();

        // No IP_MULTICAST_IF: the kernel's default interface, the one the
        // relay joined on (Ipv4Addr::UNSPECIFIED).
        let sender = UdpSocket::bind("0.0.0.0:0").unwrap();
        sender.set_multicast_loop_v4(true).unwrap();
        for i in 0..SENDS {
            sender
                .send_to(format!("man514 {i}").as_bytes(), (group, port))
                .unwrap();
        }

        let count = |s: &UdpSocket| {
            let mut buf = [0u8; 64];
            let mut n = 0;
            while n < SENDS {
                match s.recv_from(&mut buf) {
                    Ok((len, _)) if buf[..len].starts_with(b"man514 ") => n += 1,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            n
        };
        let relay_n = count(&relay);
        let peer_n = count(&peer);
        println!(
            "MAN-514: relay bound {} received {relay_n}/{SENDS}; peer bound {} received {peer_n}/{SENDS}",
            relay.local_addr().unwrap(),
            peer.local_addr().unwrap()
        );
        assert_eq!((relay_n, peer_n), (SENDS, SENDS));
    }

    #[test]
    fn a_taken_unicast_port_names_the_relay() {
        let first = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = first.local_addr().unwrap();
        let err = format!("{:#}", bind_wsjtx_socket(addr).unwrap_err());
        assert!(
            err.starts_with(&format!("[[wsjtx_relay]] cannot listen on {addr}: ")),
            "{err}"
        );
        assert!(
            err.ends_with(
                " -- another program may own the port; set WSJT-X's UDP Server to a multicast \
                 group (e.g. 224.0.0.1) and listen there"
            ),
            "{err}"
        );
    }
}
