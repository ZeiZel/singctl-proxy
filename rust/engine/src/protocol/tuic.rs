use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use quinn::Endpoint;
use rustls_upstream::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use rustls_upstream::crypto::CryptoProvider;
use rustls_upstream::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls_upstream::{DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::network;
use crate::parse::{Params, Profile, TuicParams};
use crate::stream::{Datagram, Stream};

type FragMap = std::collections::HashMap<u16, (u8, Vec<(u8, Vec<u8>)>)>;
use crate::wire::encode_tuic_addr;

const VERSION: u8 = 5;
const CMD_AUTH: u8 = 0;
const CMD_CONNECT: u8 = 1;
const CMD_PACKET: u8 = 2;
const CMD_HEARTBEAT: u8 = 4;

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

fn build_quic_config(params: &TuicParams) -> io::Result<quinn::ClientConfig> {
    let prov = ring_provider();
    let builder = rustls_upstream::ClientConfig::builder_with_provider(prov.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("tuic tls: {e}")))?;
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
    config.alpn_protocols = if params.tls.alpn.is_empty() {
        vec![b"h3".to_vec()]
    } else {
        params
            .tls
            .alpn
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect()
    };
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(config)
        .map_err(|e| io::Error::other(format!("tuic quic tls: {e}")))?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    match params.congestion_control.as_str() {
        "" | "cubic" => {}
        "new_reno" => {
            transport.congestion_controller_factory(Arc::new(
                quinn::congestion::NewRenoConfig::default(),
            ));
        }
        "bbr" => {
            transport
                .congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("tuic: unknown congestion control {other}"),
            ));
        }
    }
    client_config.transport_config(Arc::new(transport));
    Ok(client_config)
}

async fn dial(params: &TuicParams) -> io::Result<(Endpoint, quinn::Connection)> {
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
    let mut endpoint =
        Endpoint::client(bind).map_err(|e| io::Error::other(format!("tuic quic bind: {e}")))?;
    let cfg = build_quic_config(params)?;
    endpoint.set_default_client_config(cfg);
    let connecting = endpoint.connect(addr, &sni).map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("tuic quic connect: {e}"),
        )
    })?;
    let conn = tokio::time::timeout(crate::transport::CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tuic quic handshake timeout"))?
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("tuic quic handshake: {e}"),
            )
        })?;
    Ok((endpoint, conn))
}

fn uuid_bytes(uuid: &str) -> io::Result<[u8; 16]> {
    let parsed = uuid::Uuid::parse_str(uuid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "tuic: invalid UUID"))?;
    Ok(*parsed.as_bytes())
}

async fn authenticate(params: &TuicParams, conn: &quinn::Connection) -> io::Result<()> {
    let uuid = uuid_bytes(&params.uuid)?;
    let mut token = [0u8; 32];
    conn.export_keying_material(&mut token, &uuid, params.password.as_bytes())
        .map_err(|e| io::Error::other(format!("tuic export keying material: {e:?}")))?;
    let mut stream = conn.open_uni().await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("tuic auth stream: {e}"),
        )
    })?;
    let mut req = Vec::with_capacity(50);
    req.push(VERSION);
    req.push(CMD_AUTH);
    req.extend_from_slice(&uuid);
    req.extend_from_slice(&token);
    stream
        .write_all(&req)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("tuic auth write: {e}")))?;
    stream
        .finish()
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("tuic auth finish: {e}")))?;
    Ok(())
}

fn spawn_heartbeat(conn: quinn::Connection) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(10));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if conn
                .send_datagram(bytes::Bytes::from_static(&[VERSION, CMD_HEARTBEAT]))
                .is_err()
            {
                break;
            }
        }
    });
}

struct TuicStream {
    _endpoint: Endpoint,
    _conn: quinn::Connection,
    recv: quinn::RecvStream,
    send: quinn::SendStream,
}

impl AsyncRead for TuicStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.recv)
            .poll_read(cx, buf)
            .map_err(|e| io::Error::other(format!("tuic stream read: {e}")))
    }
}

impl AsyncWrite for TuicStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.send)
            .poll_write(cx, buf)
            .map_err(|e| io::Error::other(format!("tuic stream write: {e}")))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.send)
            .poll_flush(cx)
            .map_err(|e| io::Error::other(format!("tuic stream flush: {e}")))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.send)
            .poll_shutdown(cx)
            .map_err(|e| io::Error::other(format!("tuic stream close: {e}")))
    }
}

