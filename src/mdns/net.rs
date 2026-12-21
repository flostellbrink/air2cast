use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

use socket2::{Domain, Protocol, SockRef, Socket, Type};

pub const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const PORT: u16 = 5353;
/// Keeps a packet inside one 1500 byte Ethernet frame.
pub const MAX_PACKET: usize = 1440;
pub const IFACE_POLL: Duration = Duration::from_secs(3);
/// The longest the worker threads block, which bounds how late they see a stop request.
pub const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Iface {
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
}

impl Iface {
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        u32::from(ip) & mask == u32::from(self.ip) & mask
    }
}

/// Interfaces of VMs, containers, VPNs and Apple peer-to-peer links. A
/// sender that finds us on one of them often cannot connect back over it.
const VIRTUAL_PREFIXES: &[&str] = &[
    "bridge", "vmenet", "vmnet", "vboxnet", "utun", "awdl", "llw", "docker", "br-",
    "veth", "virbr", "tun", "tap", "wg", "zt",
];

fn is_virtual(name: &str) -> bool {
    VIRTUAL_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// IPv4 interfaces that can carry link-local multicast to physical
/// networks, sorted.
pub fn interfaces() -> Vec<Iface> {
    let mut ifaces: Vec<Iface> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.is_oper_up() && !i.is_loopback() && !i.is_p2p())
        .filter(|i| !is_virtual(&i.name))
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => Some(Iface {
                ip: a.ip,
                netmask: a.netmask,
            }),
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect();
    ifaces.sort();
    ifaces.dedup();
    ifaces
}

/// Binds the shared mDNS port. The system responder (mDNSResponder, Avahi)
/// usually holds it too; address and port reuse let every socket receive the
/// multicast traffic.
pub fn bind() -> io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    s.set_multicast_ttl_v4(255)?;
    s.set_ttl_v4(255)?;
    s.set_multicast_loop_v4(true)?;
    s.set_read_timeout(Some(TICK))?;
    Ok(s.into())
}

/// Joins the group on `ifaces`. Failures are ignored: an interface that
/// cannot join is retried on the next poll.
pub fn join(sock: &UdpSocket, ifaces: &[Iface]) {
    for i in ifaces {
        let _ = sock.join_multicast_v4(&GROUP, &i.ip);
    }
}

pub fn leave(sock: &UdpSocket, ifaces: &[Iface]) {
    for i in ifaces {
        let _ = sock.leave_multicast_v4(&GROUP, &i.ip);
    }
}

/// Sends `packets` to the group on `iface`. Errors are ignored because an
/// interface can go away between polls.
pub fn multicast(sock: &UdpSocket, iface: &Iface, packets: &[Vec<u8>]) {
    if SockRef::from(sock).set_multicast_if_v4(&iface.ip).is_err() {
        return;
    }
    for p in packets {
        let _ = sock.send_to(p, SocketAddrV4::new(GROUP, PORT));
    }
}

/// Sends an empty query, which every responder ignores. On macOS the first
/// datagram a socket sends on an interface is often dropped.
pub const PRIME_DELAY: Duration = Duration::from_millis(20);

pub fn prime(sock: &UdpSocket, ifaces: &[Iface]) {
    for i in ifaces {
        multicast(sock, i, &[vec![0; 12]]);
    }
}

/// Receives one datagram, or `None` on timeout or error.
pub fn recv(sock: &UdpSocket, buf: &mut [u8]) -> Option<(usize, SocketAddrV4)> {
    match sock.recv_from(buf) {
        Ok((n, SocketAddr::V4(src))) => Some((n, src)),
        _ => None,
    }
}

/// A random duration in `0..max`.
pub fn jitter(max: Duration) -> Duration {
    let r = RandomState::new().hash_one(std::time::Instant::now());
    max.mul_f64((r >> 11) as f64 / (1u64 << 53) as f64)
}
