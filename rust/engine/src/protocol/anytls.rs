use std::future::Future;
use std::io;
use std::pin::Pin;

use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::network;
use crate::parse::{AnyTlsParams, Params, Profile, Security};
use crate::stream::{Datagram, Stream};
use crate::transport::connect_tcp_transport;
use crate::wire::encode_socks_addr;

const CMD_PUSH: u8 = 2;
const CMD_FIN: u8 = 3;
const CMD_SETTINGS: u8 = 4;
const CMD_ALERT: u8 = 5;
const CMD_SYN: u8 = 1;
const CMD_SYNACK: u8 = 7;
const CMD_UPDATE_PADDING: u8 = 6;
const CMD_SERVER_SETTINGS: u8 = 10;
const CMD_HEART_REQUEST: u8 = 8;
const CMD_HEART_RESPONSE: u8 = 9;
const UOT_MAGIC_ADDRESS: &str = "sp.v2.udp-over-tcp.arpa";
const UOT_MODE_DATAGRAM: u8 = 0;

fn encode_frame(cmd: u8, sid: u32, data: &[u8]) -> io::Result<Vec<u8>> {
    if data.len() > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "anytls: frame data too large",
        ));
    }
    let mut out = Vec::with_capacity(7 + data.len());
    out.push(cmd);
    out.extend_from_slice(&sid.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    Ok(out)
}

async fn read_frame<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> io::Result<Option<(u8, u32, Vec<u8>)>> {
    let mut head = [0u8; 7];
    match reader.read_exact(&mut head).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let cmd = head[0];
    let sid = u32::from_be_bytes([head[1], head[2], head[3], head[4]]);
    let len = u16::from_be_bytes([head[5], head[6]]) as usize;
    let mut data = vec![0u8; len];
    reader.read_exact(&mut data).await?;
    Ok(Some((cmd, sid, data)))
}

async fn open_stream(
    params: &AnyTlsParams,
    dst_host: &str,
    dst_port: u16,
) -> io::Result<Box<dyn Stream>> {
    let mut stream = connect_tcp_transport(
        &params.host,
        params.port,
        Some(crate::transport::DialTls {
            security: Security::Tls,
            tls: &params.tls,
            reality: empty_reality(),
        }),
        None,
    )
    .await?;

    // Auth header: SHA-256(password) || u16 padding_len || zero padding.
    let digest = Sha256::digest(params.password.as_bytes());
    let padding_len = rand::thread_rng().gen_range(30..=300usize);
    let mut auth = Vec::with_capacity(32 + 2 + padding_len);
    auth.extend_from_slice(&digest);
    auth.extend_from_slice(&(padding_len as u16).to_be_bytes());
    auth.resize(32 + 2 + padding_len, 0);
    stream.write_all(&auth).await?;

    // Settings frame.
    let settings =
        b"v=2\nclient=singctl-rust/1.18.0-dev.0\npadding-md5=f585d57a3596aef04b6c7bf0e52c8ef1";
    let settings_frame = encode_frame(CMD_SETTINGS, 0, settings)?;
    stream.write_all(&settings_frame).await?;
    // Open stream 1.
    stream.write_all(&encode_frame(CMD_SYN, 1, &[])?).await?;
    // Destination address as first PSH payload.
    let addr = encode_socks_addr(dst_host, dst_port)?;
    stream.write_all(&encode_frame(CMD_PUSH, 1, &addr)?).await?;
    stream.flush().await?;
    Ok(stream)
}

pub async fn connect_tcp(
    params: &AnyTlsParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let stream = open_stream(params, host, port).await?;

    use crate::transport::pipe::pipe_pair;
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(256 * 1024);

    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    if let Ok(frame) = encode_frame(CMD_FIN, 1, &[]) {
                        let _ = write_half.write_all(&frame).await;
                        let _ = write_half.flush().await;
                    }
                    let _ = write_half.shutdown().await;
                    break;
                }
                Ok(n) => {
                    let mut off = 0;
                    let mut failed = false;
                    while off < n {
                        let end = (off + u16::MAX as usize).min(n);
                        match encode_frame(CMD_PUSH, 1, &buf[off..end]) {
                            Ok(frame) => {
                                if let Err(e) = write_half.write_all(&frame).await {
                                    upload_err.set(&e);
                                    failed = true;
                                    break;
                                }
                            }
                            Err(e) => {
                                upload_err.set(&e);
                                failed = true;
                                break;
                            }
                        }
                        off = end;
                    }
                    if failed {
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

    let download_err = err.clone();
    tokio::spawn(async move {
        let res: io::Result<()> = async {
            loop {
                let Some((cmd, sid, data)) = read_frame(&mut read_half).await? else {
                    break;
                };
                match cmd {
                    CMD_PUSH => {
                        if sid == 1 && !data.is_empty() {
                            download_tx.write_all(&data).await?;
                        }
                    }
                    CMD_FIN => {
                        if sid == 1 {
                            break;
                        }
                    }
                    CMD_SYNACK => {
                        if sid == 1 && !data.is_empty() {
                            let msg = String::from_utf8_lossy(&data).into_owned();
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionRefused,
                                format!("anytls: server could not connect: {msg}"),
                            ));
                        }
                    }
                    CMD_ALERT => {
                        let msg = String::from_utf8_lossy(&data).into_owned();
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("anytls: server alert: {msg}"),
                        ));
                    }
                    CMD_SERVER_SETTINGS | CMD_UPDATE_PADDING | CMD_HEART_REQUEST
                    | CMD_HEART_RESPONSE => {}
                    _ => {}
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            download_err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });

    Ok(Box::new(io_pipe))
}

