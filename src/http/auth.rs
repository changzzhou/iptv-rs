//! Loopback-only guard for runtime/status endpoints.

use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;

/// Normalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4.
///
/// A dual-stack listener (`[::]` with `IPV6_V6ONLY=0`) reports IPv4 clients as
/// IPv4-mapped IPv6 addresses. Those clients are not native IPv6 clients:
/// `::ffff:127.0.0.1` is IPv4 loopback, while `::ffff:192.168.2.50` is a
/// remote IPv4 client. Native IPv6 addresses (including `::1`) are unchanged.
pub fn normalize_client_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(_) => ip,
    }
}

/// Normalizes the IP part of a peer address while preserving its port.
pub fn normalize_peer_addr(peer: SocketAddr) -> SocketAddr {
    SocketAddr::new(normalize_client_ip(peer.ip()), peer.port())
}

/// Returns true only when the direct peer and any legacy proxy forwarding
/// header identify a loopback client.
///
/// IPv4-mapped IPv6 addresses from a dual-stack listener and from forwarding
/// headers are normalized to IPv4 before the loopback check, so they are
/// classified by their real IPv4 address instead of being treated as native
/// IPv6.
pub fn is_loopback_request(peer: SocketAddr, headers: &HeaderMap) -> bool {
    if !normalize_client_ip(peer.ip()).is_loopback() {
        return false;
    }
    if let Some(ip) = forwarded_ip(headers, "x-real-ip") {
        if !normalize_client_ip(ip).is_loopback() {
            return false;
        }
    }
    if let Some(ip) = forwarded_ip(headers, "x-forwarded-for") {
        if !normalize_client_ip(ip).is_loopback() {
            return false;
        }
    }
    true
}

fn forwarded_ip(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    let value = headers.get(name)?.to_str().ok()?;
    let first = value.split(',').next()?.trim();
    first.parse::<IpAddr>().ok()
}

#[cfg(test)]
mod tests {
    use super::{is_loopback_request, normalize_client_ip, normalize_peer_addr};
    use axum::http::{HeaderMap, HeaderValue};
    use std::net::{IpAddr, SocketAddr};

    fn addr(value: &str) -> SocketAddr {
        value.parse().expect("valid socket address")
    }

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("valid IP address")
    }

    #[test]
    fn normalizes_ipv4_mapped_addresses_only() {
        assert_eq!(normalize_client_ip(ip("127.0.0.1")), ip("127.0.0.1"));
        assert_eq!(normalize_client_ip(ip("::1")), ip("::1"));
        assert_eq!(normalize_client_ip(ip("::ffff:127.0.0.1")), ip("127.0.0.1"));
        assert_eq!(normalize_client_ip(ip("::ffff:7f00:1")), ip("127.0.0.1"));
        assert_eq!(
            normalize_client_ip(ip("::ffff:192.168.2.50")),
            ip("192.168.2.50")
        );
        assert_eq!(normalize_client_ip(ip("2001:db8::1")), ip("2001:db8::1"));

        let mapped_peer = addr("[::ffff:127.0.0.1]:4321");
        assert_eq!(normalize_peer_addr(mapped_peer), addr("127.0.0.1:4321"));
    }

    #[test]
    fn accepts_loopback_and_rejects_remote_or_forwarded_public_clients() {
        let loopback: SocketAddr = "127.0.0.1:1234".parse().expect("valid address");
        let remote: SocketAddr = "192.168.2.50:1234".parse().expect("valid address");
        let empty = HeaderMap::new();
        assert!(is_loopback_request(loopback, &empty));
        assert!(!is_loopback_request(remote, &empty));

        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", HeaderValue::from_static("203.0.113.10"));
        assert!(!is_loopback_request(loopback, &headers));
    }

    #[test]
    fn treats_mapped_loopback_peer_as_loopback_and_mapped_remote_as_remote() {
        let empty = HeaderMap::new();
        // Dual-stack listeners report IPv4 peers as IPv4-mapped IPv6.
        assert!(is_loopback_request(addr("[::ffff:127.0.0.1]:1234"), &empty));
        assert!(is_loopback_request(addr("[::1]:1234"), &empty));
        assert!(!is_loopback_request(
            addr("[::ffff:192.168.2.50]:1234"),
            &empty
        ));
        assert!(!is_loopback_request(addr("[2001:db8::1]:1234"), &empty));
        assert!(!is_loopback_request(addr("[::]:1234"), &empty));
    }

    #[test]
    fn normalizes_mapped_addresses_in_forwarding_headers() {
        let loopback = addr("127.0.0.1:1234");
        for header in ["x-real-ip", "x-forwarded-for"] {
            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_static("::ffff:127.0.0.1"));
            assert!(
                is_loopback_request(loopback, &headers),
                "{header} mapped loopback must be accepted"
            );

            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_static("::ffff:192.168.2.50"));
            assert!(
                !is_loopback_request(loopback, &headers),
                "{header} mapped remote must be rejected"
            );

            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_static("::1"));
            assert!(
                is_loopback_request(loopback, &headers),
                "{header} native IPv6 loopback must be accepted"
            );

            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_static("2001:db8::1"));
            assert!(
                !is_loopback_request(loopback, &headers),
                "{header} native IPv6 remote must be rejected"
            );
        }

        // A mapped remote peer is rejected regardless of forwarding headers.
        let remote = addr("[::ffff:192.168.2.50]:1234");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        assert!(!is_loopback_request(remote, &headers));

        // First element of a comma-separated X-Forwarded-For keeps the existing
        // rule, including IPv4-mapped values.
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("::ffff:127.0.0.1, 203.0.113.10"),
        );
        assert!(is_loopback_request(loopback, &headers));
    }
}
