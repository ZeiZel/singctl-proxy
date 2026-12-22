//! Native WireGuard client data plane.
//!
//! Uses `boringtun` for the Noise/WireGuard protocol state machine and
//! `smoltcp` as the userspace TCP/IP stack. No OS TUN device, NIC, sidecar or
//! external process is required. Endpoint traffic is carried over ordinary
//! UDP sockets; application `connect`/`connect_udp` calls are bridged to
//! smoltcp sockets.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519;
use hickory_proto::op::{Message, MessageType, OpCode, Query};
use hickory_proto::rr::{Name, RData, RecordType};
use sha2::{Digest, Sha256};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use crate::network;
use crate::parse::{Params, Profile, WireGuardParams};
use crate::stream::{Datagram, Stream};

const WG_MTU_DEFAULT: usize = 1420;
const UDP_BUFFER_SIZE: usize = 64 * 1024;
const TCP_BUFFER_SIZE: usize = 128 * 1024;
const CONNECT_READY_TIMEOUT: Duration = Duration::from_secs(15);
const TCP_CONNECT_DEADLINE: Duration = Duration::from_secs(10);
const DNS_QUERY_DEADLINE: Duration = Duration::from_secs(5);
const DNS_RETRY_INTERVAL: Duration = Duration::from_millis(700);

// ---------------------------------------------------------------------------
// smoltcp medium-IP device backed by in-memory packet queues
// ---------------------------------------------------------------------------

struct WgDevice {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    mtu: usize,
}

impl WgDevice {
    fn new(mtu: usize) -> Self {
        Self {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            mtu,
        }
    }
}

struct WgRxToken(Vec<u8>);

struct WgTxToken<'a> {
    queue: &'a mut VecDeque<Vec<u8>>,
}

impl RxToken for WgRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

impl TxToken for WgTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let result = f(&mut buf);
        self.queue.push_back(buf);
        result
    }
}

impl Device for WgDevice {
    type RxToken<'a> = WgRxToken;
    type TxToken<'a> = WgTxToken<'a>;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let data = self.rx.pop_front()?;
        Some((
            WgRxToken(data),
            WgTxToken {
                queue: &mut self.tx,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(WgTxToken {
            queue: &mut self.tx,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

// ---------------------------------------------------------------------------
// Address / key parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct AllowedCidr {
    ip: IpAddr,
    prefix: u8,
}

impl AllowedCidr {
    fn parse(raw: &str) -> io::Result<Self> {
        let raw = raw.trim();
        let (ip_str, prefix) = match raw.split_once('/') {
            Some((ip, p)) => {
                let prefix: u8 = p.parse().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("wireguard: invalid AllowedIPs prefix in {raw:?}"),
                    )
                })?;
                (ip, Some(prefix))
            }
            None => (raw, None),
        };
        let ip: IpAddr = ip_str.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("wireguard: invalid AllowedIPs address {raw:?}"),
            )
        })?;
        let max = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = prefix.unwrap_or(max);
        if prefix > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("wireguard: invalid AllowedIPs prefix in {raw:?}"),
            ));
        }
        Ok(Self { ip, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.ip, ip) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - self.prefix as u32);
                (u32::from(net) & mask) == (u32::from(addr) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - self.prefix as u32);
                (u128::from(net) & mask) == (u128::from(addr) & mask)
            }
            _ => false,
        }
    }
}

fn decode_wg_key(raw: &str, what: &str) -> io::Result<[u8; 32]> {
    let raw = raw.trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(raw))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("wireguard: invalid {what} base64"),
            )
        })?;
    if decoded.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("wireguard: {what} must be 32 bytes"),
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn parse_address_cidr(raw: &str) -> io::Result<IpCidr> {
    let raw = raw.trim();
    let (ip_str, prefix_str) = raw.split_once('/').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("wireguard: Address entry {raw:?} must include a prefix length"),
        )
    })?;
    let ip: IpAddr = ip_str.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("wireguard: invalid Address {raw:?}"),
        )
    })?;
    let prefix: u8 = prefix_str.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("wireguard: invalid Address prefix {raw:?}"),
        )
    })?;
    match ip {
        IpAddr::V4(v4) => {
            if prefix > 32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("wireguard: invalid Address prefix {raw:?}"),
                ));
            }
            let octets = v4.octets();
            Ok(IpCidr::Ipv4(Ipv4Cidr::new(
                Ipv4Address::new(octets[0], octets[1], octets[2], octets[3]),
                prefix,
            )))
        }
        IpAddr::V6(v6) => {
            if prefix > 128 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("wireguard: invalid Address prefix {raw:?}"),
                ));
            }
            let seg = v6.segments();
            Ok(IpCidr::Ipv6(Ipv6Cidr::new(
                Ipv6Address::new(
                    seg[0], seg[1], seg[2], seg[3], seg[4], seg[5], seg[6], seg[7],
                ),
                prefix,
            )))
        }
    }
}

fn parse_dns_server(raw: &str) -> io::Result<SocketAddr> {
    let raw = raw.trim();
    if let Ok(ip) = raw.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, 53));
    }
    raw.parse::<SocketAddr>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("wireguard: invalid DNS server {raw:?}"),
        )
    })
}

