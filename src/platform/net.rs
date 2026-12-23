//! Where to send discovery beacons.
//!
//! Windows sends a packet to 255.255.255.255 out of *one* network adapter,
//! the one with the best route. With a VPN, Hyper-V or VirtualBox adapter, or
//! with a separate cable between the two PCs, that can be the wrong one, and
//! then the PCs never find each other. So beacons also go to the broadcast
//! address of every network this PC is on (192.168.1.255 etc.), which Windows
//! routes to the right adapter.

use crate::protocol::PORT;
use std::net::{Ipv4Addr, SocketAddr};

/// Sanity limit; a normal PC has one to five IPv4 addresses.
const MAX_NETWORKS: usize = 16;

/// Broadcast address of the network that `addr`/`mask` is in; `None` if there
/// is no such thing (no address, loopback, or a point-to-point link such as
/// most VPNs).
pub fn subnet_broadcast(addr: Ipv4Addr, mask: Ipv4Addr) -> Option<Ipv4Addr> {
    let (a, m) = (u32::from(addr), u32::from(mask));
    let host_bits = m.count_zeros();
    let contiguous = m.leading_ones() + host_bits == 32;
    // /8 is the widest private network; wider is a broken table entry.
    if addr.is_unspecified() || addr.is_loopback() || !contiguous || !(2..=24).contains(&host_bits)
    {
        return None;
    }
    Some(Ipv4Addr::from(a | !m))
}

/// 255.255.255.255 plus the broadcast address of each of `networks`
/// (address, mask), without duplicates.
pub fn targets_for(networks: &[(Ipv4Addr, Ipv4Addr)]) -> Vec<SocketAddr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    for b in networks
        .iter()
        .filter_map(|&(addr, mask)| subnet_broadcast(addr, mask))
    {
        if !out.contains(&b) && out.len() <= MAX_NETWORKS {
            out.push(b);
        }
    }
    out.into_iter().map(|ip| (ip, PORT).into()).collect()
}

/// Beacon targets for the networks this PC is on right now.
#[cfg(windows)]
pub fn beacon_targets() -> Vec<SocketAddr> {
    targets_for(&local_networks())
}

/// (address, mask) of every IPv4 address of this PC; empty on failure (the
/// limited broadcast still works then).
#[cfg(windows)]
fn local_networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    use windows::Win32::NetworkManagement::IpHelper::{GetIpAddrTable, MIB_IPADDRTABLE};
    let mut size = 0u32;
    // First call: how much room is needed. A few entries extra in case an
    // adapter appears in between. u32 storage gives the right alignment.
    unsafe { GetIpAddrTable(None, &mut size, false) };
    let mut buf = vec![0u32; size as usize / 4 + 64];
    size = (buf.len() * 4) as u32;
    let table = buf.as_mut_ptr().cast::<MIB_IPADDRTABLE>();
    if unsafe { GetIpAddrTable(Some(table), &mut size, false) } != 0 {
        return Vec::new();
    }
    // SAFETY: on success the buffer holds a MIB_IPADDRTABLE with dwNumEntries
    // rows behind it, all inside `buf`.
    let rows = unsafe {
        let n = (*table).dwNumEntries as usize;
        std::slice::from_raw_parts((&raw const (*table).table).cast(), n)
    };
    rows.iter()
        .map(
            |r: &windows::Win32::NetworkManagement::IpHelper::MIB_IPADDRROW_XP| {
                // Network byte order in memory.
                (
                    Ipv4Addr::from(r.dwAddr.to_ne_bytes()),
                    Ipv4Addr::from(r.dwMask.to_ne_bytes()),
                )
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn broadcast_address_of_a_network() {
        let b = |a, m| subnet_broadcast(ip(a), ip(m)).map(|x| x.to_string());
        assert_eq!(b("192.168.1.23", "255.255.255.0").unwrap(), "192.168.1.255");
        assert_eq!(b("10.1.2.3", "255.0.0.0").unwrap(), "10.255.255.255");
        assert_eq!(b("172.20.5.9", "255.255.240.0").unwrap(), "172.20.15.255");
        assert_eq!(b("10.0.0.1", "255.255.255.252").unwrap(), "10.0.0.3");
        // Tailscale and the like, no address yet, loopback, nonsense masks.
        for (a, m) in [
            ("100.101.102.103", "255.255.255.255"),
            ("10.0.0.0", "255.255.255.254"),
            ("0.0.0.0", "0.0.0.0"),
            ("0.0.0.0", "255.255.255.0"),
            ("127.0.0.1", "255.0.0.0"),
            ("192.168.1.2", "255.0.255.0"),
            ("192.168.1.2", "0.0.0.0"),
        ] {
            assert_eq!(b(a, m), None, "{a} {m}");
        }
    }

    #[test]
    fn every_network_once_plus_the_limited_broadcast() {
        let nets = [
            ("192.168.1.10", "255.255.255.0"), // cable
            ("192.168.1.11", "255.255.255.0"), // wifi, same network
            ("192.168.56.1", "255.255.255.0"), // VirtualBox
            ("127.0.0.1", "255.0.0.0"),
        ]
        .map(|(a, m)| (ip(a), ip(m)));
        let t: Vec<String> = targets_for(&nets).iter().map(|a| a.to_string()).collect();
        assert_eq!(
            t,
            [
                "255.255.255.255:47820",
                "192.168.1.255:47820",
                "192.168.56.255:47820"
            ]
        );
        assert_eq!(targets_for(&[]).len(), 1);
    }
}
