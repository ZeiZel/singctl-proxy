//! Hermetic TUN/VPN data-plane + lifecycle tests.
//!
//! No real TUN device, route, DNS setting or network capability is touched:
//! the fake device is an in-memory packet channel and the fake OS records
//! route/DNS transaction calls. The engine is linked so endpoint parsing and
//! route protection exercise the real production code paths.

#![cfg(feature = "engine")]

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use singctl::engine_bridge::{ConnectFuture, Connector, UdpRelay};
use singctl::failover::RouteState;
use singctl::firewall::Rule;
use singctl::logger::Logger;
use singctl::service::{Service, ServiceConfig};
use singctl::util::random_hex;
use singctl::vpn::{
    AppliedRoutes, CreatedTun, RoutePlan, TunDevice, TunProvider, VpnCleanupReport, VpnDeps,
    VpnDeviceConfig, VpnOs, VpnOsPreflight, VpnRoute, VpnSession, VpnStartParams,
};
use tokio::sync::mpsc;

const LINK: &str = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@198.51.100.1:443?type=tcp#TestVPN";
const DNS_UPSTREAM: &str = "203.0.113.53";

// ---------------------------------------------------------------------------
// Fake TUN device
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeTunHandle {
    name: String,
    in_tx: mpsc::UnboundedSender<Vec<u8>>,
    out_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>>,
}

impl FakeTunHandle {
    async fn inject(&self, packet: Vec<u8>) {
        self.in_tx.send(packet).expect("inject into fake TUN");
    }
    async fn recv(&self) -> Vec<u8> {
        tokio::time::timeout(Duration::from_secs(3), async {
            self.out_rx.lock().await.recv().await
        })
        .await
        .expect("VPN output packet timeout")
        .expect("fake TUN output closed")
    }
    async fn recv_timeout(&self, dur: Duration) -> Option<Vec<u8>> {
        tokio::time::timeout(dur, async { self.out_rx.lock().await.recv().await })
            .await
            .ok()
            .flatten()
    }
}

struct FakeTun {
    name: String,
    in_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    live: Arc<AtomicUsize>,
}

impl Drop for FakeTun {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TunDevice for FakeTun {
    fn read_packet(&self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + '_>> {
        Box::pin(async move {
            let mut rx = self.in_rx.lock().await;
            match rx.recv().await {
                Some(p) => Ok(p),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("fake TUN {} closed", self.name),
                )),
            }
        })
    }

    fn write_packet(
        &self,
        packet: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            self.out_tx
                .send(packet)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "fake TUN output closed"))
        })
    }
}

struct FakeTunProvider {
    inner: Mutex<ProviderState>,
    created: Arc<AtomicUsize>,
    live: Arc<AtomicUsize>,
}

struct ProviderState {
    handles: Vec<FakeTunHandle>,
    fail_next: Option<String>,
}

