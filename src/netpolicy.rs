//! Which addresses may we bind to, and which clients may connect.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub fn is_private_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

pub fn is_private_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    (seg0 & 0xfe00) == 0xfc00 // unique local fc00::/7
        || (seg0 & 0xffc0) == 0xfe80 // link local fe80::/10
}

pub fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Private LAN address (RFC1918 / link-local / ULA). Loopback is *not* private.
pub fn is_private(ip: IpAddr) -> bool {
    match normalize(ip) {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => is_private_v6(v6),
    }
}

/// A client is allowed if it is private, or loopback (local testing), or public is enabled.
pub fn client_allowed(ip: IpAddr, allow_public: bool) -> bool {
    let ip = normalize(ip);
    ip.is_loopback() || is_private(ip) || allow_public
}

/// The bind address must be a concrete private address (never 0.0.0.0 / ::).
pub fn validate_bind(ip: IpAddr, allow_public: bool) -> Result<(), String> {
    if ip.is_unspecified() {
        return Err("refusing to bind to 0.0.0.0/::; choose a specific LAN address with --ip".into());
    }
    if ip.is_loopback() || is_private(ip) || allow_public {
        Ok(())
    } else {
        Err(format!("{ip} is not a private LAN address (use allow_public in config to override at your own risk)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    #[test]
    fn private_ranges() {
        for s in ["10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.10", "169.254.3.4", "fd00::1", "fe80::1", "::ffff:192.168.0.5"] {
            assert!(is_private(ip(s)), "{s}");
        }
        for s in ["8.8.8.8", "172.32.0.1", "1.1.1.1", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!is_private(ip(s)), "{s}");
        }
    }
    #[test]
    fn client_policy() {
        assert!(client_allowed(ip("192.168.1.5"), false));
        assert!(client_allowed(ip("127.0.0.1"), false));
        assert!(!client_allowed(ip("8.8.8.8"), false));
        assert!(client_allowed(ip("8.8.8.8"), true));
    }
    #[test]
    fn bind_policy() {
        assert!(validate_bind(ip("0.0.0.0"), true).is_err());
        assert!(validate_bind(ip("192.168.1.10"), false).is_ok());
        assert!(validate_bind(ip("203.0.113.9"), false).is_err());
        assert!(validate_bind(ip("203.0.113.9"), true).is_ok());
    }
}