fn smol_ip(ip: IpAddr) -> IpAddress {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            IpAddress::Ipv4(Ipv4Address::new(o[0], o[1], o[2], o[3]))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddress::Ipv6(Ipv6Address::new(
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime configuration and channels
// ---------------------------------------------------------------------------

struct PeerConfig {
    public_key: [u8; 32],
    preshared_key: Option<[u8; 32]>,
    endpoint_host: String,
    endpoint_port: u16,
    allowed: Vec<AllowedCidr>,
    keepalive: Option<u16>,
}

struct WireGuardConfig {
    private_key: [u8; 32],
    addresses: Vec<IpCidr>,
    mtu: usize,
    listen_port: u16,
    dns_servers: Vec<SocketAddr>,
    peers: Vec<PeerConfig>,
}

impl WireGuardConfig {
    fn from_params(params: &WireGuardParams) -> io::Result<Self> {
        let private_key = decode_wg_key(&params.private_key, "PrivateKey")?;
        let mut addresses = Vec::new();
        for addr in &params.address {
            addresses.push(parse_address_cidr(addr)?);
        }
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wireguard: [Interface] Address is required",
            ));
        }
        if addresses.len() > 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wireguard: too many [Interface] Address entries (max 8)",
            ));
        }
        let mtu = if params.mtu == 0 {
            WG_MTU_DEFAULT
        } else if !(576..=65535).contains(&params.mtu) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("wireguard: invalid MTU {}", params.mtu),
            ));
        } else {
            params.mtu as usize
        };
        if params.listen_port < 0 || params.listen_port > u16::MAX as i32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("wireguard: invalid ListenPort {}", params.listen_port),
            ));
        }
        let listen_port = params.listen_port as u16;
        let mut dns_servers = Vec::new();
        for d in &params.dns {
            dns_servers.push(parse_dns_server(d)?);
        }
        let mut peers = Vec::new();
        for (idx, peer) in params.peers.iter().enumerate() {
            if peer.endpoint_host.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("wireguard: [Peer #{}] has no Endpoint", idx + 1),
                ));
            }
            if !(1..=u16::MAX as i32).contains(&peer.endpoint_port) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("wireguard: [Peer #{}] has invalid Endpoint port", idx + 1),
                ));
            }
            let public_key = decode_wg_key(&peer.public_key, "PublicKey")?;
            let preshared_key = if peer.preshared_key.trim().is_empty() {
                None
            } else {
                Some(decode_wg_key(&peer.preshared_key, "PresharedKey")?)
            };
            let mut allowed = Vec::new();
            for cidr in &peer.allowed_ips {
                allowed.push(AllowedCidr::parse(cidr)?);
            }
            if allowed.is_empty() {
                // wg-quick defaults omitted AllowedIPs to a full tunnel.
                allowed.push(AllowedCidr {
                    ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    prefix: 0,
                });
                allowed.push(AllowedCidr {
                    ip: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                    prefix: 0,
                });
            }
            if peer.persistent_keepalive < 0 || peer.persistent_keepalive > u16::MAX as i32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("wireguard: [Peer #{}] invalid PersistentKeepalive", idx + 1),
                ));
            }
            let keepalive = if peer.persistent_keepalive > 0 {
                Some(peer.persistent_keepalive as u16)
            } else {
                None
            };
            peers.push(PeerConfig {
                public_key,
                preshared_key,
                endpoint_host: peer.endpoint_host.clone(),
                endpoint_port: peer.endpoint_port as u16,
                allowed,
                keepalive,
            });
        }
        if peers.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wireguard: config has no peers",
            ));
        }
        Ok(Self {
            private_key,
            addresses,
            mtu,
            listen_port,
            dns_servers,
            peers,
        })
    }
}

enum StreamMsg {
    Data(Vec<u8>),
    Shutdown,
}

enum Command {
    TcpConnect {
        host: String,
        port: u16,
        upload_rx: mpsc::UnboundedReceiver<StreamMsg>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
        ready: oneshot::Sender<io::Result<()>>,
    },
    UdpConnect {
        host: String,
        port: u16,
        upload_rx: mpsc::UnboundedReceiver<Vec<u8>>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
        ready: oneshot::Sender<io::Result<()>>,
    },
}

// ---------------------------------------------------------------------------
// Public stream / datagram wrappers
// ---------------------------------------------------------------------------

struct WgStream {
    upload_tx: mpsc::UnboundedSender<StreamMsg>,
    download_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    read_buf: Vec<u8>,
    read_off: usize,
    eof: bool,
}

impl AsyncRead for WgStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        loop {
            if self.read_off < self.read_buf.len() {
                let rest = &self.read_buf[self.read_off..];
                let n = rest.len().min(buf.remaining());
                buf.put_slice(&rest[..n]);
                self.read_off += n;
                if self.read_off >= self.read_buf.len() {
                    self.read_buf.clear();
                    self.read_off = 0;
                }
                return std::task::Poll::Ready(Ok(()));
            }
            if self.eof {
                return std::task::Poll::Ready(Ok(()));
            }
            match self.download_rx.poll_recv(cx) {
                std::task::Poll::Ready(Some(data)) => {
                    if data.is_empty() {
                        continue;
                    }
                    self.read_buf = data;
                    self.read_off = 0;
                }
                std::task::Poll::Ready(None) => {
                    self.eof = true;
                    return std::task::Poll::Ready(Ok(()));
                }
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for WgStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        if buf.is_empty() {
            return std::task::Poll::Ready(Ok(0));
        }
        match self.upload_tx.send(StreamMsg::Data(buf.to_vec())) {
            Ok(()) => std::task::Poll::Ready(Ok(buf.len())),
            Err(_) => std::task::Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "wireguard: connection closed",
            ))),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let _ = self.upload_tx.send(StreamMsg::Shutdown);
        std::task::Poll::Ready(Ok(()))
    }
}

struct WgDatagram {
    upload_tx: mpsc::UnboundedSender<Vec<u8>>,
    download_rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl Datagram for WgDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.upload_tx.send(data.to_vec()).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "wireguard: UDP relay closed")
            })
        })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            self.download_rx.recv().await.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "wireguard: UDP relay closed")
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Runtime state
// ---------------------------------------------------------------------------

struct WgPeerState {
    allowed: Vec<AllowedCidr>,
    tunnel: Tunn,
    remote: SocketAddr,
}

