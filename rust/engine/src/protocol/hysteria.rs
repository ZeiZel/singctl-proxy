use std::future::Future;
use std::io;
use std::io::IoSliceMut;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Endpoint, UdpPoller};
use rustls_upstream::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use rustls_upstream::crypto::CryptoProvider;
use rustls_upstream::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls_upstream::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::network;
use crate::parse::{HysteriaParams, Params, Profile};
use crate::stream::{Datagram, Stream};

type FragMap = std::collections::HashMap<u16, (u8, Vec<(u8, Vec<u8>)>)>;

const PROTOCOL_VERSION: u8 = 3;

#[derive(Debug)]
struct NoVerify {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls_upstream::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls_upstream::Error> {
        rustls_upstream::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls_upstream::Error> {
        rustls_upstream::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn ring_provider() -> Arc<CryptoProvider> {
    #[allow(deprecated)]
    {
        Arc::new(rustls_upstream::crypto::ring::default_provider())
    }
}

const XPLUS_SALT_LEN: usize = 16;

fn xplus_mask(key: &[u8], salt: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(key);
    hasher.update(salt);
    let digest = hasher.finalize();
    let mut mask = [0u8; 32];
    mask.copy_from_slice(&digest);
    mask
}

fn xplus_encode_into(key: &[u8], packet: &[u8], salt: [u8; XPLUS_SALT_LEN], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(XPLUS_SALT_LEN + packet.len());
    out.extend_from_slice(&salt);
    let mask = xplus_mask(key, &salt);
    for (i, byte) in packet.iter().enumerate() {
        out.push(byte ^ mask[i % mask.len()]);
    }
}

fn xplus_decode_into(key: &[u8], raw: &[u8], out: &mut [u8]) -> Option<usize> {
    if raw.len() < XPLUS_SALT_LEN {
        return None;
    }
    let salt = &raw[..XPLUS_SALT_LEN];
    let payload = &raw[XPLUS_SALT_LEN..];
    if payload.len() > out.len() {
        return None;
    }
    let mask = xplus_mask(key, salt);
    for (i, byte) in payload.iter().enumerate() {
        out[i] = byte ^ mask[i % mask.len()];
    }
    Some(payload.len())
}

struct XPlusUdpSocket {
    io: tokio::net::UdpSocket,
    key: Vec<u8>,
}

impl std::fmt::Debug for XPlusUdpSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XPlusUdpSocket")
            .field("local_addr", &self.io.local_addr().ok())
            .finish()
    }
}

impl XPlusUdpSocket {
    fn new(io: tokio::net::UdpSocket, key: Vec<u8>) -> Self {
        Self { io, key }
    }
}

struct XPlusPoller {
    sock: Arc<XPlusUdpSocket>,
}

impl std::fmt::Debug for XPlusPoller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XPlusPoller").finish_non_exhaustive()
    }
}

impl UdpPoller for XPlusPoller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.sock.io.poll_send_ready(cx)
    }
}

impl AsyncUdpSocket for XPlusUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(XPlusPoller { sock: self })
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let mut salt = [0u8; XPLUS_SALT_LEN];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut salt);
        let mut encrypted = Vec::with_capacity(XPLUS_SALT_LEN + transmit.contents.len());
        xplus_encode_into(&self.key, transmit.contents, salt, &mut encrypted);
        match self.io.try_send_to(&encrypted, transmit.destination) {
            Ok(n) if n == encrypted.len() => Ok(()),
            Ok(n) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("hysteria xplus: short UDP send ({n} bytes)"),
            )),
            Err(e) => Err(e),
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let max = bufs.len().min(meta.len());
        if max == 0 {
            return Poll::Ready(Ok(0));
        }
        let mut raw = [0u8; 65536];
        let mut count = 0usize;
        loop {
            if count >= max {
                return Poll::Ready(Ok(count));
            }
            let mut rb = tokio::io::ReadBuf::new(&mut raw);
            match self.io.poll_recv_from(cx, &mut rb) {
                Poll::Pending => {
                    if count > 0 {
                        return Poll::Ready(Ok(count));
                    }
                    return Poll::Pending;
                }
                Poll::Ready(Err(e)) => {
                    if count > 0 {
                        return Poll::Ready(Ok(count));
                    }
                    return Poll::Ready(Err(e));
                }
                Poll::Ready(Ok(addr)) => {
                    let filled = rb.filled();
                    if filled.len() < XPLUS_SALT_LEN {
                        continue;
                    }
                    let Some(payload_len) =
                        xplus_decode_into(&self.key, rb.filled(), &mut bufs[count])
                    else {
                        continue;
                    };
                    meta[count] = RecvMeta {
                        addr,
                        len: payload_len,
                        stride: payload_len,
                        ecn: None,
                        dst_ip: None,
                    };
                    count += 1;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }
}

fn build_quic_client_config(params: &HysteriaParams) -> io::Result<quinn::ClientConfig> {
    let prov = ring_provider();
    let builder = rustls_upstream::ClientConfig::builder_with_provider(prov.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("hysteria tls: {e}")))?;
    let mut config = if params.tls.insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify { provider: prov }))
            .with_no_client_auth()
    } else {
        let mut roots = rustls_upstream::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    config.alpn_protocols = vec![b"hysteria".to_vec()];
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(config)
        .map_err(|e| io::Error::other(format!("hysteria quic tls: {e}")))?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    client_config.transport_config(Arc::new(transport));
    Ok(client_config)
}

