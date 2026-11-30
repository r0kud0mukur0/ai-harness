//! Address checks: the proxy only ever connects to globally routable unicast addresses.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// True only for globally routable unicast addresses.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let seg = v6.segments();
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // unique local
                || (seg[0] & 0xffc0) == 0xfe80 // link local
                || (seg[0] & 0xffc0) == 0xfec0 // site local (deprecated)
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation
                || (seg[0] == 0x0064 && seg[1] == 0xff9b) // NAT64 (embeds v4)
                || seg[0] == 0x2002 // 6to4 (embeds v4)
                || (seg[0] == 0x2001 && seg[1] == 0) // Teredo (embeds v4)
                || (seg[0..6] == [0, 0, 0, 0, 0, 0])) // v4-compatible ::a.b.c.d
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 6to4 relay anycast
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18/15
        || o[0] >= 240) // reserved
}

/// Resolve `host:port` and return one address to connect to. Every resolved
/// address must be public, so a name with a private record mixed in is refused
/// (no split-horizon tricks); the caller connects to exactly the address
/// returned, so a second lookup cannot rebind it.
pub async fn resolve_public(host: &str, port: u16) -> Result<SocketAddr, String> {
    Ok(resolve_public_all(host, port).await?[0])
}

/// Like [`resolve_public`], returning every (checked) address, IPv4 first.
pub async fn resolve_public_all(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") {
        return Err(format!("{host} is a local name"));
    }
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| format!("could not resolve {host}: {e}"))?
            .collect(),
    };
    if addrs.is_empty() {
        return Err(format!("could not resolve {host}"));
    }
    if let Some(bad) = addrs.iter().find(|a| !is_public(a.ip())) {
        return Err(format!("{host} resolves to a private or local address ({})", bad.ip()));
    }
    // Prefer IPv4: the VM's uplink may not route IPv6.
    let mut addrs = addrs;
    addrs.sort_by_key(|a| !a.is_ipv4());
    addrs.dedup();
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_blocked() {
        for ip in [
            "127.0.0.1", "10.88.0.1", "10.1.2.3", "192.168.1.1", "192.168.1.20", "172.16.0.1", "169.254.169.254",
            "100.64.0.1", "0.0.0.0", "255.255.255.255", "::1", "fe80::1", "fd00::1", "::ffff:192.168.1.1",
            "64:ff9b::c0a8:101", "2002:c0a8:101::1", "::192.168.1.1", "224.0.0.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} should be blocked");
        }
        for ip in ["1.1.1.1", "151.101.0.223", "2606:4700:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip} should be allowed");
        }
    }

    #[tokio::test]
    async fn local_names_and_literals_are_refused() {
        assert!(resolve_public("localhost", 80).await.is_err());
        assert!(resolve_public("127.0.0.1", 80).await.is_err());
        assert!(resolve_public("192.168.1.30", 443).await.is_err());
        assert!(resolve_public("printer.local", 80).await.is_err());
        assert_eq!(resolve_public("1.1.1.1", 443).await.unwrap(), "1.1.1.1:443".parse().unwrap());
    }
}