struct TcpConnState {
    handle: SocketHandle,
    upload_rx: mpsc::UnboundedReceiver<StreamMsg>,
    download_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    pending_upload: VecDeque<u8>,
    upload_closed: bool,
    close_after_upload: bool,
    ready: Option<oneshot::Sender<io::Result<()>>>,
    deadline: Instant,
    established: bool,
}

struct UdpConnState {
    handle: SocketHandle,
    upload_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    download_tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    remote: IpAddr,
    remote_port: u16,
    upload_closed: bool,
}

enum PendingKind {
    Tcp {
        upload_rx: mpsc::UnboundedReceiver<StreamMsg>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
        ready: oneshot::Sender<io::Result<()>>,
    },
    Udp {
        upload_rx: mpsc::UnboundedReceiver<Vec<u8>>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
        ready: oneshot::Sender<io::Result<()>>,
    },
}

struct DnsQueryState {
    kind: PendingKind,
    handle: SocketHandle,
    host: String,
    port: u16,
    query_id: u16,
    query_bytes: Vec<u8>,
    server_idx: usize,
    last_send: Instant,
    deadline: Instant,
    attempts: u32,
}

struct WgRuntime {
    peers: Vec<WgPeerState>,
    sockets: SocketSet<'static>,
    iface: Interface,
    device: WgDevice,
    cmd_rx: mpsc::UnboundedReceiver<Command>,
    event_rx: mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>,
    udp4: Option<Arc<UdpSocket>>,
    udp6: Option<Arc<UdpSocket>>,
    tcp_conns: HashMap<u64, TcpConnState>,
    udp_conns: HashMap<u64, UdpConnState>,
    dns_queries: HashMap<u64, DnsQueryState>,
    dns_servers: Vec<SocketAddr>,
    next_conn_id: u64,
    next_port: u16,
    generation: u64,
    start: Instant,
    last_timers: Instant,
}

fn peer_for_ip(peers: &[WgPeerState], dst: IpAddr) -> Option<usize> {
    let mut best: Option<(usize, u8)> = None;
    for (idx, peer) in peers.iter().enumerate() {
        for cidr in &peer.allowed {
            if cidr.contains(dst) && best.map(|(_, p)| cidr.prefix > p).unwrap_or(true) {
                best = Some((idx, cidr.prefix));
            }
        }
    }
    best.map(|(idx, _)| idx)
}

impl WgRuntime {
    fn lookup_peer(&self, dst: IpAddr) -> Option<usize> {
        peer_for_ip(&self.peers, dst)
    }

    fn has_v4(&self) -> bool {
        self.iface
            .ip_addrs()
            .iter()
            .any(|a| matches!(a, IpCidr::Ipv4(_)))
    }

    fn has_v6(&self) -> bool {
        self.iface
            .ip_addrs()
            .iter()
            .any(|a| matches!(a, IpCidr::Ipv6(_)))
    }

