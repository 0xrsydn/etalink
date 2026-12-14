//! Network address classes that a private listener and client may use.
//!
//! The private API carries bearer secrets over plain HTTP. That is acceptable
//! only on a path that is already private and encrypted: the loopback
//! interface, or a Tailscale tailnet, whose WireGuard tunnels encrypt and
//! authenticate every peer. Everything else — wildcard addresses, LAN
//! addresses, public addresses — is refused.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// True for loopback addresses, including IPv4-mapped IPv6 loopback.
///
/// `0.0.0.0` and `::` are deliberately not loopback: they accept traffic from
/// every interface.
pub fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// True for a Tailscale node address.
///
/// Tailscale assigns IPv4 addresses from the shared address space
/// `100.64.0.0/10` and IPv6 addresses from `fd7a:115c:a1e0::/48`. The IPv4
/// range is also used by carrier-grade NAT, so a host must bind or connect to
/// such an address only when it is a tailnet member; the operator names the
/// literal address, so this check never widens a listener to other networks.
pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailnet_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_tailnet_v4(v4),
            None => is_tailnet_v6(v6),
        },
    }
}

/// True when a private listener or client may use this address.
pub fn is_private_transport(ip: IpAddr) -> bool {
    is_loopback(ip) || is_tailnet(ip)
}

fn is_tailnet_v4(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && (64..=127).contains(&second)
}

fn is_tailnet_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn loopback_and_tailnet_addresses_are_private_transport() {
        for accepted in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "100.64.0.1",
            "100.100.100.100",
            "100.127.255.254",
            "fd7a:115c:a1e0::1",
            "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240",
            "::ffff:100.64.0.1",
        ] {
            assert!(is_private_transport(ip(accepted)), "{accepted}");
        }
    }

    #[test]
    fn wildcard_lan_and_public_addresses_are_refused() {
        for refused in [
            "0.0.0.0",
            "::",
            "100.63.255.255",
            "100.128.0.0",
            "10.0.0.1",
            "192.168.1.10",
            "172.16.0.1",
            "1.1.1.1",
            "fd00::1",
            "fd7a:115c:a1e1::1",
            "2001:db8::1",
            "::ffff:192.168.1.10",
        ] {
            assert!(!is_private_transport(ip(refused)), "{refused}");
        }
    }

    #[test]
    fn tailnet_is_not_loopback() {
        assert!(!is_loopback(ip("100.64.0.1")));
        assert!(is_tailnet(ip("100.64.0.1")));
        assert!(!is_tailnet(ip("127.0.0.1")));
    }
}
