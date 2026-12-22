use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519;
use hickory_proto::op::{Message, MessageType, OpCode};
use hickory_proto::rr::{RData, Record, RecordType, rdata::A};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use singctl_engine::parse::parse_link;
use singctl_engine::{connect, connect_profile, connect_udp, connect_udp_profile};

const CLIENT_PRIVATE: [u8; 32] = [0x11; 32];
const SERVER1_PRIVATE: [u8; 32] = [0x22; 32];
const SERVER2_PRIVATE: [u8; 32] = [0x33; 32];
const PSK: [u8; 32] = [0x44; 32];

const CLIENT_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const CLIENT_MULTI_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
const SERVER_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const SERVER2_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);

fn b64(bytes: &[u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn public_key(private: &[u8; 32]) -> [u8; 32] {
    let secret = x25519::StaticSecret::from(*private);
    *x25519::PublicKey::from(&secret).as_bytes()
}

struct WgConfigSpec {
    address: String,
    mtu: u32,
    listen_port: i32,
    dns: Option<String>,
    peer_public: [u8; 32],
    psk: Option<[u8; 32]>,
    endpoint_host: String,
    endpoint_port: u16,
    allowed_ips: Option<String>,
    keepalive: i32,
}

fn render_wg_config(spec: &WgConfigSpec) -> String {
    let mut out = String::new();
    out.push_str("[Interface]\n");
    out.push_str(&format!("PrivateKey = {}\n", b64(&CLIENT_PRIVATE)));
    out.push_str(&format!("Address = {}\n", spec.address));
    out.push_str(&format!("MTU = {}\n", spec.mtu));
    out.push_str(&format!("ListenPort = {}\n", spec.listen_port));
    if let Some(dns) = &spec.dns {
        out.push_str(&format!("DNS = {dns}\n"));
    }
    out.push_str("[Peer]\n");
    out.push_str(&format!("PublicKey = {}\n", b64(&spec.peer_public)));
    if let Some(psk) = &spec.psk {
        out.push_str(&format!("PresharedKey = {}\n", b64(psk)));
    }
    out.push_str(&format!(
        "Endpoint = {}:{}\n",
        spec.endpoint_host, spec.endpoint_port
    ));
    if let Some(allowed) = &spec.allowed_ips {
        out.push_str(&format!("AllowedIPs = {allowed}\n"));
    }
    out.push_str(&format!("PersistentKeepalive = {}\n", spec.keepalive));
    out
}

fn expect_err<T>(res: std::io::Result<T>, what: &str) -> std::io::Error {
    match res {
        Ok(_) => panic!("expected error: {what}"),
        Err(e) => e,
    }
}

fn base_spec(port: u16, peer_public: [u8; 32]) -> WgConfigSpec {
    WgConfigSpec {
        address: format!("{CLIENT_IP}/24"),
        mtu: 1420,
        listen_port: 0,
        dns: None,
        peer_public,
        psk: Some(PSK),
        endpoint_host: "127.0.0.1".to_string(),
        endpoint_port: port,
        allowed_ips: Some("0.0.0.0/0".to_string()),
        keepalive: 0,
    }
}

// ---------------------------------------------------------------------------
// Test-side synthetic WireGuard peer (boringtun + smoltcp), loopback only.
// ---------------------------------------------------------------------------

struct PeerDevice {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    mtu: usize,
}

impl PeerDevice {
    fn new(mtu: usize) -> Self {
        Self {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            mtu,
        }
    }
}

struct PeerRxToken(Vec<u8>);

struct PeerTxToken<'a> {
    queue: &'a mut VecDeque<Vec<u8>>,
}

impl RxToken for PeerRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

impl TxToken for PeerTxToken<'_> {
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

impl Device for PeerDevice {
    type RxToken<'a> = PeerRxToken;
    type TxToken<'a> = PeerTxToken<'a>;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let data = self.rx.pop_front()?;
        Some((
            PeerRxToken(data),
            PeerTxToken {
                queue: &mut self.tx,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(PeerTxToken {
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

fn smol_v4_cidr(ip: Ipv4Addr, prefix: u8) -> IpCidr {
    let o = ip.octets();
    IpCidr::Ipv4(Ipv4Cidr::new(
        Ipv4Address::new(o[0], o[1], o[2], o[3]),
        prefix,
    ))
}

fn add_tcp_listener(sockets: &mut SocketSet<'static>, port: u16) -> SocketHandle {
    let mut socket = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
        tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
    );
    socket.listen(port).expect("listen tcp port");
    sockets.add(socket)
}

fn make_udp_socket(sockets: &mut SocketSet<'static>, port: u16, buf_size: usize) -> SocketHandle {
    let rx_meta = vec![udp::PacketMetadata::EMPTY; 32];
    let tx_meta = vec![udp::PacketMetadata::EMPTY; 32];
    let mut socket = udp::Socket::new(
        udp::PacketBuffer::new(rx_meta, vec![0u8; buf_size]),
        udp::PacketBuffer::new(tx_meta, vec![0u8; buf_size]),
    );
    socket.bind(port).expect("bind udp port");
    sockets.add(socket)
}

fn dns_response(query_bytes: &[u8], answer_ip: Ipv4Addr) -> Option<Vec<u8>> {
    let query = Message::from_vec(query_bytes).ok()?;
    if query.metadata.message_type != MessageType::Query {
        return None;
    }
    let q = query.queries.first()?.clone();
    let mut response = Message::response(query.metadata.id, OpCode::Query);
    response.metadata.recursion_desired = query.metadata.recursion_desired;
    response.metadata.recursion_available = true;
    response.add_query(q.clone());
    if q.query_type() == RecordType::A {
        response.add_answer(Record::from_rdata(
            q.name().clone(),
            60,
            RData::A(A(answer_ip)),
        ));
    }
    response.to_vec().ok()
}

struct ServerState {
    tunn: Tunn,
    iface: Interface,
    device: PeerDevice,
    sockets: SocketSet<'static>,
    tcp_listeners: Vec<(u16, Option<SocketHandle>)>,
    udp_echo: SocketHandle,
    udp_dns: SocketHandle,
    send_sock: Arc<UdpSocket>,
    server_ip: Ipv4Addr,
    client_ip: Ipv4Addr,
    max_inner: Arc<AtomicUsize>,
}

impl ServerState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        server_private: [u8; 32],
        client_public: [u8; 32],
        psk: Option<[u8; 32]>,
        server_ip: Ipv4Addr,
        client_ip: Ipv4Addr,
        mtu: usize,
        send_sock: Arc<UdpSocket>,
        max_inner: Arc<AtomicUsize>,
    ) -> Self {
        let secret = x25519::StaticSecret::from(server_private);
        let peer_pub = x25519::PublicKey::from(client_public);
        let tunn = Tunn::new(secret, peer_pub, psk, None, 1, None);

        let mut device = PeerDevice::new(mtu);
        let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ip);
        iface_cfg.random_seed = 0x5eed_1234;
        let mut iface = Interface::new(iface_cfg, &mut device, SmolInstant::from_millis(0));
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(smol_v4_cidr(server_ip, 24))
                .expect("server address capacity");
        });
        let gw = server_ip.octets();
        iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(gw[0], gw[1], gw[2], gw[3]))
            .expect("server route");
        let mut sockets = SocketSet::new(Vec::new());
        let tcp_listeners = vec![
            (8080, Some(add_tcp_listener(&mut sockets, 8080))),
            (8081, Some(add_tcp_listener(&mut sockets, 8081))),
        ];
        let udp_echo = make_udp_socket(&mut sockets, 5353, 64 * 1024);
        let udp_dns = make_udp_socket(&mut sockets, 53, 4096);
        Self {
            tunn,
            iface,
            device,
            sockets,
            tcp_listeners,
            udp_echo,
            udp_dns,
            send_sock,
            server_ip,
            client_ip,
            max_inner,
        }
    }

    async fn handle_udp(
        &mut self,
        data: Vec<u8>,
        src: SocketAddr,
        last_client: &mut Option<SocketAddr>,
    ) {
        *last_client = Some(src);
        let mut dst = vec![0u8; 65536];
        let mut flush = false;
        match self.tunn.decapsulate(Some(src.ip()), &data, &mut dst) {
            TunnResult::Done | TunnResult::Err(_) => {}
            TunnResult::WriteToNetwork(packet) => {
                let pkt = packet.to_vec();
                let _ = self.send_sock.send_to(&pkt, src).await;
                flush = true;
            }
            TunnResult::WriteToTunnelV4(packet, addr) => {
                let pkt = packet.to_vec();
                if addr == self.client_ip {
                    self.max_inner.fetch_max(pkt.len(), Ordering::Relaxed);
                    self.device.rx.push_back(pkt);
                }
            }
            TunnResult::WriteToTunnelV6(packet, _addr) => {
                let pkt = packet.to_vec();
                self.device.rx.push_back(pkt);
            }
        }
        if flush {
            let mut out = vec![0u8; 65536];
            for _ in 0..256 {
                match self.tunn.decapsulate(None, &[], &mut out) {
                    TunnResult::WriteToNetwork(packet) => {
                        let pkt = packet.to_vec();
                        if self.send_sock.send_to(&pkt, src).await.is_err() {
                            break;
                        }
                    }
                    TunnResult::WriteToTunnelV4(packet, addr) => {
                        let pkt = packet.to_vec();
                        if addr == self.client_ip {
                            self.max_inner.fetch_max(pkt.len(), Ordering::Relaxed);
                            self.device.rx.push_back(pkt);
                        }
                    }
                    TunnResult::WriteToTunnelV6(packet, _addr) => {
                        let pkt = packet.to_vec();
                        self.device.rx.push_back(pkt);
                    }
                    TunnResult::Done | TunnResult::Err(_) => break,
                }
            }
        }
    }

    async fn poll(&mut self, start: Instant, last_client: Option<SocketAddr>) {
        // TCP echo: drain incoming data and echo while buffer space is available.
        {
            let sockets = &mut self.sockets;
            for (port, slot) in self.tcp_listeners.iter_mut() {
                let mut recreate = false;
                if let Some(handle) = *slot {
                    let socket = sockets.get_mut::<tcp::Socket>(handle);
                    let state = socket.state();
                    if matches!(
                        state,
                        tcp::State::Established
                            | tcp::State::FinWait1
                            | tcp::State::FinWait2
                            | tcp::State::CloseWait
                    ) {
                        while socket.can_recv() && socket.can_send() {
                            let mut buf = [0u8; 8192];
                            match socket.recv_slice(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    if socket.send_slice(&buf[..n]).is_err() {
                                        break;
                                    }
                                }
                                Err(tcp::RecvError::Finished) => break,
                                Err(tcp::RecvError::InvalidState) => break,
                            }
                        }
                        if socket.state() == tcp::State::CloseWait && !socket.can_recv() {
                            socket.close();
                            recreate = true;
                        }
                    } else if matches!(
                        state,
                        tcp::State::Closed | tcp::State::TimeWait | tcp::State::LastAck
                    ) {
                        recreate = true;
                    }
                }
                if recreate {
                    if let Some(handle) = slot.take() {
                        sockets.remove(handle);
                    }
                    *slot = Some(add_tcp_listener(sockets, *port));
                } else if slot.is_none() {
                    *slot = Some(add_tcp_listener(sockets, *port));
                }
            }
        }

        // UDP echo (port 5353).
        {
            let socket = self.sockets.get_mut::<udp::Socket>(self.udp_echo);
            while socket.can_recv() {
                let mut buf = [0u8; 65535];
                match socket.recv_slice(&mut buf) {
                    Ok((n, meta)) => {
                        let _ = socket.send_slice(&buf[..n], meta);
                    }
                    Err(_) => break,
                }
            }
        }

        // DNS responder (port 53), answers A queries with the server's inner IP.
        {
            let answer_ip = self.server_ip;
            let socket = self.sockets.get_mut::<udp::Socket>(self.udp_dns);
            while socket.can_recv() {
                let mut buf = [0u8; 2048];
                match socket.recv_slice(&mut buf) {
                    Ok((n, meta)) => {
                        if let Some(resp) = dns_response(&buf[..n], answer_ip) {
                            let _ = socket.send_slice(&resp, meta);
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        let tx_packets: Vec<Vec<u8>> = self.device.tx.drain(..).collect();
        for pkt in tx_packets {
            if Tunn::dst_address(&pkt) != Some(IpAddr::V4(self.client_ip)) {
                continue;
            }
            let Some(addr) = last_client else { continue };
            let mut out = vec![0u8; 65536];
            if let TunnResult::WriteToNetwork(packet) = self.tunn.encapsulate(&pkt, &mut out) {
                let wire = packet.to_vec();
                let _ = self.send_sock.send_to(&wire, addr).await;
            }
        }
    }

    async fn update_timers(&mut self, last_client: Option<SocketAddr>) {
        let Some(addr) = last_client else { return };
        let mut buf = vec![0u8; 2048];
        if let TunnResult::WriteToNetwork(packet) = self.tunn.update_timers(&mut buf) {
            let wire = packet.to_vec();
            let _ = self.send_sock.send_to(&wire, addr).await;
        }
    }
}

struct PeerHandle {
    main_port: u16,
    roam_port: Option<u16>,
    udp_rx: Arc<AtomicUsize>,
    last_client_port: Arc<AtomicU16>,
    max_inner_packet: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for PeerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_peer(
    server_private: [u8; 32],
    client_public: [u8; 32],
    psk: Option<[u8; 32]>,
    server_ip: Ipv4Addr,
    client_ip: Ipv4Addr,
    mtu: usize,
    roam: bool,
) -> PeerHandle {
    let main_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let main_port = main_sock.local_addr().unwrap().port();
    let (tx, mut rx) = mpsc::unbounded_channel::<(Vec<u8>, SocketAddr)>();
    let (send_sock, roam_port) = if roam {
        let roam_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let roam_port = roam_sock.local_addr().unwrap().port();
        let tx_main = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            if let Ok((n, src)) = main_sock.recv_from(&mut buf).await {
                let _ = tx_main.send((buf[..n].to_vec(), src));
            }
            // Dropping `main_sock` here closes the configured endpoint so any
            // later packet must use the roamed source port.
        });
        let reader_sock = roam_sock.clone();
        let tx_roam = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, src)) = reader_sock.recv_from(&mut buf).await {
                if tx_roam.send((buf[..n].to_vec(), src)).is_err() {
                    break;
                }
            }
        });
        (roam_sock, Some(roam_port))
    } else {
        let reader_sock = main_sock.clone();
        let tx_main = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, src)) = reader_sock.recv_from(&mut buf).await {
                if tx_main.send((buf[..n].to_vec(), src)).is_err() {
                    break;
                }
            }
        });
        (main_sock, None)
    };
    drop(tx);

    let udp_rx = Arc::new(AtomicUsize::new(0));
    let last_client_port = Arc::new(AtomicU16::new(0));
    let max_inner_packet = Arc::new(AtomicUsize::new(0));
    let udp_rx_task = udp_rx.clone();
    let last_port_task = last_client_port.clone();
    let max_inner_task = max_inner_packet.clone();

    let task = tokio::spawn(async move {
        let mut server = ServerState::new(
            server_private,
            client_public,
            psk,
            server_ip,
            client_ip,
            mtu,
            send_sock,
            max_inner_task,
        );
        let start = Instant::now();
        let mut last_client: Option<SocketAddr> = None;
        let mut ticker = tokio::time::interval(Duration::from_millis(2));
        let mut last_timers = Instant::now();
        loop {
            tokio::select! {
                ev = rx.recv() => {
                    let Some((data, src)) = ev else { break };
                    let mut events = vec![(data, src)];
                    while let Ok(ev) = rx.try_recv() {
                        events.push(ev);
                    }
                    for (data, src) in events {
                        udp_rx_task.fetch_add(1, Ordering::Relaxed);
                        last_port_task.store(src.port(), Ordering::Relaxed);
                        server.handle_udp(data, src, &mut last_client).await;
                    }
                }
                _ = ticker.tick() => {}
            }
            server.poll(start, last_client).await;
            if last_timers.elapsed() >= Duration::from_millis(100) {
                last_timers = Instant::now();
                server.update_timers(last_client).await;
            }
        }
    });

    PeerHandle {
        main_port,
        roam_port,
        udp_rx,
        last_client_port,
        max_inner_packet,
        task,
    }
}

