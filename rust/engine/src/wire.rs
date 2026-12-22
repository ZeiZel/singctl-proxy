//! Proxy wire-format address codecs.
//!
//! Different protocols use different address encodings:
//! * VMess/VLESS: 2-byte big-endian port first, then family byte
//!   (1=IPv4, 2=domain, 3=IPv6), then address.
//! * SOCKS/Trojan/AnyTLS: family byte (1=IPv4, 3=domain, 4=IPv6), address,
//!   then 2-byte big-endian port.
//! * TUIC: family byte (0=domain, 1=IPv4, 2=IPv6), address, port.

use std::io;
use std::net::IpAddr;

use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub host: String,
    pub port: u16,
}

impl Address {
    pub fn host(&self) -> &str {
        &self.host
    }
}

fn classify(host: &str) -> IpAddrOrDomain {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => IpAddrOrDomain::V4(v4.octets()),
        Ok(IpAddr::V6(v6)) => IpAddrOrDomain::V6(v6.octets()),
        Err(_) => IpAddrOrDomain::Domain(host.as_bytes().to_vec()),
    }
}

enum IpAddrOrDomain {
    V4([u8; 4]),
    V6([u8; 16]),
    Domain(Vec<u8>),
}

/// VMess/VLESS address: port first, then type + address.
pub fn encode_vmess_addr(host: &str, port: u16) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&port.to_be_bytes());
    match classify(host) {
        IpAddrOrDomain::V4(o) => {
            out.push(0x01);
            out.extend_from_slice(&o);
        }
        IpAddrOrDomain::V6(o) => {
            out.push(0x03);
            out.extend_from_slice(&o);
        }
        IpAddrOrDomain::Domain(d) => {
            if d.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "domain too long",
                ));
            }
            out.push(0x02);
            out.push(d.len() as u8);
            out.extend_from_slice(&d);
        }
    }
    Ok(out)
}

/// SOCKS5/Trojan/AnyTLS address: type + address + port.
pub fn encode_socks_addr(host: &str, port: u16) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(32);
    match classify(host) {
        IpAddrOrDomain::V4(o) => {
            out.push(0x01);
            out.extend_from_slice(&o);
        }
        IpAddrOrDomain::V6(o) => {
            out.push(0x04);
            out.extend_from_slice(&o);
        }
        IpAddrOrDomain::Domain(d) => {
            if d.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "domain too long",
                ));
            }
            out.push(0x03);
            out.push(d.len() as u8);
            out.extend_from_slice(&d);
        }
    }
    out.extend_from_slice(&port.to_be_bytes());
    Ok(out)
}

/// TUIC v5 address: type + address + port with TUIC family values.
pub fn encode_tuic_addr(host: &str, port: u16) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(32);
    match classify(host) {
        IpAddrOrDomain::V4(o) => {
            out.push(0x01);
            out.extend_from_slice(&o);
        }
        IpAddrOrDomain::V6(o) => {
            out.push(0x02);
            out.extend_from_slice(&o);
        }
        IpAddrOrDomain::Domain(d) => {
            if d.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "domain too long",
                ));
            }
            out.push(0x00);
            out.push(d.len() as u8);
            out.extend_from_slice(&d);
        }
    }
    out.extend_from_slice(&port.to_be_bytes());
    Ok(out)
}

/// Hysteria v1 address for request headers (raw host string + port).
pub fn hysteria_host(host: &str) -> &str {
    host
}

async fn read_exact_vec<R: AsyncRead + Unpin>(r: &mut R, n: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    r.read_exact(&mut v).await?;
    Ok(v)
}

/// Decode VMess/VLESS address (port first).
pub async fn read_vmess_addr<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Address> {
    let port = r.read_u16().await?;
    let typ = r.read_u8().await?;
    let host = match typ {
        0x01 => {
            let o = read_exact_vec(r, 4).await?;
            format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
        }
        0x02 => {
            let len = r.read_u8().await? as usize;
            let d = read_exact_vec(r, len).await?;
            String::from_utf8(d)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid domain"))?
        }
        0x03 => {
            let o = read_exact_vec(r, 16).await?;
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&o);
            std::net::Ipv6Addr::from(arr).to_string()
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown vmess address type {typ}"),
            ));
        }
    };
    Ok(Address { host, port })
}

/// Decode SOCKS5/Trojan address.
pub async fn read_socks_addr<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Address> {
    let typ = r.read_u8().await?;
    let host = match typ {
        0x01 => {
            let o = read_exact_vec(r, 4).await?;
            format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
        }
        0x03 => {
            let len = r.read_u8().await? as usize;
            let d = read_exact_vec(r, len).await?;
            String::from_utf8(d)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid domain"))?
        }
        0x04 => {
            let o = read_exact_vec(r, 16).await?;
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&o);
            std::net::Ipv6Addr::from(arr).to_string()
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown socks address type {typ}"),
            ));
        }
    };
    let port = r.read_u16().await?;
    Ok(Address { host, port })
}

/// Decode a SOCKS address from a byte slice, returning the address and the
/// number of bytes consumed. Used by tests and local server helpers.
pub fn decode_socks_addr_slice(buf: &[u8]) -> io::Result<(Address, usize)> {
    if buf.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "short address",
        ));
    }
    let typ = buf[0];
    let (host, mut pos) = match typ {
        0x01 => {
            if buf.len() < 5 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short v4 address",
                ));
            }
            (format!("{}.{}.{}.{}", buf[1], buf[2], buf[3], buf[4]), 5)
        }
        0x03 => {
            if buf.len() < 2 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short domain"));
            }
            let len = buf[1] as usize;
            if buf.len() < 2 + len {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short domain"));
            }
            (
                String::from_utf8_lossy(&buf[2..2 + len]).into_owned(),
                2 + len,
            )
        }
        0x04 => {
            if buf.len() < 17 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short v6 address",
                ));
            }
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&buf[1..17]);
            (std::net::Ipv6Addr::from(arr).to_string(), 17)
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown address type {typ}"),
            ));
        }
    };
    if buf.len() < pos + 2 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short port"));
    }
    let port = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
    pos += 2;
    Ok((Address { host, port }, pos))
}