impl FakeTunProvider {
    fn new() -> Self {
        Self {
            inner: Mutex::new(ProviderState {
                handles: Vec::new(),
                fail_next: None,
            }),
            created: Arc::new(AtomicUsize::new(0)),
            live: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn fail_next(&self, msg: &str) {
        self.inner.lock().unwrap().fail_next = Some(msg.to_string());
    }
    fn handles(&self) -> Vec<FakeTunHandle> {
        self.inner.lock().unwrap().handles.clone()
    }
    fn last_handle(&self) -> FakeTunHandle {
        self.handles().last().cloned().expect("no fake TUN created")
    }
    fn created_count(&self) -> usize {
        self.created.load(Ordering::SeqCst)
    }
    fn live_count(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
}

impl TunProvider for FakeTunProvider {
    fn create(&self, config: &VpnDeviceConfig) -> Result<CreatedTun, String> {
        let mut st = self.inner.lock().unwrap();
        if let Some(msg) = st.fail_next.take() {
            return Err(msg);
        }
        let name = if config.blocking {
            "utun-block-9".to_string()
        } else {
            format!("utun-test-{}", self.created.load(Ordering::SeqCst))
        };
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let handle = FakeTunHandle {
            name: name.clone(),
            in_tx,
            out_rx: Arc::new(tokio::sync::Mutex::new(out_rx)),
        };
        st.handles.push(handle);
        self.created.fetch_add(1, Ordering::SeqCst);
        self.live.fetch_add(1, Ordering::SeqCst);
        let device: Arc<dyn TunDevice> = Arc::new(FakeTun {
            name: name.clone(),
            in_rx: tokio::sync::Mutex::new(in_rx),
            out_tx,
            live: self.live.clone(),
        });
        Ok(CreatedTun { name, device })
    }
}

// ---------------------------------------------------------------------------
// Fake OS route/DNS transaction
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OsState {
    physical_iface: String,
    gateway_v4: Option<IpAddr>,
    pending_restore: bool,
    restore_ok: bool,
    orphan_cleanup: Vec<String>,
    cleanup_called: usize,
    restore_calls: usize,
    apply_calls: usize,
    rollback_calls: usize,
    fail_apply: Option<String>,
    fail_rollback: Option<String>,
    cleanup_errors: Vec<String>,
    active_routes: HashMap<String, AppliedRoutes>,
    plans: Vec<RoutePlan>,
    rolled_back: Vec<(RoutePlan, AppliedRoutes)>,
    tunnel_present: HashMap<String, bool>,
    default_tunnel_present: bool,
}

struct FakeOs {
    state: Mutex<OsState>,
}

impl FakeOs {
    fn new() -> Self {
        Self {
            state: Mutex::new(OsState {
                physical_iface: "en0".into(),
                gateway_v4: Some("192.168.1.1".parse().unwrap()),
                restore_ok: true,
                default_tunnel_present: true,
                ..Default::default()
            }),
        }
    }
    fn set_fail_apply(&self, msg: Option<&str>) {
        self.state.lock().unwrap().fail_apply = msg.map(|s| s.to_string());
    }
    fn set_fail_rollback(&self, msg: Option<&str>) {
        self.state.lock().unwrap().fail_rollback = msg.map(|s| s.to_string());
    }
    fn set_pending_restore(&self, pending: bool, ok: bool) {
        let mut st = self.state.lock().unwrap();
        st.pending_restore = pending;
        st.restore_ok = ok;
    }
    fn set_tunnel_present(&self, name: &str, present: bool) {
        self.state
            .lock()
            .unwrap()
            .tunnel_present
            .insert(name.to_string(), present);
    }
    fn cleanup_errors(&self, errors: Vec<String>) {
        self.state.lock().unwrap().cleanup_errors = errors;
    }
    fn apply_calls(&self) -> usize {
        self.state.lock().unwrap().apply_calls
    }
    fn rollback_calls(&self) -> usize {
        self.state.lock().unwrap().rollback_calls
    }
    fn cleanup_called(&self) -> usize {
        self.state.lock().unwrap().cleanup_called
    }
    fn restore_calls(&self) -> usize {
        self.state.lock().unwrap().restore_calls
    }
    fn plans(&self) -> Vec<RoutePlan> {
        self.state.lock().unwrap().plans.clone()
    }
    fn active_routes(&self) -> HashMap<String, AppliedRoutes> {
        self.state.lock().unwrap().active_routes.clone()
    }
    fn rolled_back(&self) -> Vec<(RoutePlan, AppliedRoutes)> {
        self.state.lock().unwrap().rolled_back.clone()
    }
}

impl VpnOs for FakeOs {
    fn preflight(&self) -> Result<VpnOsPreflight, String> {
        let st = self.state.lock().unwrap();
        Ok(VpnOsPreflight {
            physical_iface: st.physical_iface.clone(),
            gateway_v4: st.gateway_v4,
            gateway_v6: None,
            pending_dns_restore: st.pending_restore,
            orphan_cleanup_commands: st
                .orphan_cleanup
                .iter()
                .map(|n| vec!["ifconfig".into(), n.clone(), "destroy".into()])
                .collect(),
        })
    }

    fn cleanup_orphans(&self) -> Result<Vec<String>, String> {
        let mut st = self.state.lock().unwrap();
        Ok(std::mem::take(&mut st.orphan_cleanup))
    }

    fn restore_pending_dns(&self) -> Result<bool, String> {
        let mut st = self.state.lock().unwrap();
        st.restore_calls += 1;
        if !st.restore_ok {
            st.pending_restore = false;
            return Ok(false);
        }
        st.pending_restore = false;
        Ok(true)
    }

    fn apply_route_transaction(&self, plan: &RoutePlan) -> Result<AppliedRoutes, String> {
        let mut st = self.state.lock().unwrap();
        st.apply_calls += 1;
        st.plans.push(plan.clone());
        if let Some(err) = st.fail_apply.clone() {
            return Err(err);
        }
        let mut added = Vec::new();
        for ip in &plan.bypass_ips {
            let r = VpnRoute::BypassIp(*ip);
            if !added.contains(&r) {
                added.push(r);
            }
        }
        added.push(VpnRoute::TunnelV4Low);
        added.push(VpnRoute::TunnelV4High);
        if plan.enable_ipv6 {
            added.push(VpnRoute::TunnelV6Low);
            added.push(VpnRoute::TunnelV6High);
        }
        let applied = AppliedRoutes {
            tun_name: plan.tun_name.clone(),
            added,
        };
        st.active_routes
            .insert(plan.tun_name.clone(), applied.clone());
        Ok(applied)
    }

    fn rollback_routes(&self, plan: &RoutePlan, applied: &AppliedRoutes) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        st.rollback_calls += 1;
        if let Some(err) = st.fail_rollback.clone() {
            return Err(err);
        }
        st.rolled_back.push((plan.clone(), applied.clone()));
        st.active_routes.remove(&applied.tun_name);
        Ok(())
    }

    fn shutdown_cleanup(&self) -> Result<VpnCleanupReport, String> {
        let mut st = self.state.lock().unwrap();
        st.cleanup_called += 1;
        Ok(VpnCleanupReport {
            restored_dns: false,
            destroyed_tuns: Vec::new(),
            errors: st.cleanup_errors.clone(),
        })
    }

    fn tunnel_present(&self, tun_name: &str) -> Result<bool, String> {
        let st = self.state.lock().unwrap();
        Ok(st
            .tunnel_present
            .get(tun_name)
            .copied()
            .unwrap_or(st.default_tunnel_present))
    }
}

// ---------------------------------------------------------------------------
// Fake connector / UDP relay
// ---------------------------------------------------------------------------

struct FakeUdpRelay {
    pending: std::collections::VecDeque<Vec<u8>>,
}

impl UdpRelay for FakeUdpRelay {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        let mut out = b"tunnel:".to_vec();
        out.extend_from_slice(data);
        self.pending.push_back(out);
        Box::pin(async { Ok(()) })
    }
    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        let item = self.pending.pop_front();
        Box::pin(async move {
            item.ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "fake relay empty"))
        })
    }
}