pub async fn connect_tcp(
    params: &TuicParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let generation = network::network_generation();
    let (endpoint, conn) = dial(params).await?;
    authenticate(params, &conn).await?;
    spawn_heartbeat(conn.clone());
    let (mut send, recv) = conn.open_bi().await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("tuic stream: {e}"),
        )
    })?;
    let mut head = Vec::with_capacity(32);
    head.push(VERSION);
    head.push(CMD_CONNECT);
    head.extend_from_slice(&encode_tuic_addr(host, port)?);
    send.write_all(&head).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("tuic connect write: {e}"),
        )
    })?;
    send.flush().await.ok();
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    Ok(Box::new(TuicStream {
        _endpoint: endpoint,
        _conn: conn,
        recv,
        send,
    }))
}

fn parse_tuic_address(data: &[u8], pos: &mut usize) -> io::Result<()> {
    if *pos >= data.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "tuic: short address",
        ));
    }
    let typ = data[*pos];
    *pos += 1;
    match typ {
        0xff => Ok(()),
        0x00 => {
            if *pos >= data.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tuic: short domain",
                ));
            }
            let len = data[*pos] as usize;
            *pos += 1;
            if data.len() < *pos + len + 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tuic: short domain",
                ));
            }
            *pos += len + 2;
            Ok(())
        }
        0x01 => {
            if data.len() < *pos + 4 + 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tuic: short ipv4",
                ));
            }
            *pos += 4 + 2;
            Ok(())
        }
        0x02 => {
            if data.len() < *pos + 16 + 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tuic: short ipv6",
                ));
            }
            *pos += 16 + 2;
            Ok(())
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("tuic: unknown address type {other}"),
        )),
    }
}

struct TuicDatagram {
    _endpoint: Endpoint,
    conn: quinn::Connection,
    session_id: u16,
    packet_id: u16,
    quic_mode: bool,
    generation: u64,
    frags: FragMap,
}