    fn validate_destination(&self, ip: IpAddr) -> io::Result<()> {
        let peer = self.lookup_peer(ip).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("wireguard: destination {ip} is not covered by any peer AllowedIPs"),
            )
        })?;
        let _ = peer;
        let source = self.iface.get_source_address(&smol_ip(ip));
        if source.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("wireguard: no interface Address for destination {ip}"),
            ));
        }
        Ok(())
    }

    fn alloc_port(&mut self) -> u16 {
        let p = self.next_port;
        self.next_port = if self.next_port >= 60000 {
            30000
        } else {
            self.next_port + 1
        };
        p
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_conn_id;
        self.next_conn_id += 1;
        id
    }

    async fn send_peer_udp(&self, addr: SocketAddr, packet: &[u8]) -> io::Result<()> {
        let sock = match addr {
            SocketAddr::V4(_) => self.udp4.as_ref(),
            SocketAddr::V6(_) => self.udp6.as_ref(),
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("wireguard: no UDP socket for endpoint {addr}"),
            )
        })?;
        sock.send_to(packet, addr).await?;
        Ok(())
    }

    fn setup_tcp(
        &mut self,
        ip: IpAddr,
        port: u16,
        upload_rx: mpsc::UnboundedReceiver<StreamMsg>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> io::Result<TcpConnState> {
        if port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wireguard: destination port 0",
            ));
        }
        self.validate_destination(ip)?;
        let local_port = self.alloc_port();
        let rx = tcp::SocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]);
        let tx = tcp::SocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]);
        let mut socket = tcp::Socket::new(rx, tx);
        socket.set_keep_alive(Some(smoltcp::time::Duration::from_secs(20)));
        socket
            .connect(self.iface.context(), (smol_ip(ip), port), local_port)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("wireguard: tcp connect setup: {e}"),
                )
            })?;
        let handle = self.sockets.add(socket);
        Ok(TcpConnState {
            handle,
            upload_rx,
            download_tx: Some(download_tx),
            pending_upload: VecDeque::new(),
            upload_closed: false,
            close_after_upload: false,
            ready: None,
            deadline: Instant::now() + TCP_CONNECT_DEADLINE,
            established: false,
        })
    }

    fn setup_udp(
        &mut self,
        ip: IpAddr,
        port: u16,
        upload_rx: mpsc::UnboundedReceiver<Vec<u8>>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> io::Result<UdpConnState> {
        if port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wireguard: destination port 0",
            ));
        }
        self.validate_destination(ip)?;
        let local_port = self.alloc_port();
        let rx_meta = vec![udp::PacketMetadata::EMPTY; 32];
        let tx_meta = vec![udp::PacketMetadata::EMPTY; 32];
        let mut socket = udp::Socket::new(
            udp::PacketBuffer::new(rx_meta, vec![0u8; UDP_BUFFER_SIZE]),
            udp::PacketBuffer::new(tx_meta, vec![0u8; UDP_BUFFER_SIZE]),
        );
        socket.bind(local_port).map_err(|e| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("wireguard: udp bind: {e}"),
            )
        })?;
        let handle = self.sockets.add(socket);
        Ok(UdpConnState {
            handle,
            upload_rx,
            download_tx,
            pending: VecDeque::new(),
            remote: ip,
            remote_port: port,
            upload_closed: false,
        })
    }

    fn start_tcp(
        &mut self,
        ip: IpAddr,
        port: u16,
        upload_rx: mpsc::UnboundedReceiver<StreamMsg>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
        ready: oneshot::Sender<io::Result<()>>,
    ) {
        match self.setup_tcp(ip, port, upload_rx, download_tx) {
            Ok(mut state) => {
                state.ready = Some(ready);
                let id = self.next_id();
                self.tcp_conns.insert(id, state);
            }
            Err(e) => {
                let _ = ready.send(Err(e));
            }
        }
    }

    fn start_udp(
        &mut self,
        ip: IpAddr,
        port: u16,
        upload_rx: mpsc::UnboundedReceiver<Vec<u8>>,
        download_tx: mpsc::UnboundedSender<Vec<u8>>,
        ready: oneshot::Sender<io::Result<()>>,
    ) {
        match self.setup_udp(ip, port, upload_rx, download_tx) {
            Ok(state) => {
                let id = self.next_id();
                self.udp_conns.insert(id, state);
                let _ = ready.send(Ok(()));
            }
            Err(e) => {
                let _ = ready.send(Err(e));
            }
        }
    }

    fn start_dns(&mut self, host: String, port: u16, kind: PendingKind) {
        if self.dns_servers.is_empty() {
            let msg =
                format!("wireguard: cannot resolve {host:?}: profile has no DNS server configured");
            fail_pending(kind, io::Error::new(io::ErrorKind::InvalidInput, msg));
            return;
        }
        // Validate at least that the first DNS server is in AllowedIPs; if none
        // of the configured servers are allowed, fail closed.
        let first_server = match self
            .dns_servers
            .iter()
            .copied()
            .find(|s| self.lookup_peer(s.ip()).is_some())
        {
            Some(s) => s,
            None => {
                let msg =
                    "wireguard: no configured DNS server is covered by peer AllowedIPs".to_string();
                fail_pending(kind, io::Error::new(io::ErrorKind::PermissionDenied, msg));
                return;
            }
        };
        let query_type = if self.has_v4() {
            RecordType::A
        } else if self.has_v6() {
            RecordType::AAAA
        } else {
            fail_pending(
                kind,
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "wireguard: no Address configured for DNS resolution",
                ),
            );
            return;
        };
        let query_id = (rand::random::<u16>()) | 1;
        let query_bytes = match build_dns_query(&host, query_type, query_id) {
            Ok(b) => b,
            Err(e) => {
                fail_pending(kind, e);
                return;
            }
        };
        let local_port = self.alloc_port();
        let rx_meta = vec![udp::PacketMetadata::EMPTY; 8];
        let tx_meta = vec![udp::PacketMetadata::EMPTY; 8];
        let mut socket = udp::Socket::new(
            udp::PacketBuffer::new(rx_meta, vec![0u8; 4096]),
            udp::PacketBuffer::new(tx_meta, vec![0u8; 4096]),
        );
        if let Err(e) = socket.bind(local_port) {
            fail_pending(
                kind,
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("wireguard: DNS socket bind: {e}"),
                ),
            );
            return;
        }
        if let Err(e) = socket.send_slice(
            &query_bytes,
            (smol_ip(first_server.ip()), first_server.port()),
        ) {
            fail_pending(
                kind,
                io::Error::other(format!("wireguard: DNS send failed: {e}")),
            );
            return;
        }
        let handle = self.sockets.add(socket);
        let server_idx = self
            .dns_servers
            .iter()
            .position(|s| *s == first_server)
            .unwrap_or(0);
        let id = self.next_id();
        self.dns_queries.insert(
            id,
            DnsQueryState {
                kind,
                handle,
                host,
                port,
                query_id,
                query_bytes,
                server_idx,
                last_send: Instant::now(),
                deadline: Instant::now() + DNS_QUERY_DEADLINE,
                attempts: 0,
            },
        );
    }

    fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::TcpConnect {
                host,
                port,
                upload_rx,
                download_tx,
                ready,
            } => match host.parse::<IpAddr>() {
                Ok(ip) => self.start_tcp(ip, port, upload_rx, download_tx, ready),
                Err(_) => self.start_dns(
                    host,
                    port,
                    PendingKind::Tcp {
                        upload_rx,
                        download_tx,
                        ready,
                    },
                ),
            },
            Command::UdpConnect {
                host,
                port,
                upload_rx,
                download_tx,
                ready,
            } => match host.parse::<IpAddr>() {
                Ok(ip) => self.start_udp(ip, port, upload_rx, download_tx, ready),
                Err(_) => self.start_dns(
                    host,
                    port,
                    PendingKind::Udp {
                        upload_rx,
                        download_tx,
                        ready,
                    },
                ),
            },
        }
    }

    fn poll_dns(&mut self) {
        let now = Instant::now();
        let has_v4 = self.has_v4();
        let peers = &self.peers;
        let dns_servers = &self.dns_servers;
        let sockets = &mut self.sockets;
        let mut completed: Vec<(u64, Option<IpAddr>, Option<io::Error>)> = Vec::new();
        for (&id, query) in self.dns_queries.iter_mut() {
            let socket = sockets.get_mut::<udp::Socket>(query.handle);
            let mut answer: Option<IpAddr> = None;
            while socket.can_recv() {
                let mut buf = [0u8; 2048];
                match socket.recv_slice(&mut buf) {
                    Ok((n, _meta)) => {
                        if let Some(ip) = parse_dns_answer(&buf[..n], query.query_id, has_v4) {
                            answer = Some(ip);
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Some(ip) = answer {
                completed.push((id, Some(ip), None));
                continue;
            }
            if now >= query.deadline {
                let err = io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("wireguard: DNS query for {:?} timed out", query.host),
                );
                completed.push((id, None, Some(err)));
                continue;
            }
            if now.duration_since(query.last_send) >= DNS_RETRY_INTERVAL {
                // Retry, cycling through permitted DNS servers.
                let start = (query.server_idx + 1) % dns_servers.len().max(1);
                let mut chosen = None;
                for off in 0..dns_servers.len() {
                    let idx = (start + off) % dns_servers.len();
                    let server = dns_servers[idx];
                    if peer_for_ip(peers, server.ip()).is_some() {
                        chosen = Some((idx, server));
                        break;
                    }
                }
                if let Some((idx, server)) = chosen {
                    query.server_idx = idx;
                    query.attempts += 1;
                    query.last_send = now;
                    let socket = sockets.get_mut::<udp::Socket>(query.handle);
                    let _ = socket
                        .send_slice(&query.query_bytes, (smol_ip(server.ip()), server.port()));
                }
            }
        }
        for (id, answer, err) in completed {
            let Some(query) = self.dns_queries.remove(&id) else {
                continue;
            };
            self.sockets.remove(query.handle);
            match (answer, err) {
                (Some(ip), _) => match query.kind {
                    PendingKind::Tcp {
                        upload_rx,
                        download_tx,
                        ready,
                    } => self.start_tcp(ip, query.port, upload_rx, download_tx, ready),
                    PendingKind::Udp {
                        upload_rx,
                        download_tx,
                        ready,
                    } => self.start_udp(ip, query.port, upload_rx, download_tx, ready),
                },
                (None, Some(err)) => fail_pending(query.kind, err),
                (None, None) => fail_pending(
                    query.kind,
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("wireguard: DNS resolution failed for {:?}", query.host),
                    ),
                ),
            }
        }
    }

    fn poll_tcp(&mut self) {
        let sockets = &mut self.sockets;
        let now = Instant::now();
        let mut remove: Vec<u64> = Vec::new();
        for (&id, st) in self.tcp_conns.iter_mut() {
            let socket = sockets.get_mut::<tcp::Socket>(st.handle);
            let state = socket.state();
            if !st.established {
                match state {
                    tcp::State::Established => {
                        st.established = true;
                        if let Some(tx) = st.ready.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    tcp::State::Closed => {
                        if let Some(tx) = st.ready.take() {
                            let _ = tx.send(Err(io::Error::new(
                                io::ErrorKind::ConnectionRefused,
                                "wireguard: TCP connection refused or closed",
                            )));
                        }
                        remove.push(id);
                        continue;
                    }
                    _ => {}
                }
                if !st.established && now >= st.deadline {
                    if let Some(tx) = st.ready.take() {
                        let _ = tx.send(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "wireguard: TCP connect timeout",
                        )));
                    }
                    socket.abort();
                    remove.push(id);
                    continue;
                }
            }

            if !st.upload_closed {
                loop {
                    if st.pending_upload.is_empty() {
                        match st.upload_rx.try_recv() {
                            Ok(StreamMsg::Data(data)) => {
                                if data.is_empty() {
                                    continue;
                                }
                                st.pending_upload.extend(data);
                            }
                            Ok(StreamMsg::Shutdown)
                            | Err(mpsc::error::TryRecvError::Disconnected) => {
                                st.upload_closed = true;
                                st.close_after_upload = true;
                                break;
                            }
                            Err(mpsc::error::TryRecvError::Empty) => break,
                        }
                    }
                    if !st.pending_upload.is_empty() {
                        if !socket.can_send() {
                            break;
                        }
                        let data = st.pending_upload.make_contiguous();
                        let n = data.len().min(16 * 1024);
                        match socket.send_slice(&data[..n]) {
                            Ok(sent) => {
                                st.pending_upload.drain(..sent);
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            if st.upload_closed && st.close_after_upload && st.pending_upload.is_empty() {
                socket.close();
                st.close_after_upload = false;
            }

            if st.established && st.download_tx.is_some() {
                loop {
                    if !socket.can_recv() {
                        break;
                    }
                    let mut buf = [0u8; 16 * 1024];
                    match socket.recv_slice(&mut buf) {
                        Ok(n) => {
                            if n > 0
                                && let Some(tx) = &st.download_tx
                                && tx.send(buf[..n].to_vec()).is_err()
                            {
                                socket.abort();
                                st.download_tx = None;
                                break;
                            }
                        }
                        Err(tcp::RecvError::Finished) => {
                            st.download_tx = None;
                            break;
                        }
                        Err(tcp::RecvError::InvalidState) => break,
                    }
                }
                if matches!(
                    socket.state(),
                    tcp::State::CloseWait
                        | tcp::State::Closing
                        | tcp::State::LastAck
                        | tcp::State::TimeWait
                        | tcp::State::Closed
                ) && !socket.can_recv()
                {
                    st.download_tx = None;
                }
            }

            if socket.state() == tcp::State::Closed {
                remove.push(id);
            }
        }
        for id in remove {
            if let Some(mut st) = self.tcp_conns.remove(&id) {
                let _ = self.sockets.remove(st.handle);
                if let Some(tx) = st.ready.take() {
                    let _ = tx.send(Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "wireguard: TCP connection closed",
                    )));
                }
            }
        }
    }

    fn poll_udp(&mut self) {
        let sockets = &mut self.sockets;
        let mut remove: Vec<u64> = Vec::new();
        for (&id, st) in self.udp_conns.iter_mut() {
            loop {
                if st.pending.len() >= 256 {
                    break;
                }
                match st.upload_rx.try_recv() {
                    Ok(data) => st.pending.push_back(data),
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        st.upload_closed = true;
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                }
            }
            if st.upload_closed && st.pending.is_empty() {
                remove.push(id);
                continue;
            }
            let socket = sockets.get_mut::<udp::Socket>(st.handle);
            while let Some(front) = st.pending.front() {
                if !socket.can_send() {
                    break;
                }
                let payload = front.clone();
                match socket.send_slice(&payload, (smol_ip(st.remote), st.remote_port)) {
                    Ok(()) => {
                        st.pending.pop_front();
                    }
                    Err(_) => break,
                }
            }
            let mut client_gone = false;
            while socket.can_recv() {
                let mut buf = [0u8; 65535];
                match socket.recv_slice(&mut buf) {
                    Ok((n, meta)) => {
                        let from_ip: IpAddr = meta.endpoint.addr.into();
                        if from_ip != st.remote || meta.endpoint.port != st.remote_port {
                            continue;
                        }
                        if st.download_tx.send(buf[..n].to_vec()).is_err() {
                            client_gone = true;
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if client_gone {
                remove.push(id);
            }
        }
        for id in remove {
            if let Some(st) = self.udp_conns.remove(&id) {
                let _ = self.sockets.remove(st.handle);
            }
        }
    }

    fn select_peer(&self, data: &[u8], src: SocketAddr) -> Option<usize> {
        let peer_idx = match Tunn::parse_incoming_packet(data) {
            Ok(boringtun::noise::Packet::HandshakeResponse(p)) => Some(p.receiver_idx >> 8),
            Ok(boringtun::noise::Packet::PacketCookieReply(p)) => Some(p.receiver_idx >> 8),
            Ok(boringtun::noise::Packet::PacketData(p)) => Some(p.receiver_idx >> 8),
            Ok(boringtun::noise::Packet::HandshakeInit(_)) | Err(_) => None,
        };
        if let Some(idx) = peer_idx {
            let idx = idx as usize;
            if idx < self.peers.len() {
                return Some(idx);
            }
        }
        if let Some(idx) = self.peers.iter().position(|p| p.remote == src) {
            return Some(idx);
        }
        if self.peers.len() == 1 { Some(0) } else { None }
    }

    fn process_udp(
        &mut self,
        data: Vec<u8>,
        src: SocketAddr,
        outbound: &mut Vec<(SocketAddr, Vec<u8>)>,
        inbound_packets: &mut Vec<Vec<u8>>,
    ) {
        let Some(idx) = self.select_peer(&data, src) else {
            return;
        };
        let allowed = self.peers[idx].allowed.clone();
        let mut dst = vec![0u8; 65536];
        let first = self.peers[idx]
            .tunnel
            .decapsulate(Some(src.ip()), &data, &mut dst);
        let mut flush = false;
        match first {
            TunnResult::Done => {}
            TunnResult::Err(_) => return,
            TunnResult::WriteToNetwork(packet) => {
                outbound.push((src, packet.to_vec()));
                flush = true;
            }
            TunnResult::WriteToTunnelV4(packet, addr) => {
                if allowed.iter().any(|c| c.contains(IpAddr::V4(addr))) {
                    inbound_packets.push(packet.to_vec());
                }
            }
            TunnResult::WriteToTunnelV6(packet, addr) => {
                if allowed.iter().any(|c| c.contains(IpAddr::V6(addr))) {
                    inbound_packets.push(packet.to_vec());
                }
            }
        }
        // A non-error decapsulation proves the packet was authenticated by the
        // peer key (including valid keepalives, which yield Done). WireGuard
        // endpoint roaming is therefore safe to apply here.
        self.peers[idx].remote = src;
        if flush {
            for _ in 0..256 {
                match self.peers[idx].tunnel.decapsulate(None, &[], &mut dst) {
                    TunnResult::WriteToNetwork(packet) => {
                        outbound.push((src, packet.to_vec()));
                    }
                    TunnResult::WriteToTunnelV4(packet, addr) => {
                        if allowed.iter().any(|c| c.contains(IpAddr::V4(addr))) {
                            inbound_packets.push(packet.to_vec());
                        }
                    }
                    TunnResult::WriteToTunnelV6(packet, addr) => {
                        if allowed.iter().any(|c| c.contains(IpAddr::V6(addr))) {
                            inbound_packets.push(packet.to_vec());
                        }
                    }
                    TunnResult::Done | TunnResult::Err(_) => break,
                }
            }
        }
    }

    fn drain_device_tx(&mut self, outbound: &mut Vec<(SocketAddr, Vec<u8>)>) {
        let packets: Vec<Vec<u8>> = self.device.tx.drain(..).collect();
        for pkt in packets {
            let Some(dst_addr) = Tunn::dst_address(&pkt) else {
                continue;
            };
            let Some(idx) = self.lookup_peer(dst_addr) else {
                continue;
            };
            let remote = self.peers[idx].remote;
            let mut dst = vec![0u8; 65536];
            match self.peers[idx].tunnel.encapsulate(&pkt, &mut dst) {
                TunnResult::WriteToNetwork(packet) => {
                    outbound.push((remote, packet.to_vec()));
                }
                TunnResult::Done => {}
                TunnResult::Err(_) => {}
                _ => {}
            }
        }
    }

    fn update_timers(&mut self, outbound: &mut Vec<(SocketAddr, Vec<u8>)>) {
        if self.last_timers.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.last_timers = Instant::now();
        for idx in 0..self.peers.len() {
            let remote = self.peers[idx].remote;
            let mut buf = vec![0u8; 2048];
            match self.peers[idx].tunnel.update_timers(&mut buf) {
                TunnResult::WriteToNetwork(packet) => {
                    outbound.push((remote, packet.to_vec()));
                }
                TunnResult::Err(_) => {
                    let mut hbuf = vec![0u8; 2048];
                    if let TunnResult::WriteToNetwork(packet) = self.peers[idx]
                        .tunnel
                        .format_handshake_initiation(&mut hbuf, false)
                    {
                        outbound.push((remote, packet.to_vec()));
                    }
                }
                _ => {}
            }
        }
    }
}

fn fail_pending(kind: PendingKind, err: io::Error) {
    match kind {
        PendingKind::Tcp { ready, .. } | PendingKind::Udp { ready, .. } => {
            let _ = ready.send(Err(err));
        }
    }
}

fn build_dns_query(host: &str, qtype: RecordType, id: u16) -> io::Result<Vec<u8>> {
    let fqdn = if host.trim_end_matches('.').is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wireguard: empty DNS name",
        ));
    } else if host.ends_with('.') {
        host.to_string()
    } else {
        format!("{host}.")
    };
    let name = Name::from_str(&fqdn).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("wireguard: invalid DNS name {host:?}: {e}"),
        )
    })?;
    let mut msg = Message::new(id, MessageType::Query, OpCode::Query);
    msg.metadata.recursion_desired = true;
    msg.add_query(Query::query(name, qtype));
    msg.to_vec().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("wireguard: DNS query encode failed: {e}"),
        )
    })
}

