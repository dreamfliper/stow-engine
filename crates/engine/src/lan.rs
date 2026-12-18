//! The plain-HTTP rule a relay and its clients share: plain HTTP is acceptable only when the host is on the local
//! network. A sync client applies it before it sends a device token; a relay applies it to the `Host` header as a
//! tripwire against an accidental internet exposure. It lives here because both sides link the engine and it has no
//! dependencies.
//!
//! On the relay this is a tripwire for honest clients, **not** an access control: `Host` and `X-Forwarded-Proto`
//! are chosen by the caller. Authentication is the device token; confidentiality on the wire needs TLS.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Strips the port and IPv6 brackets from a `Host` header value or URL authority.
pub fn host_of_authority(authority: &str) -> &str {
    let a = authority.trim();
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    // A bare IPv6 address (more than one colon) has no port.
    if a.matches(':').count() > 1 {
        return a;
    }
    a.split(':').next().unwrap_or("")
}

fn v4_lan(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private() // 10/8, 172.16/12, 192.168/16
        || ip.is_link_local() // 169.254/16
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64/10, shared address space (CGNAT, Tailscale-style VPNs)
}

fn v6_lan(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4_lan(v4);
    }
    let first = ip.segments()[0];
    ip.is_loopback() || (first & 0xfe00) == 0xfc00 /* fc00::/7 ULA */ || (first & 0xffc0) == 0xfe80 /* fe80::/10 */
}

/// Whether plain HTTP is acceptable for `host` (a host name or IP literal, no port): loopback, the RFC 1918
/// ranges, 100.64.0.0/10, IPv4 link-local, IPv6 loopback, ULA and link-local, `localhost`, and `.local` names.
pub fn plain_http_allowed(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4_lan(v4),
            IpAddr::V6(v6) => v6_lan(v6),
        };
    }
    h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_hosts_are_allowed_and_public_ones_are_not() {
        for h in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.20",
            "169.254.3.4",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:192.168.0.2",
            "localhost",
            "nas.local",
            "NAS.LOCAL.",
        ] {
            assert!(plain_http_allowed(h), "{h}");
        }
        for h in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "192.169.0.1", "2001:db8::1", "example.com", "nas", "local", "evil.local.example.com", ""] {
            assert!(!plain_http_allowed(h), "{h}");
        }
    }

    #[test]
    fn authority_parsing() {
        assert_eq!(host_of_authority("192.168.1.2:18733"), "192.168.1.2");
        assert_eq!(host_of_authority("[fe80::1]:80"), "fe80::1");
        assert_eq!(host_of_authority("fe80::1"), "fe80::1");
        assert_eq!(host_of_authority("nas.local"), "nas.local");
    }
}
