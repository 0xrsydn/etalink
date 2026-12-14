//! The names the private listener answers to.
//!
//! A DNS-rebinding page points its own name at the private listener, which
//! makes its requests same-origin: they carry no `Origin`, but their `Host` is
//! the attacker's name. The private router therefore answers only requests
//! whose `Host` is one of its allowed authorities: the address it is bound to,
//! plus any `[server] allowed_authorities`. Everything else gets the same empty
//! `403` as a browser-marked request (`docs/API_CONTRACT.md` section 2.1).
//!
//! Parsing is strict and never normalizes an invalid name into a valid one:
//! no wildcards, no trailing dot, no IPv6 zone, no shortened IPv4 form, and no
//! DNS resolution. Only letter case and the textual form of an IP address are
//! normalized.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use etalink_core::Error;

/// Longest DNS name, without a trailing dot.
const MAX_NAME_LEN: usize = 253;
/// Longest DNS label.
const MAX_LABEL_LEN: usize = 63;
/// The port a `Host` header without one means: the private listener speaks
/// plain HTTP only.
const DEFAULT_HTTP_PORT: u16 = 80;

/// One host and port.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Authority {
    host: Host,
    port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Host {
    /// A DNS name in lowercase.
    Name(String),
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

impl Authority {
    /// The authority of a bound socket address.
    pub fn from_socket(address: SocketAddr) -> Self {
        let host = match address.ip() {
            IpAddr::V4(v4) => Host::V4(v4),
            IpAddr::V6(v6) => Host::V6(v6),
        };
        Self {
            host,
            port: address.port(),
        }
    }

    /// Parses a configured authority: `host:port`, with an explicit port.
    pub fn parse_configured(text: &str) -> Result<Self, Error> {
        parse(text, None).ok_or_else(|| {
            Error::Unavailable(
                "invalid configuration: an allowed authority must be host:port, with a DNS name \
                 or an IP address (IPv6 in brackets) and a port from 1 to 65535"
                    .to_owned(),
            )
        })
    }

    /// Parses the authority a request names, as in a `Host` header. A missing
    /// port means 80.
    pub fn parse_request(text: &str) -> Option<Self> {
        parse(text, Some(DEFAULT_HTTP_PORT))
    }
}

impl fmt::Display for Authority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Host::Name(name) => write!(formatter, "{name}:{}", self.port),
            Host::V4(v4) => write!(formatter, "{v4}:{}", self.port),
            Host::V6(v6) => write!(formatter, "[{v6}]:{}", self.port),
        }
    }
}

fn parse(text: &str, default_port: Option<u16>) -> Option<Authority> {
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        // `Ipv6Addr` refuses a zone (`%eth0`) and any embedded bracket.
        let v6: Ipv6Addr = inside.parse().ok()?;
        (Host::V6(v6), split_port(after)?)
    } else {
        let (host, port) = match text.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        };
        let port = match port {
            Some(port) => Some(parse_port(port)?),
            None => None,
        };
        (parse_host(host)?, port)
    };
    Some(Authority {
        host,
        port: port.or(default_port)?,
    })
}

/// What follows `]`: nothing, or `:port`.
fn split_port(after: &str) -> Option<Option<u16>> {
    match after {
        "" => Some(None),
        _ => Some(Some(parse_port(after.strip_prefix(':')?)?)),
    }
}

/// A decimal port from 1 to 65535, without a sign or a leading zero.
fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || text.len() > 5 || text.starts_with('0') {
        return None;
    }
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|port| *port != 0)
}

/// An IPv4 address in dotted-decimal form, or a DNS name.
fn parse_host(text: &str) -> Option<Host> {
    if text.is_empty() {
        return None;
    }
    // Digits and dots only: an IPv4 address or nothing. `Ipv4Addr` refuses
    // shortened (`127.1`) and leading-zero (`0177.0.0.1`) forms.
    if text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return text.parse().ok().map(Host::V4);
    }
    if text.len() > MAX_NAME_LEN {
        return None;
    }
    let mut labels = text.split('.');
    let valid = labels.all(|label| {
        !label.is_empty()
            && label.len() <= MAX_LABEL_LEN
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    // A last label of digits only would make `1.2.3.4x`-style text ambiguous
    // with an address; names never end that way.
    let numeric_tail = text
        .rsplit('.')
        .next()
        .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_digit()));
    (valid && !numeric_tail).then(|| Host::Name(text.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_authorities_need_a_host_and_a_port() {
        for (accepted, shown) in [
            ("node.tail1234.ts.net:8787", "node.tail1234.ts.net:8787"),
            ("Node.Tail1234.TS.net:8787", "node.tail1234.ts.net:8787"),
            ("localhost:8787", "localhost:8787"),
            ("100.64.0.1:8787", "100.64.0.1:8787"),
            ("[fd7a:115c:a1e0::1]:8787", "[fd7a:115c:a1e0::1]:8787"),
            ("[FD7A:115C:A1E0:0::1]:8787", "[fd7a:115c:a1e0::1]:8787"),
            ("a-b.example:1", "a-b.example:1"),
            ("x.example:65535", "x.example:65535"),
        ] {
            let authority = Authority::parse_configured(accepted).expect(accepted);
            assert_eq!(authority.to_string(), shown, "{accepted}");
        }
        for refused in [
            "",
            "node.example",
            "node.example:",
            "node.example:0",
            "node.example:08787",
            "node.example:65536",
            "node.example:+80",
            "node.example:80:80",
            "node.example.:8787",
            ".node.example:8787",
            "node..example:8787",
            "*.example:8787",
            "-node.example:8787",
            "node-.example:8787",
            "node_1.example:8787",
            "user@node.example:8787",
            "node.example:8787/",
            " node.example:8787",
            "node.example :8787",
            "n\u{f6}de.example:8787",
            "127.1:8787",
            "0177.0.0.1:8787",
            "127.0.0.1.:8787",
            "256.0.0.1:8787",
            "1.2.3.4.5:8787",
            "node.123:8787",
            "fd7a::1:8787",
            "[fd7a::1]",
            "[fd7a::1]8787",
            "[fd7a::1%eth0]:8787",
            "[127.0.0.1]:8787",
            "[]:8787",
            ":8787",
            &format!("{}.example:8787", "a".repeat(64)),
            &format!("{}a:8787", "a.".repeat(127)),
        ] {
            assert!(Authority::parse_configured(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_request_without_a_port_means_port_80() {
        assert_eq!(
            Authority::parse_request("node.example"),
            Authority::parse_request("node.example:80")
        );
        assert_eq!(
            Authority::parse_request("[::1]").unwrap().to_string(),
            "[::1]:80"
        );
        assert_ne!(
            Authority::parse_request("node.example"),
            Authority::parse_request("node.example:8787")
        );
    }

    #[test]
    fn a_bound_address_is_its_own_authority() {
        for text in ["127.0.0.1:8787", "[::1]:8787", "[fd7a:115c:a1e0::1]:9"] {
            let socket: SocketAddr = text.parse().unwrap();
            assert_eq!(
                Some(Authority::from_socket(socket)),
                Authority::parse_request(text),
                "{text}"
            );
        }
        // A name for the same address is a different authority.
        assert_ne!(
            Some(Authority::from_socket("127.0.0.1:8787".parse().unwrap())),
            Authority::parse_request("localhost:8787")
        );
    }
}
