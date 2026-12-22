use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::spawn_bridge;
use crate::network;
use crate::parse::{Params, Profile, VlessParams};
use crate::stream::{Datagram, Stream};
use crate::transport::pipe::pipe_pair;
use crate::transport::{DialTls, connect_tcp_transport};
use crate::vision::{VisionReader, VisionWriter};
use crate::wire::encode_vmess_addr;

const VERSION: u8 = 0;
const CMD_TCP: u8 = 1;
const CMD_UDP: u8 = 2;

fn uuid_bytes(uuid: &str) -> io::Result<[u8; 16]> {
    let parsed = uuid::Uuid::parse_str(uuid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "vless: invalid UUID"))?;
    Ok(*parsed.as_bytes())
}

/// Encode a VLESS request header (without payload).
pub fn encode_request(
    params: &VlessParams,
    host: &str,
    port: u16,
    udp: bool,
) -> io::Result<Vec<u8>> {
    let uuid = uuid_bytes(&params.uuid)?;
    let mut out = Vec::with_capacity(64);
    out.push(VERSION);
    out.extend_from_slice(&uuid);
    if params.flow.is_empty() {
        out.push(0);
    } else {
        // protobuf field 1 (string): tag 0x0A, uvarint len, bytes.
        // Xray accepts a `-udp443` suffix on the client flow but puts the
        // canonical `xtls-rprx-vision` value on the wire.
        let wire_flow = params
            .flow
            .strip_suffix("-udp443")
            .unwrap_or(params.flow.as_str());
        let fb = wire_flow.as_bytes();
        let mut addons = vec![0x0a];
        put_uvarint(&mut addons, fb.len() as u64);
        addons.extend_from_slice(fb);
        out.push(addons.len() as u8);
        out.extend_from_slice(&addons);
    }
    out.push(if udp { CMD_UDP } else { CMD_TCP });
    out.extend_from_slice(&encode_vmess_addr(host, port)?);
    Ok(out)
}

fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn dial_tls_for(params: &VlessParams) -> DialTls<'_> {
    DialTls {
        security: params.security,
        tls: &params.tls,
        reality: &params.reality,
    }
}

fn spawn_vision_bridge(stream: Box<dyn Stream>, uuid: [u8; 16]) -> Box<dyn Stream> {
    let direct_write = Arc::new(AtomicBool::new(false));
    let (mut read_half, write_half) = tokio::io::split(stream);
    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(256 * 1024);
    let upload_err = err.clone();
    let writer_direct = direct_write.clone();
    tokio::spawn(async move {
        let mut writer = VisionWriter::new(write_half, uuid, writer_direct);
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = writer.shutdown().await;
                    break;
                }
                Ok(n) => {
                    if let Err(e) = writer.write_all(&buf[..n]).await {
                        upload_err.set(&e);
                        break;
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });
    let read_err = err.clone();
    tokio::spawn(async move {
        let res: io::Result<()> = async {
            // The VLESS response header stays raw ahead of the first Vision frame.
            let mut head = [0u8; 2];
            read_half.read_exact(&mut head).await?;
            if head[0] != VERSION {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("vless: unknown response version {}", head[0]),
                ));
            }
            if head[1] > 0 {
                let mut skip = vec![0u8; head[1] as usize];
                read_half.read_exact(&mut skip).await?;
            }
            let mut reader = VisionReader::new(read_half, uuid, direct_write);
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                download_tx.write_all(&buf[..n]).await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            read_err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });
    Box::new(io_pipe)
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let Params::Vless(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vless: profile is not VLESS",
        ));
    };
    let is_vision = matches!(
        params.flow.as_str(),
        "xtls-rprx-vision" | "xtls-rprx-vision-udp443"
    );
    if !params.flow.is_empty() && !is_vision {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("vless: unsupported flow {}", params.flow),
        ));
    }
    let generation = network::network_generation();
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
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    if is_vision {
        return Ok(spawn_vision_bridge(stream, uuid_bytes(&params.uuid)?));
    }

    // Response header: version(0) + addons length + addons bytes. It is read
    // on the download side in a background task.
    let boxed = spawn_bridge(stream, |mut read_half, mut download_tx, err| async move {
        let res: io::Result<()> = async {
            let mut head = [0u8; 2];
            read_half.read_exact(&mut head).await?;
            if head[0] != VERSION {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("vless: unknown response version {}", head[0]),
                ));
            }
            if head[1] > 0 {
                let mut skip = vec![0u8; head[1] as usize];
                read_half.read_exact(&mut skip).await?;
            }
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                let n = read_half.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                download_tx.write_all(&buf[..n]).await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });
    Ok(boxed)
}

struct VlessDatagram {
    stream: Box<dyn Stream>,
    response_header_pending: bool,
}

impl VlessDatagram {
    async fn ensure_header(&mut self) -> io::Result<()> {
        if !self.response_header_pending {
            return Ok(());
        }
        let mut head = [0u8; 2];
        self.stream.read_exact(&mut head).await?;
        if head[0] != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("vless: unknown response version {}", head[0]),
            ));
        }
        if head[1] > 0 {
            let mut skip = vec![0u8; head[1] as usize];
            self.stream.read_exact(&mut skip).await?;
        }
        self.response_header_pending = false;
        Ok(())
    }
}

impl Datagram for VlessDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if data.len() > u16::MAX as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "vless udp: packet too large",
                ));
            }
            let mut frame = Vec::with_capacity(2 + data.len());
            frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
            frame.extend_from_slice(data);
            self.stream.write_all(&frame).await?;
            self.stream.flush().await
        })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            self.ensure_header().await?;
            let mut len = [0u8; 2];
            self.stream.read_exact(&mut len).await?;
            let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
            self.stream.read_exact(&mut data).await?;
            Ok(data)
        })
    }
}

/// Public wrapper type returned by `connect_udp` for VLESS.
pub struct VlessUdpSession(VlessDatagram);

impl VlessUdpSession {
    pub fn new(stream: Box<dyn Stream>) -> Self {
        Self(VlessDatagram {
            stream,
            response_header_pending: true,
        })
    }
}

impl Datagram for VlessUdpSession {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        self.0.send(data)
    }
    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        self.0.recv()
    }
}

pub async fn connect_datagram(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let Params::Vless(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vless: profile is not VLESS",
        ));
    };
    if !params.flow.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            if matches!(
                params.flow.as_str(),
                "xtls-rprx-vision" | "xtls-rprx-vision-udp443"
            ) {
                "vless: XTLS Vision flow for UDP (mux.cool) is not supported"
            } else {
                "vless: flow is not supported for UDP"
            },
        ));
    }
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
    Ok(Box::new(VlessUdpSession::new(stream)))
}