struct FakeConnector {
    udp_calls: Mutex<Vec<(String, String, u16)>>,
    tcp_calls: Mutex<Vec<(String, String, u16)>>,
}

impl FakeConnector {
    fn new() -> Self {
        Self {
            udp_calls: Mutex::new(Vec::new()),
            tcp_calls: Mutex::new(Vec::new()),
        }
    }
    fn udp_calls(&self) -> Vec<(String, String, u16)> {
        self.udp_calls.lock().unwrap().clone()
    }
}

impl Connector for FakeConnector {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture {
        self.tcp_calls.lock().unwrap().push((link, host, port));
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "fake TCP connector unused in this test",
            ))
        })
    }
    fn connect_udp(
        &self,
        link: String,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn UdpRelay>>> + Send>> {
        self.udp_calls.lock().unwrap().push((link, host, port));
        Box::pin(async {
            Ok(Box::new(FakeUdpRelay {
                pending: std::collections::VecDeque::new(),
            }) as Box<dyn UdpRelay>)
        })
    }
}

// ---------------------------------------------------------------------------
// Packet helpers
// ---------------------------------------------------------------------------

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn udp_ipv4_packet(
    src: Ipv4Addr,
    sport: u16,
    dst: Ipv4Addr,
    dport: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = (8 + payload.len()) as u16;
    let total_len = 20 + udp_len;
    let mut ip = vec![0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&total_len.to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    ip[12..16].copy_from_slice(&src.octets());
    ip[16..20].copy_from_slice(&dst.octets());
    let ip_sum = checksum(&ip);
    ip[10..12].copy_from_slice(&ip_sum.to_be_bytes());
    let mut udp = vec![0u8; 8];
    udp[0..2].copy_from_slice(&sport.to_be_bytes());
    udp[2..4].copy_from_slice(&dport.to_be_bytes());
    udp[4..6].copy_from_slice(&udp_len.to_be_bytes());
    let mut pseudo = Vec::new();
    pseudo.extend_from_slice(&src.octets());
    pseudo.extend_from_slice(&dst.octets());
    pseudo.push(0);
    pseudo.push(17);
    pseudo.extend_from_slice(&udp_len.to_be_bytes());
    pseudo.extend_from_slice(&udp);
    pseudo.extend_from_slice(payload);
    let udp_sum = checksum(&pseudo);
    udp[6..8].copy_from_slice(&(if udp_sum == 0 { 0xffff } else { udp_sum }).to_be_bytes());
    let mut out = ip;
    out.extend_from_slice(&udp);
    out.extend_from_slice(payload);
    out
}

fn parse_udp_ipv4(pkt: &[u8]) -> (Ipv4Addr, u16, Ipv4Addr, u16, Vec<u8>) {
    assert_eq!(pkt[0] >> 4, 4, "not IPv4 packet");
    let ihl = ((pkt[0] & 0x0f) as usize) * 4;
    assert_eq!(pkt[9], 17, "not UDP packet");
    let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
    let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
    let sport = u16::from_be_bytes([pkt[ihl], pkt[ihl + 1]]);
    let dport = u16::from_be_bytes([pkt[ihl + 2], pkt[ihl + 3]]);
    let len = u16::from_be_bytes([pkt[ihl + 4], pkt[ihl + 5]]) as usize;
    let payload = pkt[ihl + 8..ihl + len].to_vec();
    (src, sport, dst, dport, payload)
}

fn dns_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut q = Vec::new();
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    q.extend_from_slice(&0u16.to_be_bytes());
    q.extend_from_slice(&0u16.to_be_bytes());
    q.extend_from_slice(&0u16.to_be_bytes());
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    q
}