fn parse_dns_answer(buf: &[u8], expected_id: u16, prefer_v4: bool) -> Option<IpAddr> {
    let msg = Message::from_vec(buf).ok()?;
    if msg.metadata.id != expected_id || msg.metadata.message_type != MessageType::Response {
        return None;
    }
    let mut first: Option<IpAddr> = None;
    for rec in &msg.answers {
        let ip = match &rec.data {
            RData::A(a) => IpAddr::V4(a.0),
            RData::AAAA(a) => IpAddr::V6(a.0),
            _ => continue,
        };
        if let Some(()) = match (&ip, prefer_v4) {
            (IpAddr::V4(_), true) => Some(()),
            (IpAddr::V6(_), false) => Some(()),
            _ => None,
        } {
            return Some(ip);
        }
        if first.is_none() {
            first = Some(ip);
        }
    }
    first
}

// ---------------------------------------------------------------------------
// Runtime construction and registry
// ---------------------------------------------------------------------------

fn runtime_key(params: &WireGuardParams, generation: u64) -> io::Result<String> {
    let bytes = serde_json::to_vec(params)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("wireguard: {e}")))?;
    let digest = Sha256::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{hex}|gen={generation}"))
}

fn registry() -> &'static Mutex<HashMap<String, Arc<mpsc::UnboundedSender<Command>>>> {
    static REG: OnceLock<Mutex<HashMap<String, Arc<mpsc::UnboundedSender<Command>>>>> =
        OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn clear_registry() {
    if let Ok(mut map) = registry().lock() {
        map.clear();
    }
}