async fn free_udp_port() -> u16 {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    sock.local_addr().unwrap().port()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wireguard_tcp_udp_dns_interop_with_synthetic_peer() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let client_public = public_key(&CLIENT_PRIVATE);
        let server_public = public_key(&SERVER1_PRIVATE);
        let peer = start_peer(
            SERVER1_PRIVATE,
            client_public,
            Some(PSK),
            SERVER_IP,
            CLIENT_IP,
            1200,
            false,
        )
        .await;

        let mut spec = base_spec(peer.main_port, server_public);
        spec.mtu = 1200;
        spec.dns = Some(SERVER_IP.to_string());
        let cfg = render_wg_config(&spec);
        let profile = parse_link(&cfg).unwrap();

        // Direct inner TCP connection (IPv4 literal destination).
        let mut stream = connect_profile(&profile, &SERVER_IP.to_string(), 8080)
            .await
            .unwrap();
        stream.write_all(b"hello-wireguard").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = vec![0u8; b"hello-wireguard".len()];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(got, b"hello-wireguard");

        // Larger payload exercises smoltcp segmentation under the configured MTU.
        let payload: Vec<u8> = (0..30_000).map(|i| (i % 251) as u8).collect();
        stream.write_all(&payload).await.unwrap();
        stream.flush().await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        stream.shutdown().await.unwrap();
        drop(stream);

        // Direct inner UDP connection.
        let mut dgram = connect_udp_profile(&profile, &SERVER_IP.to_string(), 5353)
            .await
            .unwrap();
        dgram.send(b"wireguard-udp").await.unwrap();
        assert_eq!(dgram.recv().await.unwrap(), b"wireguard-udp");
        dgram.send(b"second-datagram").await.unwrap();
        assert_eq!(dgram.recv().await.unwrap(), b"second-datagram");
        drop(dgram);

        // Hostname resolution via the profile DNS server, carried inside the tunnel.
        let mut dns_stream = connect_profile(&profile, "echo.test", 8081).await.unwrap();
        dns_stream.write_all(b"dns-tcp").await.unwrap();
        dns_stream.flush().await.unwrap();
        let mut got = [0u8; 7];
        dns_stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"dns-tcp");
        drop(dns_stream);

        let mut dns_dgram = connect_udp_profile(&profile, "echo.test", 5353)
            .await
            .unwrap();
        dns_dgram.send(b"dns-udp").await.unwrap();
        assert_eq!(dns_dgram.recv().await.unwrap(), b"dns-udp");

        let max_inner = peer.max_inner_packet.load(Ordering::Relaxed);
        assert!(max_inner > 0, "peer should have received inner packets");
        assert!(
            max_inner <= 1200,
            "inner IP packet {max_inner} exceeded configured MTU 1200"
        );
        assert!(peer.udp_rx.load(Ordering::Relaxed) > 0);
    })
    .await
    .expect("wireguard interop timed out");
}