async fn wait_for<F: Fn() -> bool>(f: F, what: &str) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not reached: {what}");
}

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let base =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let p = base.join(format!(
            "sg-vpn-{}-{}-{}",
            label,
            std::process::id(),
            random_hex(3)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Data-plane tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vpn_udp_dns_and_udp_tunnel_transfer_route_transaction_and_teardown() {
    let os = Arc::new(FakeOs::new());
    let tun = Arc::new(FakeTunProvider::new());
    let conn = Arc::new(FakeConnector::new());
    let route = Arc::new(RouteState::new(conn.clone()));
    route.set_links(vec![LINK.to_string()]);
    let logger = Arc::new(Logger::new(None, false));
    let deps = VpnDeps {
        os: os.clone(),
        tun: tun.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let traffic = Arc::new(singctl::vpn::VpnTraffic::default());
    let mut params = VpnStartParams::new(route.clone(), logger.clone(), vec![LINK.to_string()]);
    params.mtu = 1500;
    let mut session = VpnSession::start(params, deps, traffic)
        .await
        .expect("VPN session starts with fake device/OS");
    let tun_name = session.tun_name.clone();
    let handle = tun.last_handle();

    // Route transaction: egress proxy endpoint bypass first, split routes via TUN.
    let plans = os.plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].tun_name, tun_name);
    assert_eq!(plans[0].physical_iface, "en0");
    assert_eq!(
        plans[0].bypass_ips,
        vec!["198.51.100.1".parse::<IpAddr>().unwrap()]
    );
    let applied = os.active_routes();
    let routes = &applied.get(&tun_name).unwrap().added;
    assert_eq!(
        routes[0],
        VpnRoute::BypassIp("198.51.100.1".parse().unwrap())
    );
    assert!(routes.contains(&VpnRoute::TunnelV4Low));
    assert!(routes.contains(&VpnRoute::TunnelV6High));

    // 1) DNS query to a local resolver IP is intercepted and forwarded through
    // the tunnel to the configured upstream DNS (not sent direct).
    let query = dns_query(0x1234, "example.test", 1);
    let qpkt = udp_ipv4_packet(
        Ipv4Addr::new(198, 18, 0, 1),
        40000,
        Ipv4Addr::new(192, 0, 2, 53),
        53,
        &query,
    );
    handle.inject(qpkt).await;
    let out = handle.recv().await;
    let (src, sport, dst, dport, payload) = parse_udp_ipv4(&out);
    assert_eq!(src, Ipv4Addr::new(192, 0, 2, 53));
    assert_eq!(sport, 53);
    assert_eq!(dst, Ipv4Addr::new(198, 18, 0, 1));
    assert_eq!(dport, 40000);
    assert_eq!(payload, [b"tunnel:".as_slice(), query.as_slice()].concat());
    let calls = conn.udp_calls();
    assert!(
        calls.contains(&(LINK.to_string(), DNS_UPSTREAM.to_string(), 53)),
        "DNS was not forwarded through tunnel upstream: {calls:?}"
    );
    assert!(
        !calls.iter().any(|(_, h, _)| h == "192.0.2.53"),
        "original local resolver must not be dialed directly: {calls:?}"
    );

    // 2) Non-DNS UDP exchange via tunnel preserves destination and payload.
    let payload_in = b"hello-udp";
    let upkt = udp_ipv4_packet(
        Ipv4Addr::new(198, 18, 0, 1),
        40001,
        Ipv4Addr::new(203, 0, 113, 10),
        5353,
        payload_in,
    );
    handle.inject(upkt).await;
    let out = handle.recv().await;
    let (src, sport, dst, dport, payload) = parse_udp_ipv4(&out);
    assert_eq!(src, Ipv4Addr::new(203, 0, 113, 10));
    assert_eq!(sport, 5353);
    assert_eq!(dst, Ipv4Addr::new(198, 18, 0, 1));
    assert_eq!(dport, 40001);
    assert_eq!(payload, b"tunnel:hello-udp");
    assert!(
        conn.udp_calls()
            .contains(&(LINK.to_string(), "203.0.113.10".to_string(), 5353))
    );

    // 3) Firewall CIDR block drops the datagram before any tunnel dial.
    route.set_firewall_rules(vec![Rule {
        id: "block-udp".into(),
        action: "block".into(),
        domain: String::new(),
        cidr: "203.0.113.66/32".into(),
        process: String::new(),
        extra: Default::default(),
    }]);
    let calls_before = conn.udp_calls().len();
    let blocked = udp_ipv4_packet(
        Ipv4Addr::new(198, 18, 0, 1),
        40002,
        Ipv4Addr::new(203, 0, 113, 66),
        53,
        b"blocked",
    );
    handle.inject(blocked).await;
    assert!(
        handle
            .recv_timeout(Duration::from_millis(250))
            .await
            .is_none(),
        "firewall-blocked UDP packet must produce no output"
    );
    assert_eq!(conn.udp_calls().len(), calls_before);
    route.set_firewall_rules(vec![]);

    // 4) Teardown rolls back only routes owned by this session, then drops TUN.
    session.stop().await.expect("clean VPN stop");
    assert!(session.is_stopped());
    assert_eq!(tun.live_count(), 0, "fake TUN device must be closed");
    assert!(os.active_routes().is_empty(), "routes must be rolled back");
    assert_eq!(os.rollback_calls(), 1);
    assert_eq!(os.cleanup_called(), 1);
    let rb = os.rolled_back();
    assert_eq!(rb.len(), 1);
    assert_eq!(rb[0].0.tun_name, tun_name);
    assert_eq!(rb[0].1.added, applied[&tun_name].added);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vpn_preflight_journal_and_fail_closed_route_failures() {
    // Pending DNS journal must be restored before any TUN creation.
    let os = Arc::new(FakeOs::new());
    os.set_pending_restore(true, true);
    {
        let mut st = os.state.lock().unwrap();
        st.orphan_cleanup = vec!["utun7".into()];
    }
    let tun = Arc::new(FakeTunProvider::new());
    let conn = Arc::new(FakeConnector::new());
    let route = Arc::new(RouteState::new(conn.clone()));
    route.set_links(vec![LINK.to_string()]);
    let logger = Arc::new(Logger::new(None, false));
    let deps = VpnDeps {
        os: os.clone(),
        tun: tun.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let params = VpnStartParams::new(route.clone(), logger.clone(), vec![LINK.to_string()]);
    let mut session = VpnSession::start(params.clone(), deps.clone(), Arc::new(Default::default()))
        .await
        .unwrap();
    assert_eq!(os.restore_calls(), 1);
    let _ = os.cleanup_called();
    session.stop().await.unwrap();
    assert_eq!(tun.live_count(), 0);

    // Pending DNS journal that cannot be restored fails closed before TUN create.
    let os2 = Arc::new(FakeOs::new());
    os2.set_pending_restore(true, false);
    let tun2 = Arc::new(FakeTunProvider::new());
    let deps2 = VpnDeps {
        os: os2.clone(),
        tun: tun2.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let err = VpnSession::start(params.clone(), deps2, Arc::new(Default::default()))
        .await
        .err()
        .expect("unrestorable DNS journal must fail closed");
    assert!(err.contains("pending DNS rollback journal"), "{err}");
    assert_eq!(tun2.created_count(), 0);
    assert_eq!(os2.apply_calls(), 0);

    // Route transaction failure is fail closed and leaves no live TUN/session.
    let os3 = Arc::new(FakeOs::new());
    os3.set_fail_apply(Some("route add denied"));
    let tun3 = Arc::new(FakeTunProvider::new());
    let deps3 = VpnDeps {
        os: os3.clone(),
        tun: tun3.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let err = VpnSession::start(params.clone(), deps3, Arc::new(Default::default()))
        .await
        .err()
        .expect("route failure must abort VPN start");
    assert!(err.contains("route add denied"), "{err}");
    assert_eq!(tun3.live_count(), 0);
    assert!(os3.active_routes().is_empty());
    assert_eq!(os3.cleanup_called(), 1);

    // TUN creation failure is explicit and never installs routes.
    let os4 = Arc::new(FakeOs::new());
    let tun4 = Arc::new(FakeTunProvider::new());
    tun4.fail_next("create TUN denied");
    let deps4 = VpnDeps {
        os: os4.clone(),
        tun: tun4.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let err = VpnSession::start(params.clone(), deps4, Arc::new(Default::default()))
        .await
        .err()
        .expect("TUN creation failure must fail closed");
    assert!(err.contains("create TUN denied"), "{err}");
    assert_eq!(os4.apply_calls(), 0);
    assert_eq!(tun4.created_count(), 0);

    // Rollback failure is reported and keeps ownership so a retry can succeed.
    let os5 = Arc::new(FakeOs::new());
    let tun5 = Arc::new(FakeTunProvider::new());
    let deps5 = VpnDeps {
        os: os5.clone(),
        tun: tun5.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let mut sess = VpnSession::start(params.clone(), deps5, Arc::new(Default::default()))
        .await
        .unwrap();
    os5.set_fail_rollback(Some("rollback denied"));
    let err = sess
        .stop()
        .await
        .expect_err("rollback failure must surface");
    assert!(err.contains("route rollback failed"), "{err}");
    assert!(!sess.is_stopped());
    assert_eq!(tun5.live_count(), 1);
    os5.set_fail_rollback(None);
    sess.stop().await.unwrap();
    assert!(sess.is_stopped());
    assert_eq!(tun5.live_count(), 0);
    assert!(os5.active_routes().is_empty());

    // Cleanup error after teardown is reported, not swallowed.
    let os6 = Arc::new(FakeOs::new());
    let tun6 = Arc::new(FakeTunProvider::new());
    let deps6 = VpnDeps {
        os: os6.clone(),
        tun: tun6.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let mut sess6 = VpnSession::start(params, deps6, Arc::new(Default::default()))
        .await
        .unwrap();
    os6.cleanup_errors(vec!["owned TUN cleanup failed".into()]);
    let err = sess6.stop().await.expect_err("cleanup error must surface");
    assert!(err.contains("owned TUN cleanup failed"), "{err}");
    assert!(sess6.is_stopped());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vpn_direct_firewall_allow_udp_loopback_and_no_direct_leak_without_links() {
    // Direct UDP is only reachable through an explicit firewall allow rule,
    // and binds the appropriate loopback/wildcard family (no 127.0.0.1 bind for
    // non-loopback targets; covered by unit tests too).
    let echo = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = echo.recv_from(&mut buf).await {
            let _ = echo.send_to(&buf[..n], from).await;
        }
    });
    let os = Arc::new(FakeOs::new());
    let tun = Arc::new(FakeTunProvider::new());
    let conn = Arc::new(FakeConnector::new());
    let route = Arc::new(RouteState::new(conn.clone()));
    route.set_links(vec![LINK.to_string()]);
    route.set_firewall_rules(vec![Rule {
        id: "allow-loop".into(),
        action: "allow".into(),
        domain: String::new(),
        cidr: "127.0.0.1/32".into(),
        process: String::new(),
        extra: Default::default(),
    }]);
    let logger = Arc::new(Logger::new(None, false));
    let deps = VpnDeps {
        os: os.clone(),
        tun: tun.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let params = VpnStartParams::new(route.clone(), logger.clone(), vec![LINK.to_string()]);
    let mut session = VpnSession::start(params, deps, Arc::new(Default::default()))
        .await
        .unwrap();
    let handle = tun.last_handle();
    let pkt = udp_ipv4_packet(
        Ipv4Addr::new(198, 18, 0, 1),
        41000,
        Ipv4Addr::LOCALHOST,
        echo_addr.port(),
        b"direct-udp",
    );
    handle.inject(pkt).await;
    let out = handle.recv().await;
    let (src, sport, dst, dport, payload) = parse_udp_ipv4(&out);
    assert_eq!(src, Ipv4Addr::LOCALHOST);
    assert_eq!(sport, echo_addr.port());
    assert_eq!(dst, Ipv4Addr::new(198, 18, 0, 1));
    assert_eq!(dport, 41000);
    assert_eq!(payload, b"direct-udp");
    assert!(
        conn.udp_calls().is_empty(),
        "explicit allow must bypass tunnel and not dial connector"
    );
    session.stop().await.unwrap();

    // No links -> traffic plane cannot tunnel and never falls back direct.
    let os2 = Arc::new(FakeOs::new());
    let tun2 = Arc::new(FakeTunProvider::new());
    let route2 = Arc::new(RouteState::new(conn.clone()));
    route2.set_firewall_rules(vec![]);
    let deps2 = VpnDeps {
        os: os2,
        tun: tun2.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let params2 = VpnStartParams::new(route2.clone(), logger, vec![LINK.to_string()]);
    let mut s2 = VpnSession::start(params2, deps2, Arc::new(Default::default()))
        .await
        .unwrap();
    let h2 = tun2.last_handle();
    // Simulate all links removed after start: UDP must fail closed with no
    // direct fallback and never dial the connector.
    let calls_before = conn.udp_calls().len();
    route2.set_links(vec![]);
    let blocked = udp_ipv4_packet(
        Ipv4Addr::new(198, 18, 0, 1),
        43000,
        Ipv4Addr::new(203, 0, 113, 77),
        5353,
        b"no-link-no-leak",
    );
    h2.inject(blocked).await;
    assert!(
        h2.recv_timeout(Duration::from_millis(250)).await.is_none(),
        "no-link VPN UDP must not emit or leak direct"
    );
    assert_eq!(conn.udp_calls().len(), calls_before);
    s2.stop().await.unwrap();
}

#[cfg(feature = "platform")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vpn_loss_monitor_fails_closed_and_blocks_on_macos_when_enabled() {
    let os = Arc::new(FakeOs::new());
    let tun = Arc::new(FakeTunProvider::new());
    let conn = Arc::new(FakeConnector::new());
    let route = Arc::new(RouteState::new(conn));
    route.set_links(vec![LINK.to_string()]);
    let logger = Arc::new(Logger::new(None, false));
    let deps = VpnDeps {
        os: os.clone(),
        tun: tun.clone(),
        dns_upstream: DNS_UPSTREAM.parse().unwrap(),
    };
    let mut params = VpnStartParams::new(route, logger, vec![LINK.to_string()]);
    params.fail_closed_grace_secs = 0.03;
    params.fail_closed_confirmations = 2;
    params.loss_poll_interval = Duration::from_millis(10);
    let enabled = cfg!(target_os = "macos");
    params.fail_closed_enabled = enabled;
    let mut session = VpnSession::start(params, deps, Arc::new(Default::default()))
        .await
        .unwrap();
    let main_name = session.tun_name.clone();
    // Simulate the main TUN disappearing from the OS while the process is alive.
    os.set_tunnel_present(&main_name, false);
    wait_for(
        || {
            let live = session.status();
            if enabled {
                live.protection_active && live.warning.contains("blocking TUN")
            } else {
                live.failure.is_some()
            }
        },
        "loss monitor decision",
    )
    .await;
    if enabled {
        assert!(session.status().protection_active);
        assert!(
            session
                .status()
                .warning
                .contains("best-effort emergency blocking TUN")
        );
        assert_eq!(tun.created_count(), 2, "blocking TUN must be created");
        let routes = os.active_routes();
        assert!(
            routes.keys().any(|k| k.contains("block-9")),
            "blocking routes must be installed: {routes:?}"
        );
        // Blocking TUN disappearing downgrades status honestly.
        os.set_tunnel_present("utun-block-9", false);
        wait_for(
            || {
                let live = session.status();
                !live.protection_active && live.warning.contains("NOT protected")
            },
            "blocking TUN loss warning",
        )
        .await;
    } else {
        let live = session.status();
        assert!(live.failure.is_some());
        assert!(!live.protection_active);
        assert!(!session.is_stopped());
    }
    let _ = session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_vpn_mode_lifecycle_routes_dns_reset_and_off() {
    let tmp = TempDir::new("svc");
    let dir = tmp.path().to_path_buf();
    let os = Arc::new(FakeOs::new());
    let tun = Arc::new(FakeTunProvider::new());
    let conn = Arc::new(FakeConnector::new());
    let os_for_factory = os.clone();
    let tun_for_factory = tun.clone();
    let provider: singctl::vpn::VpnDepsProvider = Arc::new(move |_dir| {
        Ok(VpnDeps {
            os: os_for_factory.clone(),
            tun: tun_for_factory.clone(),
            dns_upstream: DNS_UPSTREAM.parse().unwrap(),
        })
    });
    let cfg = ServiceConfig {
        config_dir: dir.clone(),
        initial_link: LINK.to_string(),
        no_save: true,
        socks_port: 0,
        no_clash_api: false,
        clash_api: "127.0.0.1:9090".into(),
        clash_api_explicit: false,
        clash_secret: None,
        urltest_url: String::new(),
        urltest_url_set: false,
        urltest_interval: String::new(),
        urltest_interval_set: false,
        urltest_tolerance: 0,
        urltest_tolerance_set: false,
        vpn_fail_closed: false,
        log_to_stdout: false,
    };
    let svc = Service::open_with_components(cfg, conn.clone(), provider).expect("service open");
    svc.set_mode("vpn").await.expect("VPN mode starts");
    assert_eq!(svc.mode_label(), "vpn");
    let st = svc.status();
    assert_eq!(st.mode, "vpn");
    assert_eq!(st.phys_iface, "en0");
    assert!(tun.created_count() == 1);
    let main_handle = tun.last_handle();
    let main_name = main_handle.name.clone();

    // Data plane is functional in Service VPN mode.
    let query = dns_query(0x4321, "service.test", 1);
    main_handle
        .inject(udp_ipv4_packet(
            Ipv4Addr::new(198, 18, 0, 1),
            42000,
            Ipv4Addr::new(192, 0, 2, 53),
            53,
            &query,
        ))
        .await;
    let out = main_handle.recv().await;
    let (_, _, _, _, payload) = parse_udp_ipv4(&out);
    assert_eq!(payload, [b"tunnel:".as_slice(), query.as_slice()].concat());
    assert!(
        conn.udp_calls()
            .iter()
            .any(|(_, h, p)| h == DNS_UPSTREAM && *p == 53)
    );

    // Network-change reset restarts the VPN with a fresh route transaction.
    let gen0 = svc.vpn.status().generation;
    let _ = svc.handle_network_change("interface-change-test");
    wait_for(
        || svc.vpn.status().generation > gen0 && svc.vpn.is_active(),
        "VPN restart generation",
    )
    .await;
    assert_eq!(tun.created_count(), 2);
    let plans = os.plans();
    assert_eq!(plans.len(), 2);
    assert_ne!(plans[0].tun_name, plans[1].tun_name);
    assert_eq!(os.rollback_calls(), 1);
    assert!(os.active_routes().contains_key(&plans[1].tun_name));

    // MODE off rolls back routes, drops the TUN and cleans up.
    svc.set_mode("off").await.expect("VPN off");
    assert_eq!(svc.mode_label(), "off");
    assert_eq!(tun.live_count(), 0);
    assert!(os.active_routes().is_empty());
    assert!(os.cleanup_called() >= 2);
    svc.shutdown().await;
    let _ = main_name;
}