async fn dial_quic(params: &HysteriaParams) -> io::Result<(Endpoint, quinn::Connection)> {
    let sni = if params.tls.server_name.is_empty() {
        params.host.clone()
    } else {
        params.tls.server_name.clone()
    };
    let addr =
        network::resolve_one(&params.host, params.port, crate::transport::CONNECT_TIMEOUT).await?;
    let bind: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let mut endpoint = if params.obfs.is_empty() {
        Endpoint::client(bind).map_err(|e| io::Error::other(format!("hysteria quic bind: {e}")))?
    } else {
        let sock = std::net::UdpSocket::bind(bind)
            .map_err(|e| io::Error::other(format!("hysteria xplus bind: {e}")))?;
        sock.set_nonblocking(true)
            .map_err(|e| io::Error::other(format!("hysteria xplus nonblocking: {e}")))?;
        let io_sock = tokio::net::UdpSocket::from_std(sock)
            .map_err(|e| io::Error::other(format!("hysteria xplus socket: {e}")))?;
        let abstract_sock = Arc::new(XPlusUdpSocket::new(
            io_sock,
            params.obfs.as_bytes().to_vec(),
        ));
        let runtime = quinn::default_runtime()
            .ok_or_else(|| io::Error::other("hysteria xplus: no async runtime"))?;
        Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            abstract_sock,
            runtime,
        )
        .map_err(|e| io::Error::other(format!("hysteria xplus endpoint: {e}")))?
    };
    let cfg = build_quic_client_config(params)?;
    endpoint.set_default_client_config(cfg);
    let connecting = endpoint.connect(addr, &sni).map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("hysteria quic connect: {e}"),
        )
    })?;
    let conn = tokio::time::timeout(crate::transport::CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hysteria quic timeout"))?
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("hysteria quic handshake: {e}"),
            )
        })?;
    Ok((endpoint, conn))
}

async fn handshake(params: &HysteriaParams, conn: &quinn::Connection) -> io::Result<()> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("hysteria control stream: {e}"),
        )
    })?;
    let send_bps = params.up_mbps.max(1) as u64 * 125_000;
    let recv_bps = params.down_mbps.max(1) as u64 * 125_000;
    let auth = params.auth_str.as_bytes();
    let mut hello = Vec::with_capacity(19 + auth.len());
    hello.push(PROTOCOL_VERSION);
    hello.extend_from_slice(&send_bps.to_be_bytes());
    hello.extend_from_slice(&recv_bps.to_be_bytes());
    hello.extend_from_slice(&(auth.len() as u16).to_be_bytes());
    hello.extend_from_slice(auth);
    send.write_all(&hello)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("hysteria hello: {e}")))?;
    send.flush().await.ok();
    let mut head = [0u8; 19];
    recv.read_exact(&mut head).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("hysteria server hello: {e}"),
        )
    })?;
    let ok = head[0] == 1;
    let msg_len = u16::from_be_bytes([head[17], head[18]]) as usize;
    let mut msg = vec![0u8; msg_len];
    if msg_len > 0 {
        recv.read_exact(&mut msg).await.map_err(|e| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("hysteria server hello: {e}"),
            )
        })?;
    }
    if !ok {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "hysteria: server rejected auth: {}",
                String::from_utf8_lossy(&msg)
            ),
        ));
    }
    Ok(())
}