#[tokio::test]
async fn wireguard_allowed_ips_and_dns_fail_closed() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let client_public = public_key(&CLIENT_PRIVATE);
        let server_public = public_key(&SERVER1_PRIVATE);
        let peer = start_peer(
            SERVER1_PRIVATE,
            client_public,
            Some(PSK),
            SERVER_IP,
            CLIENT_IP,
            1420,
            false,
        )
        .await;

        let mut spec = base_spec(peer.main_port, server_public);
        spec.allowed_ips = Some(format!("{SERVER_IP}/32"));

        let cfg = render_wg_config(&spec);
        let err = expect_err(connect(&cfg, "10.0.0.99", 8080).await, "allowed-ip tcp");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("AllowedIPs"), "{err}");

        let err = expect_err(connect_udp(&cfg, "10.0.0.99", 5353).await, "allowed-ip udp");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("AllowedIPs"), "{err}");

        // No DNS configured: hostname resolution must fail, never leak to system DNS.
        let err = expect_err(connect(&cfg, "echo.test", 8080).await, "missing dns");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains("DNS"), "{err}");

        // DNS server outside AllowedIPs is rejected before querying.
        spec.dns = Some("10.0.0.53".to_string());
        let cfg_bad_dns = render_wg_config(&spec);
        let err = expect_err(
            connect(&cfg_bad_dns, "echo.test", 8080).await,
            "dns not allowed",
        );
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("AllowedIPs"), "{err}");

        // An allowed direct destination still works through the tunnel.
        spec.dns = None;
        let cfg_ok = render_wg_config(&spec);
        let mut stream = connect(&cfg_ok, &SERVER_IP.to_string(), 8080)
            .await
            .unwrap();
        stream.write_all(b"allowed").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = [0u8; 7];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"allowed");
    })
    .await
    .expect("wireguard allowed-ips test timed out");
}

