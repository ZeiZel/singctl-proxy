//! Small network utilities shared by the SOCKS5 UDP relay and the TUN data
//! plane.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use tokio::net::UdpSocket;

/// Bind address for a direct (explicitly firewall-allowed) UDP path. Loopback
/// destinations stay on the loopback family address; non-loopback IPv4/IPv6
/// must bind the wildcard address of the matching family so a loopback source
/// is never reused for external traffic (and IPv6 does not fail against an
/// IPv4 loopback bind).
pub fn direct_udp_bind_addr(target: IpAddr) -> SocketAddr {
    match target {
        IpAddr::V4(v4) if v4.is_loopback() => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        IpAddr::V6(v6) if v6.is_loopback() => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    }
}

/// Connect a direct UDP socket to `(host, port)`, resolving a domain first and
/// binding the correct address family for every candidate. Used only for
/// explicit firewall `allow` rules; tunnel traffic never calls this.
pub async fn connect_direct_udp(host: &str, port: u16) -> io::Result<UdpSocket> {
    let addrs: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        let mut out = Vec::new();
        for sa in tokio::net::lookup_host((host, port)).await? {
            if !out.contains(&sa.ip()) {
                out.push(sa.ip());
            }
        }
        out
    };
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no addresses for {host}"),
        ));
    }
    let mut last_err = None;
    for ip in addrs {
        let bind = direct_udp_bind_addr(ip);
        let sock = match UdpSocket::bind(bind).await {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        match sock.connect(SocketAddr::new(ip, port)).await {
            Ok(()) => return Ok(sock),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no address to connect")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_udp_bind_uses_matching_family_and_wildcard_for_non_loopback() {
        let v4_loop = direct_udp_bind_addr("127.0.0.1".parse().unwrap());
        assert_eq!(v4_loop, "127.0.0.1:0".parse().unwrap());
        let v4_remote = direct_udp_bind_addr("192.0.2.10".parse().unwrap());
        assert_eq!(v4_remote, "0.0.0.0:0".parse().unwrap());
        let v6_loop = direct_udp_bind_addr("::1".parse().unwrap());
        assert_eq!(v6_loop, "[::1]:0".parse().unwrap());
        let v6_remote = direct_udp_bind_addr("2001:db8::10".parse().unwrap());
        assert_eq!(v6_remote, "[::]:0".parse().unwrap());
        assert!(v4_remote.ip().is_unspecified());
        assert!(v6_remote.ip().is_unspecified());
    }
}