fn encode_uot_request(host: &str, port: u16) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    out.push(UOT_MODE_DATAGRAM);
    out.extend_from_slice(&encode_socks_addr(host, port)?);
    Ok(out)
}

/// Per-packet UoT AddrParser encoding: 0x00=IPv4, 0x01=IPv6, 0x02=domain.
fn encode_uot_addr(host: &str, port: u16, out: &mut Vec<u8>) -> io::Result<()> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                out.push(0x00);
                out.extend_from_slice(&v4.octets());
            }
            std::net::IpAddr::V6(v6) => {
                out.push(0x01);
                out.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let bytes = host.as_bytes();
        if bytes.is_empty() || bytes.len() > u8::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "anytls: UDP destination host is empty or too long",
            ));
        }
        out.push(0x02);
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.extend_from_slice(&port.to_be_bytes());
    Ok(())
}

fn uot_addr_len(buf: &[u8]) -> io::Result<Option<usize>> {
    let Some(&atyp) = buf.first() else {
        return Ok(None);
    };
    match atyp {
        0x00 => Ok((buf.len() >= 7).then_some(7)),
        0x01 => Ok((buf.len() >= 19).then_some(19)),
        0x02 => {
            if buf.len() < 2 {
                return Ok(None);
            }
            let total = 2 + buf[1] as usize + 2;
            Ok((buf.len() >= total).then_some(total))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("anytls: invalid UoT address type {other:#x}"),
        )),
    }
}

struct AnyTlsDatagram {
    write_half: tokio::io::WriteHalf<Box<dyn Stream>>,
    download_rx: tokio::sync::mpsc::UnboundedReceiver<io::Result<Vec<u8>>>,
    host: String,
    port: u16,
    generation: u64,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for AnyTlsDatagram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Datagram for AnyTlsDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if network::network_generation() != self.generation {
                return Err(network::stale_connection_error());
            }
            let mut frame_data = Vec::with_capacity(24 + data.len());
            encode_uot_addr(&self.host, self.port, &mut frame_data)?;
            if frame_data.len() + 2 + data.len() > u16::MAX as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "anytls udp: packet too large",
                ));
            }
            frame_data.extend_from_slice(&(data.len() as u16).to_be_bytes());
            frame_data.extend_from_slice(data);
            let frame = encode_frame(CMD_PUSH, 1, &frame_data)?;
            self.write_half.write_all(&frame).await?;
            self.write_half.flush().await
        })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            if network::network_generation() != self.generation {
                return Err(network::stale_connection_error());
            }
            match self.download_rx.recv().await {
                Some(Ok(payload)) => Ok(payload),
                Some(Err(e)) => Err(e),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "anytls: UDP stream closed",
                )),
            }
        })
    }
}

pub async fn connect_udp(
    params: &AnyTlsParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let generation = network::network_generation();
    let mut stream = open_stream(params, UOT_MAGIC_ADDRESS, 0).await?;
    let request = encode_uot_request(host, port)?;
    stream
        .write_all(&encode_frame(CMD_PUSH, 1, &request)?)
        .await?;
    stream.flush().await?;
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    let (mut read_half, write_half) = tokio::io::split(stream);
    let (download_tx, download_rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Vec<u8>>>();
    let task = tokio::spawn(async move {
        let res: io::Result<()> = async {
            let mut stream_buf: Vec<u8> = Vec::new();
            loop {
                let Some((cmd, sid, data)) = read_frame(&mut read_half).await? else {
                    break;
                };
                match cmd {
                    CMD_PUSH => {
                        if sid != 1 || data.is_empty() {
                            continue;
                        }
                        stream_buf.extend_from_slice(&data);
                        while let Some(addr_len) = uot_addr_len(&stream_buf)? {
                            if stream_buf.len() < addr_len + 2 {
                                break;
                            }
                            let payload_len = u16::from_be_bytes([
                                stream_buf[addr_len],
                                stream_buf[addr_len + 1],
                            ]) as usize;
                            let total = addr_len + 2 + payload_len;
                            if stream_buf.len() < total {
                                break;
                            }
                            let payload = stream_buf[addr_len + 2..total].to_vec();
                            stream_buf.drain(..total);
                            if download_tx.send(Ok(payload)).is_err() {
                                return Ok(());
                            }
                        }
                    }
                    CMD_FIN => {
                        if sid == 1 {
                            break;
                        }
                    }
                    CMD_SYNACK => {
                        if sid == 1 && !data.is_empty() {
                            let msg = String::from_utf8_lossy(&data).into_owned();
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionRefused,
                                format!("anytls: server could not connect UDP: {msg}"),
                            ));
                        }
                    }
                    CMD_ALERT => {
                        let msg = String::from_utf8_lossy(&data).into_owned();
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("anytls: server alert: {msg}"),
                        ));
                    }
                    CMD_SERVER_SETTINGS | CMD_UPDATE_PADDING | CMD_HEART_REQUEST
                    | CMD_HEART_RESPONSE => {}
                    _ => {}
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            let _ = download_tx.send(Err(e));
        }
    });
    Ok(Box::new(AnyTlsDatagram {
        write_half,
        download_rx,
        host: host.to_string(),
        port,
        generation,
        task,
    }))
}

fn empty_reality() -> &'static crate::parse::RealityParams {
    static EMPTY: std::sync::OnceLock<crate::parse::RealityParams> = std::sync::OnceLock::new();
    EMPTY.get_or_init(crate::parse::RealityParams::default)
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    match &profile.params {
        Params::AnyTls(params) => connect_tcp(params, host, port).await,
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "anytls: profile is not AnyTLS",
        )),
    }
}