#[tokio::test]
async fn wireguard_profile_fields_listen_port_keepalive_default_allowed_ips() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let client_public = public_key(&CLIENT_PRIVATE);
        let server_public = public_key(&SERVER1_PRIVATE);
        let peer = start_peer(
            SERVER1_PRIVATE,
            client_public,
            Some(PSK),
            SERVER_IP,
            CLIENT_IP,
            1200,
            false,
        )
        .await;

        let listen_port = free_udp_port().await as i32;
        let mut spec = base_spec(peer.main_port, server_public);
        spec.mtu = 1200;
        spec.listen_port = listen_port;
        spec.allowed_ips = None; // omitted AllowedIPs defaults to full tunnel
        spec.keepalive = 1;
        spec.endpoint_host = "localhost".to_string(); // endpoint DNS bootstrap
        let cfg = render_wg_config(&spec);
        let profile = parse_link(&cfg).unwrap();

        let mut stream = connect_profile(&profile, &SERVER_IP.to_string(), 8080)
            .await
            .unwrap();
        stream.write_all(b"fields").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = [0u8; 6];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"fields");

        assert_eq!(
            peer.last_client_port.load(Ordering::Relaxed),
            listen_port as u16,
            "peer should see the configured ListenPort as the UDP source port"
        );
        // Let the echo ACK flush, then wait for the periodic persistent keepalive.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = peer.udp_rx.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut saw_keepalive = false;
        while Instant::now() < deadline {
            if peer.udp_rx.load(Ordering::Relaxed) > before {
                saw_keepalive = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_keepalive, "no persistent keepalive observed from peer");
    })
    .await
    .expect("wireguard fields test timed out");
}