fn ensure_reset_hook() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        network::register_reset_hook(Box::new(clear_registry));
    });
}

async fn get_runtime(params: &WireGuardParams) -> io::Result<Arc<mpsc::UnboundedSender<Command>>> {
    ensure_reset_hook();
    let generation = network::network_generation();
    let key = runtime_key(params, generation)?;
    if let Ok(map) = registry().lock()
        && let Some(existing) = map.get(&key)
    {
        return Ok(existing.clone());
    }

    let cfg = WireGuardConfig::from_params(params)?;
    // Resolve endpoint hostnames outside the tunnel (bootstrap); on network
    // reset the runtime is cleared and endpoints are resolved again.
    let mut resolved = Vec::with_capacity(cfg.peers.len());
    for peer in &cfg.peers {
        let addrs = tokio::time::timeout(
            crate::transport::CONNECT_TIMEOUT,
            network::resolve_host(&peer.endpoint_host, peer.endpoint_port),
        )
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "wireguard: endpoint resolution timeout",
            )
        })?
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!(
                    "wireguard: cannot resolve endpoint {}:{}: {e}",
                    peer.endpoint_host, peer.endpoint_port
                ),
            )
        })?;
        // Prefer IPv4 when a hostname is dual-stack (common for `localhost`).
        let addr = addrs
            .iter()
            .find(|a| a.is_ipv4())
            .or_else(|| addrs.first())
            .copied()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!(
                        "wireguard: endpoint {}:{} resolved to no addresses",
                        peer.endpoint_host, peer.endpoint_port
                    ),
                )
            })?;
        resolved.push(addr);
    }
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }

    let need_v4 = resolved.iter().any(|a| a.is_ipv4());
    let need_v6 = resolved.iter().any(|a| a.is_ipv6());
    let bind_port = cfg.listen_port;
    let udp4 = if need_v4 {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), bind_port);
        let sock = UdpSocket::bind(addr).await.map_err(|e| {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("wireguard: cannot bind UDP ListenPort {bind_port}: {e}"),
            )
        })?;
        Some(Arc::new(sock))
    } else {
        None
    };
    let udp6 = if need_v6 {
        let port = if need_v4 { 0 } else { bind_port };
        let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
        let sock = UdpSocket::bind(addr).await.map_err(|e| {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("wireguard: cannot bind UDP ListenPort {port}: {e}"),
            )
        })?;
        Some(Arc::new(sock))
    } else {
        None
    };

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Command>();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<(Vec<u8>, SocketAddr)>();
    for sock in [&udp4, &udp6].into_iter().flatten() {
        let sock = sock.clone();
        let tx = event_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, src)) = sock.recv_from(&mut buf).await {
                if tx.send((buf[..n].to_vec(), src)).is_err() {
                    break;
                }
            }
        });
    }

    let mut device = WgDevice::new(cfg.mtu);
    let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ip);
    iface_cfg.random_seed = rand::random::<u64>();
    let mut iface = Interface::new(iface_cfg, &mut device, SmolInstant::from_millis(0));
    iface.update_ip_addrs(|addrs| {
        for cidr in &cfg.addresses {
            let _ = addrs.push(*cidr);
        }
    });
    let own_v4 = cfg.addresses.iter().find_map(|c| match c {
        IpCidr::Ipv4(v4) => Some(v4.address()),
        _ => None,
    });
    let own_v6 = cfg.addresses.iter().find_map(|c| match c {
        IpCidr::Ipv6(v6) => Some(v6.address()),
        _ => None,
    });
    if let Some(gw) = own_v4 {
        iface
            .routes_mut()
            .add_default_ipv4_route(gw)
            .map_err(|e| io::Error::other(format!("wireguard: cannot install IPv4 route: {e}")))?;
    }
    if let Some(gw) = own_v6 {
        iface
            .routes_mut()
            .add_default_ipv6_route(gw)
            .map_err(|e| io::Error::other(format!("wireguard: cannot install IPv6 route: {e}")))?;
    }

    let mut peers = Vec::with_capacity(cfg.peers.len());
    for (idx, peer_cfg) in cfg.peers.iter().enumerate() {
        let private = x25519::StaticSecret::from(cfg.private_key);
        let public = x25519::PublicKey::from(peer_cfg.public_key);
        let tunnel = Tunn::new(
            private,
            public,
            peer_cfg.preshared_key,
            peer_cfg.keepalive,
            idx as u32,
            None,
        );
        peers.push(WgPeerState {
            allowed: peer_cfg.allowed.clone(),
            tunnel,
            remote: resolved[idx],
        });
    }

    let sockets: SocketSet<'static> = SocketSet::new(Vec::new());
    let mut runtime = WgRuntime {
        peers,
        sockets,
        iface,
        device,
        cmd_rx,
        event_rx,
        udp4,
        udp6,
        tcp_conns: HashMap::new(),
        udp_conns: HashMap::new(),
        dns_queries: HashMap::new(),
        dns_servers: cfg.dns_servers.clone(),
        next_conn_id: 1,
        next_port: 30000 + (rand::random::<u16>() % 15000),
        generation,
        start: Instant::now(),
        last_timers: Instant::now(),
    };

    // Send initial handshake initiations.
    let mut initial = Vec::new();
    for idx in 0..runtime.peers.len() {
        let remote = runtime.peers[idx].remote;
        let mut buf = vec![0u8; 2048];
        if let TunnResult::WriteToNetwork(packet) = runtime.peers[idx]
            .tunnel
            .format_handshake_initiation(&mut buf, false)
        {
            initial.push((remote, packet.to_vec()));
        }
    }
    let sender_tx = cmd_tx.clone();
    tokio::spawn(async move {
        for (addr, pkt) in initial {
            let _ = runtime.send_peer_udp(addr, &pkt).await;
        }
        let mut ticker = tokio::time::interval(Duration::from_millis(2));
        loop {
            if network::network_generation() != runtime.generation {
                break;
            }
            tokio::select! {
                cmd = runtime.cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => runtime.handle_command(cmd),
                        None => break,
                    }
                }
                ev = runtime.event_rx.recv() => {
                    if let Some((data, src)) = ev {
                        let mut outbound = Vec::new();
                        let mut inbound = Vec::new();
                        runtime.process_udp(data, src, &mut outbound, &mut inbound);
                        runtime.device.rx.extend(inbound);
                        for (addr, pkt) in outbound {
                            let _ = runtime.send_peer_udp(addr, &pkt).await;
                        }
                    }
                }
                _ = ticker.tick() => {}
            }
            runtime.poll_dns();
            runtime.poll_tcp();
            runtime.poll_udp();
            let now = SmolInstant::from_millis(runtime.start.elapsed().as_millis() as i64);
            runtime
                .iface
                .poll(now, &mut runtime.device, &mut runtime.sockets);
            let mut outbound = Vec::new();
            runtime.drain_device_tx(&mut outbound);
            runtime.update_timers(&mut outbound);
            for (addr, pkt) in outbound {
                let _ = runtime.send_peer_udp(addr, &pkt).await;
            }
        }
    });
    let sender = Arc::new(sender_tx);
    {
        let mut map = registry().lock().unwrap();
        if let Some(existing) = map.get(&key) {
            return Ok(existing.clone());
        }
        map.insert(key, sender.clone());
    }
    Ok(sender)
}

