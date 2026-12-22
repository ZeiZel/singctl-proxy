use std::future::Future;
use std::io;
use std::pin::Pin;

use sha2::{Digest, Sha224};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::parse::{Params, Profile, TrojanParams};
use crate::stream::{Datagram, Stream};
use crate::transport::{DialTls, connect_tcp_transport};
use crate::wire::encode_socks_addr;

const CMD_TCP: u8 = 1;
const CMD_UDP: u8 = 3;
const CRLF: [u8; 2] = *b"\r\n";

pub fn key_from_password(password: &str) -> [u8; 56] {
    let digest = Sha224::digest(password.as_bytes());
    let mut key = [0u8; 56];
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, b) in digest.iter().enumerate() {
        key[i * 2] = HEX[(b >> 4) as usize];
        key[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    key
}

pub fn encode_request(
    params: &TrojanParams,
    host: &str,
    port: u16,
    udp: bool,
) -> io::Result<Vec<u8>> {
    let key = key_from_password(&params.password);
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&key);
    out.extend_from_slice(&CRLF);
    out.push(if udp { CMD_UDP } else { CMD_TCP });
    out.extend_from_slice(&encode_socks_addr(host, port)?);
    out.extend_from_slice(&CRLF);
    Ok(out)
}

fn dial_tls_for(params: &TrojanParams) -> DialTls<'_> {
    DialTls {
        security: params.security,
        tls: &params.tls,
        reality: &params.reality,
    }
}

pub async fn connect_tcp(
    params: &TrojanParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let mut stream = connect_tcp_transport(
        &params.host,
        params.port,
        Some(dial_tls_for(params)),
        Some(&params.transport),
    )
    .await?;
    let req = encode_request(params, host, port, false)?;
    stream.write_all(&req).await?;
    stream.flush().await?;
    Ok(stream)
}

struct TrojanDatagram {
    stream: Box<dyn Stream>,
    dest: String,
    dest_port: u16,
}

impl Datagram for TrojanDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if data.len() > u16::MAX as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "trojan udp: packet too large",
                ));
            }
            let mut frame = encode_socks_addr(&self.dest, self.dest_port)?;
            frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
            frame.extend_from_slice(&CRLF);
            frame.extend_from_slice(data);
            self.stream.write_all(&frame).await?;
            self.stream.flush().await
        })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            let mut atyp = [0u8; 1];
            self.stream.read_exact(&mut atyp).await?;
            let addr_len = match atyp[0] {
                0x01 => 4 + 2,
                0x03 => {
                    let mut l = [0u8; 1];
                    self.stream.read_exact(&mut l).await?;
                    l[0] as usize + 2
                }
                0x04 => 16 + 2,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("trojan udp: unknown address type {other}"),
                    ));
                }
            };
            let mut skip = vec![0u8; addr_len];
            self.stream.read_exact(&mut skip).await?;
            let mut len = [0u8; 2];
            self.stream.read_exact(&mut len).await?;
            let mut crlf = [0u8; 2];
            self.stream.read_exact(&mut crlf).await?;
            if crlf != CRLF {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trojan udp: bad packet terminator",
                ));
            }
            let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
            self.stream.read_exact(&mut data).await?;
            Ok(data)
        })
    }
}

pub async fn connect_udp(
    params: &TrojanParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let mut stream = connect_tcp_transport(
        &params.host,
        params.port,
        Some(dial_tls_for(params)),
        Some(&params.transport),
    )
    .await?;
    let req = encode_request(params, host, port, true)?;
    stream.write_all(&req).await?;
    stream.flush().await?;
    Ok(Box::new(TrojanDatagram {
        stream,
        dest: host.to_string(),
        dest_port: port,
    }))
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    match &profile.params {
        Params::Trojan(params) => connect_tcp(params, host, port).await,
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "trojan: profile is not Trojan",
        )),
    }
}

/// Helper for local interop tests / server implementations.
pub fn decode_trojan_header(buf: &[u8], password: &str) -> io::Result<(String, u16, bool, usize)> {
    let key = key_from_password(password);
    if buf.len() < key.len() + 2 || buf[..key.len()] != key || buf[key.len()..key.len() + 2] != CRLF
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trojan: bad header",
        ));
    }
    let mut pos = key.len() + 2;
    if buf.len() <= pos {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "trojan: short header",
        ));
    }
    let cmd = buf[pos];
    pos += 1;
    let (addr, used) = crate::wire::decode_socks_addr_slice(&buf[pos..])?;
    pos += used;
    if buf.len() < pos + 2 || buf[pos..pos + 2] != CRLF {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trojan: bad header crlf",
        ));
    }
    pos += 2;
    Ok((addr.host, addr.port, cmd == CMD_UDP, pos))
}