#[tokio::test]
async fn wireguard_multiple_peers_longest_prefix_endpoint_and_reset() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let client_public = public_key(&CLIENT_PRIVATE);
        let server1_public = public_key(&SERVER1_PRIVATE);
        let server2_public = public_key(&SERVER2_PRIVATE);
        let peer1 = start_peer(
            SERVER1_PRIVATE,
            client_public,
            None,
            SERVER_IP,
            CLIENT_MULTI_IP,
            1420,
            false,
        )
        .await;
        let peer2 = start_peer(
            SERVER2_PRIVATE,
            client_public,
            None,
            SERVER2_IP,
            CLIENT_MULTI_IP,
            1420,
            false,
        )
        .await;
        // Same server identity as peer1 on a different UDP endpoint (profile change).
        let peer1_changed = start_peer(
            SERVER1_PRIVATE,
            client_public,
            None,
            SERVER_IP,
            CLIENT_MULTI_IP,
            1420,
            false,
        )
        .await;

        let base_peer = |public: [u8; 32], port: u16, allowed: Option<String>| WgConfigSpec {
            address: format!("{CLIENT_MULTI_IP}/24"),
            mtu: 1420,
            listen_port: 0,
            dns: None,
            peer_public: public,
            psk: None,
            endpoint_host: "127.0.0.1".to_string(),
            endpoint_port: port,
            allowed_ips: allowed,
            keepalive: 0,
        };
        let first = render_wg_config(&base_peer(
            server1_public,
            peer1.main_port,
            Some(format!("{SERVER_IP}/24")),
        ));
        let peer2_block = format!(
            "\n[Peer]\nPublicKey = {}\nEndpoint = 127.0.0.1:{}\nAllowedIPs = {}/32\n",
            b64(&server2_public),
            peer2.main_port,
            SERVER2_IP
        );
        let multi_cfg = format!("{}\n{}", first.trim_end(), peer2_block);
        let multi_profile = parse_link(&multi_cfg).unwrap();

        // Longest-prefix routing: 10.0.0.2/32 -> peer2, 10.0.0.1 -> peer1.
        let mut s2 = connect_profile(&multi_profile, &SERVER2_IP.to_string(), 8080)
            .await
            .unwrap();
        s2.write_all(b"peer2").await.unwrap();
        s2.flush().await.unwrap();
        let mut got = [0u8; 5];
        s2.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"peer2");
        drop(s2);

        let mut s1 = connect_profile(&multi_profile, &SERVER_IP.to_string(), 8080)
            .await
            .unwrap();
        s1.write_all(b"peer1").await.unwrap();
        s1.flush().await.unwrap();
        let mut got = [0u8; 5];
        s1.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"peer1");
        drop(s1);

        // Profile endpoint change: same key/address, new Endpoint -> new runtime.
        let changed = render_wg_config(&base_peer(
            server1_public,
            peer1_changed.main_port,
            Some(format!("{SERVER_IP}/24")),
        ));
        assert!(peer1_changed.udp_rx.load(Ordering::Relaxed) == 0);
        let mut sc = connect(&changed, &SERVER_IP.to_string(), 8080)
            .await
            .unwrap();
        sc.write_all(b"changed").await.unwrap();
        sc.flush().await.unwrap();
        let mut got = [0u8; 7];
        sc.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"changed");
        drop(sc);
        assert!(
            peer1_changed.udp_rx.load(Ordering::Relaxed) > 0,
            "endpoint change did not reach the new peer endpoint"
        );
        // Let the old runtime process the graceful close before the reset kills it.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Network-change reset clears cached runtimes; reconnecting builds a new one.
        singctl_engine::network::notify_network_change(
            singctl_engine::network::NetworkEvent::InterfaceChanged("wg-test".to_string()),
        );
        let before_reset = peer1_changed.udp_rx.load(Ordering::Relaxed);
        let mut sr = connect(&changed, &SERVER_IP.to_string(), 8080)
            .await
            .unwrap();
        sr.write_all(b"reset").await.unwrap();
        sr.flush().await.unwrap();
        let mut got = [0u8; 5];
        sr.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"reset");
        assert!(
            peer1_changed.udp_rx.load(Ordering::Relaxed) > before_reset,
            "post-reset connection should re-handshake through a fresh runtime"
        );
    })
    .await
    .expect("wireguard multi-peer/reset test timed out");
}