fn write_client_request(out: &mut Vec<u8>, udp: bool, host: &str, port: u16) -> io::Result<()> {
    if host.len() > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hysteria: host too long",
        ));
    }
    out.push(if udp { 1 } else { 0 });
    out.extend_from_slice(&(host.len() as u16).to_be_bytes());
    out.extend_from_slice(host.as_bytes());
    out.extend_from_slice(&port.to_be_bytes());
    Ok(())
}

async fn read_server_response<R: AsyncReadExt + Unpin>(
    recv: &mut R,
) -> io::Result<(bool, u32, String)> {
    let mut head = [0u8; 7];
    recv.read_exact(&mut head).await?;
    let ok = head[0] == 1;
    let sid = u32::from_be_bytes([head[1], head[2], head[3], head[4]]);
    let msg_len = u16::from_be_bytes([head[5], head[6]]) as usize;
    let mut msg = vec![0u8; msg_len];
    if msg_len > 0 {
        recv.read_exact(&mut msg).await?;
    }
    Ok((ok, sid, String::from_utf8_lossy(&msg).into_owned()))
}

struct QuicIo {
    recv: quinn::RecvStream,
    send: quinn::SendStream,
}

impl AsyncRead for QuicIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.recv)
            .poll_read(cx, buf)
            .map_err(|e| io::Error::other(format!("hysteria stream read: {e}")))
    }
}

impl AsyncWrite for QuicIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.send)
            .poll_write(cx, buf)
            .map_err(|e| io::Error::other(format!("hysteria stream write: {e}")))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.send)
            .poll_flush(cx)
            .map_err(|e| io::Error::other(format!("hysteria stream flush: {e}")))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.send)
            .poll_shutdown(cx)
            .map_err(|e| io::Error::other(format!("hysteria stream close: {e}")))
    }
}

pub struct HysteriaStream {
    _endpoint: Endpoint,
    _conn: quinn::Connection,
    io: QuicIo,
}

impl AsyncRead for HysteriaStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}
impl AsyncWrite for HysteriaStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

pub async fn connect_tcp(
    params: &HysteriaParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let generation = network::network_generation();
    let (endpoint, conn) = dial_quic(params).await?;
    handshake(params, &conn).await?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("hysteria stream: {e}"),
        )
    })?;
    let mut req = Vec::new();
    write_client_request(&mut req, false, host, port)?;
    send.write_all(&req)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("hysteria request: {e}")))?;
    send.flush().await.ok();
    let (ok, _sid, msg) = read_server_response(&mut recv).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("hysteria response: {e}"),
        )
    })?;
    if !ok {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("hysteria: server rejected request: {msg}"),
        ));
    }
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    Ok(Box::new(HysteriaStream {
        _endpoint: endpoint,
        _conn: conn,
        io: QuicIo { recv, send },
    }))
}

struct HysteriaDatagram {
    _endpoint: Endpoint,
    conn: quinn::Connection,
    session_id: u32,
    port: u16,
    host_header: Vec<u8>,
    packet_id: u16,
    generation: u64,
    frags: FragMap,
}