impl TuicDatagram {
    fn header_len_for(&self, dest_present: bool, host: &str) -> usize {
        let addr_len = if !dest_present {
            1
        } else {
            match host.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(_)) => 1 + 4 + 2,
                Ok(std::net::IpAddr::V6(_)) => 1 + 16 + 2,
                Err(_) => 1 + 1 + host.len() + 2,
            }
        };
        10 + addr_len
    }

    #[allow(clippy::too_many_arguments)]
    fn pack(
        &self,
        session_id: u16,
        packet_id: u16,
        frag_total: u8,
        frag_id: u8,
        dest_present: bool,
        host: &str,
        port: u16,
        data: &[u8],
    ) -> io::Result<Vec<u8>> {
        if data.len() > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tuic udp: packet too large",
            ));
        }
        let mut out = Vec::with_capacity(10 + 32 + data.len());
        out.push(VERSION);
        out.push(CMD_PACKET);
        out.extend_from_slice(&session_id.to_be_bytes());
        out.extend_from_slice(&packet_id.to_be_bytes());
        out.push(frag_total);
        out.push(frag_id);
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        if dest_present {
            out.extend_from_slice(&encode_tuic_addr(host, port)?);
        } else {
            out.push(0xff);
        }
        out.extend_from_slice(data);
        Ok(out)
    }

    async fn send_impl(&mut self, host: &str, port: u16, data: &[u8]) -> io::Result<()> {
        if network::network_generation() != self.generation {
            return Err(network::stale_connection_error());
        }
        self.packet_id = self.packet_id.wrapping_add(1);
        let packet_id = self.packet_id;
        let max_dg = self.conn.max_datagram_size().unwrap_or(1200);
        let header = self.header_len_for(true, host);
        let max_payload = max_dg.saturating_sub(header + 3).max(64);
        if !self.quic_mode && data.len() <= max_payload {
            let pkt = self.pack(self.session_id, packet_id, 1, 0, true, host, port, data)?;
            self.conn
                .send_datagram(bytes::Bytes::from(pkt))
                .map_err(|e| io::Error::other(format!("tuic udp send: {e}")))?;
            return Ok(());
        }
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![data]
        } else {
            data.chunks(max_payload).collect()
        };
        if chunks.len() > u8::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tuic udp: too many fragments",
            ));
        }
        let total = chunks.len() as u8;
        for (i, chunk) in chunks.iter().enumerate() {
            let pkt = self.pack(
                self.session_id,
                packet_id,
                total,
                i as u8,
                i == 0,
                host,
                port,
                chunk,
            )?;
            if self.quic_mode {
                let mut stream = self
                    .conn
                    .open_uni()
                    .await
                    .map_err(|e| io::Error::other(format!("tuic udp stream: {e}")))?;
                stream
                    .write_all(&pkt)
                    .await
                    .map_err(|e| io::Error::other(format!("tuic udp stream write: {e}")))?;
                stream
                    .finish()
                    .map_err(|e| io::Error::other(format!("tuic udp stream finish: {e}")))?;
            } else {
                self.conn
                    .send_datagram(bytes::Bytes::from(pkt))
                    .map_err(|e| io::Error::other(format!("tuic udp send: {e}")))?;
            }
        }
        Ok(())
    }

    async fn recv_impl(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if network::network_generation() != self.generation {
                return Err(network::stale_connection_error());
            }
            if self.quic_mode {
                let mut stream = self.conn.accept_uni().await.map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("tuic udp stream: {e}"),
                    )
                })?;
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(Some(0)) | Ok(None) => break,
                        Ok(Some(n)) => data.extend_from_slice(&buf[..n]),
                        Err(e) => {
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionAborted,
                                format!("tuic udp stream read: {e}"),
                            ));
                        }
                    }
                }
                if let Some(payload) = self
                    .handle_packet(&data)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "tuic udp packet"))?
                {
                    return Ok(payload);
                }
            } else {
                let datagram = self.conn.read_datagram().await.map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("tuic udp recv: {e}"),
                    )
                })?;
                if let Some(payload) = self
                    .handle_packet(&datagram)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "tuic udp packet"))?
                {
                    return Ok(payload);
                }
            }
        }
    }

    fn handle_packet(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, ()> {
        if data.len() < 10 || data[0] != VERSION || data[1] != CMD_PACKET {
            return Ok(None);
        }
        let session = u16::from_be_bytes([data[2], data[3]]);
        if session != self.session_id {
            return Ok(None);
        }
        let packet_id = u16::from_be_bytes([data[4], data[5]]);
        let frag_total = data[6];
        let frag_id = data[7];
        let payload_len = u16::from_be_bytes([data[8], data[9]]) as usize;
        let mut pos = 10;
        // Skip destination address (first fragment has full address, later ones
        // have the empty family marker).
        parse_tuic_address(data, &mut pos).map_err(|_| ())?;
        if data.len() < pos + payload_len {
            return Ok(None);
        }
        let payload = data[pos..pos + payload_len].to_vec();
        if frag_total <= 1 {
            return Ok(Some(payload));
        }
        let entry = self
            .frags
            .entry(packet_id)
            .or_insert_with(|| (frag_total, Vec::new()));
        entry.1.push((frag_id, payload));
        if entry.1.len() >= entry.0 as usize {
            let (total, mut parts) = self.frags.remove(&packet_id).unwrap();
            if parts.len() != total as usize {
                return Ok(None);
            }
            parts.sort_by_key(|(id, _)| *id);
            let mut out = Vec::new();
            for (expected, (id, chunk)) in parts.into_iter().enumerate() {
                if id as usize != expected {
                    return Ok(None);
                }
                out.extend_from_slice(&chunk);
            }
            return Ok(Some(out));
        }
        Ok(None)
    }
}

struct TuicDatagramFull {
    inner: TuicDatagram,
    host: String,
    port: u16,
}

impl Datagram for TuicDatagramFull {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        let host = self.host.clone();
        let port = self.port;
        Box::pin(async move { self.inner.send_impl(&host, port, data).await })
    }
    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move { self.inner.recv_impl().await })
    }
}

pub async fn connect_udp(
    params: &TuicParams,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let generation = network::network_generation();
    let (endpoint, conn) = dial(params).await?;
    authenticate(params, &conn).await?;
    spawn_heartbeat(conn.clone());
    if conn.max_datagram_size().is_none() && params.udp_relay_mode != "quic" {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "tuic: server did not enable QUIC datagrams for native UDP relay",
        ));
    }
    let quic_mode = params.udp_relay_mode == "quic";
    let inner = TuicDatagram {
        _endpoint: endpoint,
        conn,
        session_id: 0,
        packet_id: 0,
        quic_mode,
        generation,
        frags: std::collections::HashMap::new(),
    };
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    Ok(Box::new(TuicDatagramFull {
        inner,
        host: host.to_string(),
        port,
    }))
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    match &profile.params {
        Params::Tuic(params) => connect_tcp(params, host, port).await,
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tuic: profile is not TUIC",
        )),
    }
}
