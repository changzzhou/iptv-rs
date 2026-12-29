//! Loopback-only guard for runtime/status endpoints.

use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;

/// Returns true only when the direct peer and any legacy proxy forwarding
/// header identify a loopback client.
pub fn is_loopback_request(peer: SocketAddr, headers: &HeaderMap) -> bool {
    if !peer.ip().is_loopback() {
        return false;
    }
    if let Some(ip) = forwarded_ip(headers, "x-real-ip") {
        if !ip.is_loopback() {
            return false;
        }
    }
    if let Some(ip) = forwarded_ip(headers, "x-forwarded-for") {
        if !ip.is_loopback() {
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
    use super::is_loopback_request;
    use axum::http::{HeaderMap, HeaderValue};
    use std::net::SocketAddr;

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
}