impl HysteriaDatagram {
    fn pack_fragment(&self, packet_id: u16, frag_id: u8, frag_total: u8, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 + self.host_header.len() + data.len());
        out.extend_from_slice(&self.session_id.to_be_bytes());
        out.extend_from_slice(&(self.host_header.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.host_header);
        out.extend_from_slice(&self.port.to_be_bytes());
        out.extend_from_slice(&packet_id.to_be_bytes());
        out.push(frag_id);
        out.push(frag_total);
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    fn send_impl(&mut self, data: &[u8]) -> io::Result<()> {
        if network::network_generation() != self.generation {
            return Err(network::stale_connection_error());
        }
        self.packet_id = self.packet_id.wrapping_add(1);
        let packet_id = self.packet_id;
        let max_payload = 1100usize;
        if data.len() <= max_payload {
            let pkt = self.pack_fragment(packet_id, 0, 1, data);
            self.conn
                .send_datagram(bytes::Bytes::from(pkt))
                .map_err(|e| io::Error::other(format!("hysteria udp send: {e}")))?;
            return Ok(());
        }
        let total = data.chunks(max_payload).count();
        if total > u8::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hysteria udp: datagram too large",
            ));
        }
        for (i, chunk) in data.chunks(max_payload).enumerate() {
            let pkt = self.pack_fragment(packet_id, i as u8, total as u8, chunk);
            self.conn
                .send_datagram(bytes::Bytes::from(pkt))
                .map_err(|e| io::Error::other(format!("hysteria udp send: {e}")))?;
        }
        Ok(())
    }

    fn parse_datagram(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        if data.len() < 14 {
            return None;
        }
        let session = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        if session != self.session_id {
            return None;
        }
        let host_len = u16::from_be_bytes([data[4], data[5]]) as usize;
        let after_host = 6 + host_len;
        if data.len() < after_host + 8 {
            return None;
        }
        let _port = u16::from_be_bytes([data[after_host], data[after_host + 1]]);
        let packet_id = u16::from_be_bytes([data[after_host + 2], data[after_host + 3]]);
        let frag_id = data[after_host + 4];
        let frag_total = data[after_host + 5];
        let data_len = u16::from_be_bytes([data[after_host + 6], data[after_host + 7]]) as usize;
        let payload_start = after_host + 8;
        if data.len() < payload_start + data_len {
            return None;
        }
        let payload = &data[payload_start..payload_start + data_len];
        if frag_total <= 1 {
            return Some(payload.to_vec());
        }
        let entry = self
            .frags
            .entry(packet_id)
            .or_insert_with(|| (frag_total, Vec::new()));
        entry.1.push((frag_id, payload.to_vec()));
        if entry.1.len() >= entry.0 as usize {
            let (total, mut parts) = self.frags.remove(&packet_id).unwrap();
            if parts.len() != total as usize {
                return None;
            }
            parts.sort_by_key(|(id, _)| *id);
            let mut out = Vec::new();
            for (expected, (id, chunk)) in parts.into_iter().enumerate() {
                if id as usize != expected {
                    return None;
                }
                out.extend_from_slice(&chunk);
            }
            return Some(out);
        }
        None
    }
}

impl Datagram for HysteriaDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move { self.send_impl(data) })
    }
    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                if network::network_generation() != self.generation {
                    return Err(network::stale_connection_error());
                }
                let data = self.conn.read_datagram().await.map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("hysteria udp recv: {e}"),
                    )
                })?;
                if let Some(payload) = self.parse_datagram(&data) {
                    return Ok(payload);
                }
            }
        })
    }
}

pub async fn connect_udp(
    params: &HysteriaParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let generation = network::network_generation();
    let (endpoint, conn) = dial_quic(params).await?;
    handshake(params, &conn).await?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("hysteria udp stream: {e}"),
        )
    })?;
    let mut req = Vec::new();
    write_client_request(&mut req, true, host, port)?;
    send.write_all(&req).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("hysteria udp request: {e}"),
        )
    })?;
    send.flush().await.ok();
    let (ok, sid, msg) = read_server_response(&mut recv).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("hysteria udp response: {e}"),
        )
    })?;
    if !ok {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("hysteria: server rejected UDP: {msg}"),
        ));
    }
    // Hold the stream open in the background for the lifetime of the session.
    let hold_conn = conn.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok(Some(_)) = recv.read(&mut buf).await {}
        let _ = send.finish();
        drop(hold_conn);
    });
    Ok(Box::new(HysteriaDatagram {
        _endpoint: endpoint,
        conn,
        session_id: sid,
        port,
        host_header: host.as_bytes().to_vec(),
        packet_id: 0,
        generation,
        frags: std::collections::HashMap::new(),
    }))
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    match &profile.params {
        Params::Hysteria(params) => connect_tcp(params, host, port).await,
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hysteria: profile is not Hysteria",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xplus_matches_go_reference_wire_transform() {
        // Independent vector: salt = 00..0f, password = "xplus",
        // packet = b"hello-quic". Expected bytes generated with SHA-256.
        let salt: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let mut encoded = Vec::new();
        xplus_encode_into(b"xplus", b"hello-quic", salt, &mut encoded);
        assert_eq!(encoded.len(), 16 + 10);
        assert_eq!(&encoded[..16], &salt);
        let expected_hex = "000102030405060708090a0b0c0d0e0fdb5156fc05a7a33c6fb4";
        let hex: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, expected_hex);

        let mut decoded = [0u8; 64];
        let n = xplus_decode_into(b"xplus", &encoded, &mut decoded).unwrap();
        assert_eq!(&decoded[..n], b"hello-quic");
        assert!(xplus_decode_into(b"xplus", &encoded[..15], &mut decoded).is_none());
    }
}