// Public profile entry points ------------------------------------------------

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let Params::WireGuard(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wireguard: profile is not WireGuard",
        ));
    };
    let sender = get_runtime(params).await?;
    let (upload_tx, upload_rx) = mpsc::unbounded_channel();
    let (download_tx, download_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    sender
        .send(Command::TcpConnect {
            host: host.to_string(),
            port,
            upload_rx,
            download_tx,
            ready: ready_tx,
        })
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "wireguard: runtime unavailable",
            )
        })?;
    match tokio::time::timeout(CONNECT_READY_TIMEOUT, ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(Box::new(WgStream {
            upload_tx,
            download_rx,
            read_buf: Vec::new(),
            read_off: 0,
            eof: false,
        })),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_)) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "wireguard: runtime stopped before connect completed",
        )),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "wireguard: connect timeout",
        )),
    }
}

pub async fn connect_udp(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let Params::WireGuard(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wireguard: profile is not WireGuard",
        ));
    };
    let sender = get_runtime(params).await?;
    let (upload_tx, upload_rx) = mpsc::unbounded_channel();
    let (download_tx, download_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    sender
        .send(Command::UdpConnect {
            host: host.to_string(),
            port,
            upload_rx,
            download_tx,
            ready: ready_tx,
        })
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "wireguard: runtime unavailable",
            )
        })?;
    match tokio::time::timeout(CONNECT_READY_TIMEOUT, ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(Box::new(WgDatagram {
            upload_tx,
            download_rx,
        })),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_)) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "wireguard: runtime stopped before UDP connect completed",
        )),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "wireguard: UDP connect timeout",
        )),
    }
}