#[tokio::test]
async fn wireguard_endpoint_roaming_uses_authenticated_source() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let client_public = public_key(&CLIENT_PRIVATE);
        let server_public = public_key(&SERVER1_PRIVATE);
        let peer = start_peer(
            SERVER1_PRIVATE,
            client_public,
            Some(PSK),
            SERVER_IP,
            CLIENT_IP,
            1420,
            true,
        )
        .await;
        assert_ne!(Some(peer.main_port), peer.roam_port);
        assert_ne!(peer.main_port, peer.roam_port.unwrap());

        let spec = base_spec(peer.main_port, server_public);
        let cfg = render_wg_config(&spec);
        let mut stream = connect(&cfg, &SERVER_IP.to_string(), 8080).await.unwrap();
        stream.write_all(b"roamed").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = [0u8; 6];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"roamed");
    })
    .await
    .expect("wireguard endpoint roaming test timed out");
}

#[tokio::test]
async fn wireguard_profile_validation_errors() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let peer = start_peer(
            SERVER1_PRIVATE,
            public_key(&CLIENT_PRIVATE),
            Some(PSK),
            SERVER_IP,
            CLIENT_IP,
            1420,
            false,
        )
        .await;
        let server_public = public_key(&SERVER1_PRIVATE);
        let base = base_spec(peer.main_port, server_public);

        let assert_invalid = |cfg: &str, needle: &str| {
            let profile = parse_link(cfg).expect("parse should succeed");
            let cfg_owned = cfg.to_string();
            let needle = needle.to_string();
            async move {
                let err = expect_err(
                    connect_profile(&profile, "10.0.0.1", 80).await,
                    "invalid profile",
                );
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
                assert!(
                    err.to_string().contains(&needle),
                    "error {err:?} should contain {needle:?} for config {cfg_owned}"
                );
            }
        };

        let mut bad_mtu = base_spec(peer.main_port, server_public);
        bad_mtu.mtu = 100;
        assert_invalid(&render_wg_config(&bad_mtu), "MTU").await;

        let mut bad_addr = base_spec(peer.main_port, server_public);
        bad_addr.address = "10.0.0.2".to_string();
        assert_invalid(&render_wg_config(&bad_addr), "Address").await;

        let mut bad_allowed = base_spec(peer.main_port, server_public);
        bad_allowed.allowed_ips = Some("10.0.0.0/99".to_string());
        assert_invalid(&render_wg_config(&bad_allowed), "AllowedIPs").await;

        let mut bad_dns = base_spec(peer.main_port, server_public);
        bad_dns.dns = Some("bad::addr".to_string());
        assert_invalid(&render_wg_config(&bad_dns), "DNS").await;

        let mut bad_port = base_spec(peer.main_port, server_public);
        bad_port.endpoint_port = 0;
        assert_invalid(&render_wg_config(&bad_port), "Endpoint").await;

        let mut bad_listen = base_spec(peer.main_port, server_public);
        bad_listen.listen_port = 70_000;
        assert_invalid(&render_wg_config(&bad_listen), "ListenPort").await;

        let mut bad_keepalive = base_spec(peer.main_port, server_public);
        bad_keepalive.keepalive = 70_000;
        assert_invalid(&render_wg_config(&bad_keepalive), "PersistentKeepalive").await;

        let bad_key_cfg = render_wg_config(&base).replace(
            &format!("PrivateKey = {}", b64(&CLIENT_PRIVATE)),
            "PrivateKey = not-base64-key",
        );
        assert_invalid(&bad_key_cfg, "PrivateKey").await;
    })
    .await
    .expect("wireguard validation test timed out");
}
