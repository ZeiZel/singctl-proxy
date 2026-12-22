//! Native TUN/VPN data plane, route transaction and lifecycle.
//!
//! The data plane is entirely in-process: `tun-rs` provides the OS TUN device
//! (production only), `netstack-smoltcp` terminates TCP/UDP/ICMP from the
//! virtual interface, and every connection is sent through the same
//! `RouteState`/engine connector used by proxy mode (fail closed: no direct
//! fallback except explicit firewall `allow` rules). OS route/DNS operations
//! are hidden behind [`VpnOs`] so tests inject a deterministic fake and never
//! touch real network settings or create real TUN devices.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};

use crate::engine_bridge::UdpRelay;
use crate::failover::RouteState;
use crate::firewall::{self, Decision};
use crate::logger::Logger;

pub const TUN_IPV4: &str = "198.18.0.1";
pub const TUN_IPV6: &str = "fdfe:dcba:9876::1";
pub const DEFAULT_MTU: u16 = 1500;
pub const DEFAULT_DNS_UPSTREAM: &str = "1.1.1.1";
pub const FAIL_CLOSED_GRACE_SECS: f64 = 3.0;
pub const FAIL_CLOSED_CONFIRMATIONS: usize = 2;
pub const VPN_UNAVAILABLE_PREFIX: &str = "VPN (TUN) mode is not available";

// ---------------------------------------------------------------------------
// Injected device / OS seams
// ---------------------------------------------------------------------------

/// Packet-oriented TUN device. Production uses `tun-rs`; tests use an
/// in-memory loopback channel.
pub trait TunDevice: Send + Sync {
    fn read_packet(&self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + '_>>;
    fn write_packet(
        &self,
        packet: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>;
}

#[derive(Clone)]
pub struct CreatedTun {
    pub name: String,
    pub device: Arc<dyn TunDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnDeviceConfig {
    pub mtu: u16,
    pub ipv4: String,
    pub ipv6: String,
    /// A blocking TUN is used only by macOS best-effort fail-closed recovery
    /// after confirmed VPN loss; it discards every packet.
    pub blocking: bool,
}

impl Default for VpnDeviceConfig {
    fn default() -> Self {
        Self {
            mtu: DEFAULT_MTU,
            ipv4: TUN_IPV4.to_string(),
            ipv6: TUN_IPV6.to_string(),
            blocking: false,
        }
    }
}

pub trait TunProvider: Send + Sync {
    fn create(&self, config: &VpnDeviceConfig) -> Result<CreatedTun, String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VpnOsPreflight {
    pub physical_iface: String,
    pub gateway_v4: Option<IpAddr>,
    pub gateway_v6: Option<IpAddr>,
    pub pending_dns_restore: bool,
    pub orphan_cleanup_commands: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VpnRoute {
    BypassIp(IpAddr),
    TunnelV4Low,
    TunnelV4High,
    TunnelV6Low,
    TunnelV6High,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub tun_name: String,
    pub physical_iface: String,
    pub gateway_v4: Option<IpAddr>,
    pub gateway_v6: Option<IpAddr>,
    pub bypass_ips: Vec<IpAddr>,
    pub enable_ipv6: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedRoutes {
    pub tun_name: String,
    pub added: Vec<VpnRoute>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpnCleanupReport {
    pub restored_dns: bool,
    pub destroyed_tuns: Vec<String>,
    pub errors: Vec<String>,
}

/// All OS mutations are injected. The production implementation wraps the
/// platform VPN preflight/journal/DNS guard and performs ownership-confirmed
/// route transactions; tests use a fake that never invokes OS commands.
pub trait VpnOs: Send + Sync {
    fn preflight(&self) -> Result<VpnOsPreflight, String>;
    fn cleanup_orphans(&self) -> Result<Vec<String>, String>;
    fn restore_pending_dns(&self) -> Result<bool, String>;
    fn apply_route_transaction(&self, plan: &RoutePlan) -> Result<AppliedRoutes, String>;
    fn rollback_routes(&self, plan: &RoutePlan, applied: &AppliedRoutes) -> Result<(), String>;
    fn shutdown_cleanup(&self) -> Result<VpnCleanupReport, String>;
    fn tunnel_present(&self, tun_name: &str) -> Result<bool, String>;
}

#[derive(Clone)]
pub struct VpnDeps {
    pub os: Arc<dyn VpnOs>,
    pub tun: Arc<dyn TunProvider>,
    pub dns_upstream: IpAddr,
}

pub type VpnDepsProvider = Arc<dyn Fn(&Path) -> Result<VpnDeps, String> + Send + Sync>;

pub fn default_vpn_deps_provider() -> VpnDepsProvider {
    Arc::new(crate::vpn_system::default_vpn_deps)
}

#[derive(Default)]
pub struct VpnTraffic {
    up: AtomicI64,
    down: AtomicI64,
}

impl VpnTraffic {
    pub fn reset(&self) {
        self.up.store(0, Ordering::SeqCst);
        self.down.store(0, Ordering::SeqCst);
    }
    pub fn traffic(&self) -> (i64, i64) {
        (
            self.up.load(Ordering::SeqCst),
            self.down.load(Ordering::SeqCst),
        )
    }
    fn add_up(&self, n: usize) {
        self.up.fetch_add(n as i64, Ordering::Relaxed);
    }
    fn add_down(&self, n: usize) {
        self.down.fetch_add(n as i64, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct VpnStartParams {
    pub route: Arc<RouteState>,
    pub logger: Arc<Logger>,
    pub links: Vec<String>,
    pub mtu: u16,
    pub fail_closed_enabled: bool,
    pub fail_closed_grace_secs: f64,
    pub fail_closed_confirmations: usize,
    pub loss_poll_interval: Duration,
}

impl VpnStartParams {
    pub fn new(route: Arc<RouteState>, logger: Arc<Logger>, links: Vec<String>) -> Self {
        Self {
            route,
            logger,
            links,
            mtu: DEFAULT_MTU,
            fail_closed_enabled: false,
            fail_closed_grace_secs: FAIL_CLOSED_GRACE_SECS,
            fail_closed_confirmations: FAIL_CLOSED_CONFIRMATIONS,
            loss_poll_interval: Duration::from_millis(500),
        }
    }
    pub fn with_fail_closed(mut self, enabled: bool) -> Self {
        self.fail_closed_enabled = enabled;
        self
    }
}

// ---------------------------------------------------------------------------
// Endpoint resolution / route protection
// ---------------------------------------------------------------------------

struct ResolvedEndpoints {
    bypass_ips: Vec<IpAddr>,
    synthetic_dns: HashMap<String, Vec<IpAddr>>,
}

#[cfg(feature = "engine")]
fn routable_endpoint(ip: IpAddr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast()
}

async fn resolve_proxy_endpoints(links: &[String]) -> Result<ResolvedEndpoints, String> {
    #[cfg(not(feature = "engine"))]
    {
        let _ = links;
        Err(format!(
            "{}: {}",
            VPN_UNAVAILABLE_PREFIX,
            crate::engine_bridge::ENGINE_UNAVAILABLE_MESSAGE
        ))
    }
    #[cfg(feature = "engine")]
    {
        let mut bypass = Vec::new();
        let mut synthetic: HashMap<String, Vec<IpAddr>> = HashMap::new();
        let mut seen_links = 0usize;
        for link in links {
            let profile = singctl_engine::parse_link(link.as_str())
                .map_err(|e| format!("VPN route protection: invalid proxy link: {}", e))?;
            let (host, port) = profile.server_endpoint();
            let host = host.trim();
            if host.is_empty() || port == 0 {
                return Err(
                    "VPN route protection: proxy link has no usable server endpoint".into(),
                );
            }
            seen_links += 1;
            if let Ok(ip) = host.parse::<IpAddr>() {
                if routable_endpoint(ip) && !bypass.contains(&ip) {
                    bypass.push(ip);
                }
                continue;
            }
            let resolved: Vec<IpAddr> = tokio::net::lookup_host((host, port))
                .await
                .map_err(|e| {
                    format!(
                        "VPN route protection: cannot resolve proxy endpoint {host:?} before installing routes: {e}"
                    )
                })?
                .map(|sa| sa.ip())
                .collect();
            if resolved.is_empty() {
                return Err(format!(
                    "VPN route protection: proxy endpoint {host:?} resolved to no addresses"
                ));
            }
            let key = host.trim_end_matches('.').to_ascii_lowercase();
            let entry = synthetic.entry(key).or_default();
            for ip in resolved {
                if routable_endpoint(ip) && !bypass.contains(&ip) {
                    bypass.push(ip);
                }
                if !entry.contains(&ip) {
                    entry.push(ip);
                }
            }
        }
        if seen_links == 0 {
            return Err("VPN (TUN) mode requires at least one configured proxy server".into());
        }
        Ok(ResolvedEndpoints {
            bypass_ips: bypass,
            synthetic_dns: synthetic,
        })
    }
}

// ---------------------------------------------------------------------------
// Minimal DNS interception helpers (synthetic answers for proxy endpoints)
// ---------------------------------------------------------------------------

fn parse_dns_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut idx = start;
    let mut steps = 0usize;
    loop {
        if idx >= packet.len() || steps > 128 {
            return None;
        }
        steps += 1;
        let len = packet[idx] as usize;
        idx += 1;
        if len == 0 {
            break;
        }
        if len & 0xc0 != 0 || len > 63 || idx + len > packet.len() {
            return None;
        }
        let label = std::str::from_utf8(&packet[idx..idx + len]).ok()?;
        labels.push(label.to_ascii_lowercase());
        idx += len;
    }
    Some((labels.join("."), idx))
}

fn parse_dns_question(packet: &[u8]) -> Option<(String, u16, u16, usize)> {
    if packet.len() < 12 {
        return None;
    }
    let (qname, after_name) = parse_dns_name(packet, 12)?;
    if after_name + 4 > packet.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([packet[after_name], packet[after_name + 1]]);
    let qclass = u16::from_be_bytes([packet[after_name + 2], packet[after_name + 3]]);
    Some((qname, qtype, qclass, after_name + 4))
}

fn build_dns_response(query: &[u8], question_end: usize, qtype: u16, ips: &[IpAddr]) -> Vec<u8> {
    let mut answers: Vec<Vec<u8>> = Vec::new();
    for ip in ips {
        match (qtype, ip) {
            (1, IpAddr::V4(v4)) => {
                let mut rr = vec![0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01];
                rr.extend_from_slice(&60u32.to_be_bytes());
                rr.extend_from_slice(&4u16.to_be_bytes());
                rr.extend_from_slice(&v4.octets());
                answers.push(rr);
            }
            (28, IpAddr::V6(v6)) => {
                let mut rr = vec![0xc0, 0x0c, 0x00, 0x1c, 0x00, 0x01];
                rr.extend_from_slice(&60u32.to_be_bytes());
                rr.extend_from_slice(&16u16.to_be_bytes());
                rr.extend_from_slice(&v6.octets());
                answers.push(rr);
            }
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(question_end + answers.len() * 32);
    out.extend_from_slice(&query[..2]);
    // QR=1, RD copied, RA=1, NOERROR.
    let rd = query.get(2).copied().unwrap_or(0) & 0x01;
    out.push(0x80 | rd);
    out.push(0x80);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..question_end]);
    for rr in answers {
        out.extend_from_slice(&rr);
    }
    out
}

/// Returns Some(response) only when the query is for a pre-resolved proxy
/// server hostname; all other DNS traffic is forwarded through the tunnel.
fn synthetic_dns_answer(query: &[u8], synthetic: &HashMap<String, Vec<IpAddr>>) -> Option<Vec<u8>> {
    let (qname, qtype, qclass, qend) = parse_dns_question(query)?;
    if qclass != 1 {
        return None;
    }
    let ips = synthetic.get(&qname)?;
    Some(build_dns_response(query, qend, qtype, ips))
}

// ---------------------------------------------------------------------------
// Data plane
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum UdpPath {
    Tunnel,
    Direct,
}

struct TunUdpFlow {
    tx: mpsc::Sender<Vec<u8>>,
    abort: AbortHandle,
}

struct DirectUdpRelay(tokio::net::UdpSocket);

impl UdpRelay for DirectUdpRelay {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move { self.0.send(data).await.map(|_| ()) })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            let mut buf = vec![0u8; 65535];
            let n = self.0.recv(&mut buf).await?;
            buf.truncate(n);
            Ok(buf)
        })
    }
}

async fn relay_streams<L, T>(
    local: L,
    tunnel: T,
    traffic: Arc<VpnTraffic>,
    cancel: watch::Receiver<bool>,
) where
    L: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut lr, mut lw) = tokio::io::split(local);
    let (mut tr, mut tw) = tokio::io::split(tunnel);
    let up = traffic.clone();
    let down = traffic.clone();
    let mut c1 = cancel.clone();
    let mut c2 = cancel.clone();
    let up_loop = async move {
        let mut buf = vec![0u8; 16384];
        loop {
            tokio::select! {
                _ = c1.changed() => break,
                r = lr.read(&mut buf) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tw.write_all(&buf[..n]).await.is_err() { break; }
                        up.add_up(n);
                    }
                }
            }
        }
        let _ = tw.shutdown().await;
    };
    let down_loop = async move {
        let mut buf = vec![0u8; 16384];
        loop {
            tokio::select! {
                _ = c2.changed() => break,
                r = tr.read(&mut buf) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if lw.write_all(&buf[..n]).await.is_err() { break; }
                        down.add_down(n);
                    }
                }
            }
        }
        let _ = lw.shutdown().await;
    };
    tokio::pin!(up_loop);
    tokio::pin!(down_loop);
    tokio::select! {
        _ = &mut up_loop => {}
        _ = &mut down_loop => {}
    }
}

async fn handle_tcp_connection<S>(
    stream: S,
    remote: SocketAddr,
    route: Arc<RouteState>,
    logger: Arc<Logger>,
    traffic: Arc<VpnTraffic>,
    cancel: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let rules = route.firewall_rules();
    let host = remote.ip().to_string();
    match firewall::evaluate(&rules, &host, Some(remote.ip()), None) {
        Decision::Block => {
            logger.warn(&format!("VPN firewall blocked TCP to {remote}"));
        }
        Decision::UnresolvedProcessBlock => {
            logger.warn(
                "VPN firewall process-scoped block rule could not be resolved; dropping TCP connection (fail closed)",
            );
        }
        Decision::AllowDirect => {
            let mut c = cancel.clone();
            let connect = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::TcpStream::connect(remote),
            );
            let tcp = tokio::select! {
                _ = c.changed() => return,
                r = connect => match r {
                    Ok(Ok(t)) => t,
                    Ok(Err(e)) => { logger.warn(&format!("VPN direct TCP connect {remote} failed: {e}")); return; }
                    Err(_) => { logger.warn(&format!("VPN direct TCP connect {remote} timed out")); return; }
                }
            };
            relay_streams(stream, tcp, traffic, cancel).await;
        }
        Decision::Proceed => {
            let mut c = cancel.clone();
            let tunnel = tokio::select! {
                _ = c.changed() => return,
                r = route.connect_through(&host, remote.port()) => r,
            };
            match tunnel {
                Ok((stream2, _tag)) => {
                    relay_streams(stream, stream2, traffic, cancel).await;
                }
                Err(e) => {
                    logger.warn(&format!(
                        "VPN tunnel connect {remote} failed (fail closed, no direct fallback): {e}"
                    ));
                }
            }
        }
    }
}

struct VpnFlowCtx {
    route: Arc<RouteState>,
    local: SocketAddr,
    remote: SocketAddr,
    resp_tx: mpsc::UnboundedSender<(Vec<u8>, SocketAddr, SocketAddr)>,
    logger: Arc<Logger>,
    traffic: Arc<VpnTraffic>,
    cancel: watch::Receiver<bool>,
}

async fn vpn_udp_flow_task(path: UdpPath, mut rx: mpsc::Receiver<Vec<u8>>, ctx: VpnFlowCtx) {
    let VpnFlowCtx {
        route,
        local,
        remote,
        resp_tx,
        logger,
        traffic,
        mut cancel,
    } = ctx;

    let mut relay: Box<dyn UdpRelay> = match path {
        UdpPath::Direct => {
            let mut c = cancel.clone();
            let target_host = remote.ip().to_string();
            let sock = tokio::select! {
                _ = c.changed() => return,
                r = crate::netutil::connect_direct_udp(&target_host, remote.port()) => r,
            };
            match sock {
                Ok(sock) => Box::new(DirectUdpRelay(sock)),
                Err(e) => {
                    logger.warn(&format!(
                        "VPN direct UDP connect {remote} failed (explicit firewall allow): {e}"
                    ));
                    return;
                }
            }
        }
        UdpPath::Tunnel => {
            let mut c = cancel.clone();
            let target_host = remote.ip().to_string();
            let relay = tokio::select! {
                _ = c.changed() => return,
                r = route.connect_udp_through(&target_host, remote.port()) => r,
            };
            match relay {
                Ok((relay, _tag)) => relay,
                Err(e) => {
                    logger.warn(&format!(
                        "VPN UDP relay {remote} unavailable (fail closed, no direct fallback): {e}"
                    ));
                    return;
                }
            }
        }
    };
    let mut pending: Vec<Vec<u8>> = Vec::new();
    loop {
        if pending.is_empty() {
            tokio::select! {
                _ = cancel.changed() => return,
                first = rx.recv() => match first {
                    Some(v) => pending.push(v),
                    None => return,
                }
            }
            while pending.len() < 256 {
                match rx.try_recv() {
                    Ok(v) => pending.push(v),
                    Err(_) => break,
                }
            }
        }
        for payload in pending.drain(..) {
            let sent = tokio::select! {
                _ = cancel.changed() => return,
                r = relay.send(&payload) => r,
            };
            if let Err(e) = sent {
                logger.warn(&format!("VPN UDP send {remote} failed: {e}"));
                return;
            }
            traffic.add_up(payload.len());
        }
        let received = tokio::select! {
            _ = cancel.changed() => return,
            r = tokio::time::timeout(Duration::from_secs(10), relay.recv()) => r,
        };
        match received {
            Ok(Ok(data)) => {
                traffic.add_down(data.len());
                if resp_tx.send((data, remote, local)).is_err() {
                    return;
                }
            }
            Ok(Err(e)) => {
                logger.warn(&format!("VPN UDP recv {remote} failed: {e}"));
                return;
            }
            Err(_) => {
                logger.info(&format!(
                    "VPN UDP session {remote} idle/slow response; closing session (no partial stream reuse)"
                ));
                return;
            }
        }
    }
}

struct VpnDnsJob {
    data: Vec<u8>,
    local: SocketAddr,
    remote: SocketAddr,
    route: Arc<RouteState>,
    dns_upstream: IpAddr,
    resp_tx: mpsc::UnboundedSender<(Vec<u8>, SocketAddr, SocketAddr)>,
    logger: Arc<Logger>,
    traffic: Arc<VpnTraffic>,
    cancel: watch::Receiver<bool>,
}

async fn vpn_dns_task(job: VpnDnsJob) {
    let VpnDnsJob {
        data,
        local,
        remote,
        route,
        dns_upstream,
        resp_tx,
        logger,
        traffic,
        mut cancel,
    } = job;

    let dns_host = dns_upstream.to_string();
    let mut relay = tokio::select! {
        _ = cancel.changed() => return,
        r = route.connect_udp_through(&dns_host, 53) => match r {
            Ok((relay, _tag)) => relay,
            Err(e) => {
                logger.warn(&format!(
                    "VPN DNS tunnel relay to {}:53 unavailable (fail closed, no direct DNS): {e}",
                    dns_upstream
                ));
                return;
            }
        }
    };
    traffic.add_up(data.len());
    let send = tokio::select! {
        _ = cancel.changed() => return,
        r = relay.send(&data) => r,
    };
    if let Err(e) = send {
        logger.warn(&format!("VPN DNS send via tunnel failed: {e}"));
        return;
    }
    let response = tokio::select! {
        _ = cancel.changed() => return,
        r = tokio::time::timeout(Duration::from_secs(8), relay.recv()) => r,
    };
    match response {
        Ok(Ok(resp)) => {
            traffic.add_down(resp.len());
            let _ = resp_tx.send((resp, remote, local));
        }
        Ok(Err(e)) => logger.warn(&format!("VPN DNS recv via tunnel failed: {e}")),
        Err(_) => logger.warn("VPN DNS query timed out through tunnel"),
    }
}

// ---------------------------------------------------------------------------
// VPN session lifecycle
// ---------------------------------------------------------------------------

pub struct VpnSession {
    pub tun_name: String,
    pub phys_iface: String,
    plan: RoutePlan,
    applied: Option<AppliedRoutes>,
    os: Arc<dyn VpnOs>,
    device: Option<Arc<dyn TunDevice>>,
    cancel_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    stopped: bool,
    fail_closed_task: Option<JoinHandle<()>>,
    shared: Arc<Mutex<VpnLiveStatus>>,
}

#[derive(Debug, Clone, Default)]
pub struct VpnLiveStatus {
    pub warning: String,
    pub protection_active: bool,
    pub failure: Option<String>,
}

impl VpnSession {
    pub async fn start(
        params: VpnStartParams,
        deps: VpnDeps,
        traffic: Arc<VpnTraffic>,
    ) -> Result<VpnSession, String> {
        let pre = deps.os.preflight()?;
        if pre.physical_iface.trim().is_empty() {
            return Err(
                "VPN preflight: no physical egress interface detected — refusing to start TUN VPN without a non-loopback default route"
                    .into(),
            );
        }
        if pre.pending_dns_restore {
            let restored = deps.os.restore_pending_dns()?;
            if !restored {
                return Err(
                    "VPN preflight: pending DNS rollback journal reported but nothing was restored; refusing to start VPN"
                        .into(),
                );
            }
        }
        let destroyed = deps.os.cleanup_orphans()?;
        if !destroyed.is_empty() {
            params.logger.info(&format!(
                "VPN preflight cleaned owned orphan TUN(s): {}",
                destroyed.join(", ")
            ));
        }
        let endpoints = resolve_proxy_endpoints(&params.links).await?;

        let device_cfg = VpnDeviceConfig {
            mtu: params.mtu,
            ..Default::default()
        };
        let created = deps.tun.create(&device_cfg)?;
        let tun_name = created.name.clone();
        let device = created.device;

        let plan = RoutePlan {
            tun_name: tun_name.clone(),
            physical_iface: pre.physical_iface.clone(),
            gateway_v4: pre.gateway_v4,
            gateway_v6: pre.gateway_v6,
            bypass_ips: endpoints.bypass_ips.clone(),
            enable_ipv6: true,
        };
        let dns_upstream = deps.dns_upstream;
        let applied = match deps.os.apply_route_transaction(&plan) {
            Ok(a) => a,
            Err(e) => {
                drop(device);
                let _ = deps.os.shutdown_cleanup();
                return Err(format!(
                    "VPN route setup failed (transaction rolled back, fail closed): {e}"
                ));
            }
        };

        let stack_result = netstack_smoltcp::StackBuilder::default()
            .enable_tcp(true)
            .enable_udp(true)
            .enable_icmp(true)
            .mtu(params.mtu as usize)
            .build();
        let (stack, runner, udp_socket, tcp_listener) = match stack_result {
            Ok(v) => v,
            Err(e) => {
                let _ = deps.os.rollback_routes(&plan, &applied);
                drop(device);
                return Err(format!("VPN netstack build failed: {e}"));
            }
        };
        let Some(tcp_listener) = tcp_listener else {
            let _ = deps.os.rollback_routes(&plan, &applied);
            drop(device);
            return Err("VPN netstack did not expose a TCP listener".into());
        };
        let Some(udp_socket) = udp_socket else {
            let _ = deps.os.rollback_routes(&plan, &applied);
            drop(device);
            return Err("VPN netstack did not expose a UDP socket".into());
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut tasks: Vec<JoinHandle<()>> = Vec::new();
        let logger = params.logger.clone();
        let route = params.route.clone();
        let synthetic = Arc::new(endpoints.synthetic_dns);

        if let Some(runner) = runner {
            let log = logger.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(e) = runner.await {
                    log.warn(&format!("VPN netstack runner stopped: {e}"));
                }
            }));
        }

        let (mut stack_sink, mut stack_stream) = stack.split();

        // TUN -> netstack
        {
            let dev = device.clone();
            let log = logger.clone();
            let mut cancel = cancel_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.changed() => break,
                        pkt = dev.read_packet() => match pkt {
                            Ok(pkt) => {
                                if pkt.is_empty() { continue; }
                                if stack_sink.send(pkt).await.is_err() {
                                    log.warn("VPN netstack input closed");
                                    break;
                                }
                            }
                            Err(e) => {
                                log.warn(&format!("VPN TUN read failed: {e}"));
                                break;
                            }
                        }
                    }
                }
            }));
        }

        // netstack -> TUN
        {
            let dev = device.clone();
            let log = logger.clone();
            let mut cancel = cancel_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.changed() => break,
                        pkt = stack_stream.next() => match pkt {
                            Some(Ok(pkt)) => {
                                if let Err(e) = dev.write_packet(pkt).await {
                                    log.warn(&format!("VPN TUN write failed: {e}"));
                                    break;
                                }
                            }
                            Some(Err(e)) => {
                                log.warn(&format!("VPN netstack output error: {e}"));
                                break;
                            }
                            None => break,
                        }
                    }
                }
            }));
        }

        // TCP listener -> tunnel/direct streams
        {
            let route = route.clone();
            let log = logger.clone();
            let traffic = traffic.clone();
            let mut cancel = cancel_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut listener = tcp_listener;
                let mut sessions: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _ = cancel.changed() => break,
                        joined = sessions.join_next(), if !sessions.is_empty() => { let _ = joined; }
                        item = listener.next() => match item {
                            Some((stream, _local, remote)) => {
                                let route = route.clone();
                                let log = log.clone();
                                let traffic = traffic.clone();
                                let child_cancel = cancel.clone();
                                sessions.spawn(async move {
                                    handle_tcp_connection(stream, remote, route, log, traffic, child_cancel).await;
                                });
                            }
                            None => break,
                        }
                    }
                }
                sessions.abort_all();
            }));
        }

        // UDP listener + DNS interception
        {
            let (mut udp_read, mut udp_write) = udp_socket.split();
            let (resp_tx, mut resp_rx) =
                mpsc::unbounded_channel::<(Vec<u8>, SocketAddr, SocketAddr)>();
            let log_writer = logger.clone();
            let traffic_writer = traffic.clone();
            let mut cancel_writer = cancel_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel_writer.changed() => break,
                        msg = resp_rx.recv() => match msg {
                            Some((data, src, dst)) => {
                                if udp_write.send((data, src, dst)).await.is_err() {
                                    log_writer.warn("VPN UDP output closed");
                                    break;
                                }
                                let _ = udp_write.flush().await;
                                let _ = &traffic_writer;
                            }
                            None => break,
                        }
                    }
                }
            }));

            let route_udp = route.clone();
            let log_udp = logger.clone();
            let traffic_udp = traffic.clone();
            let synthetic_udp = synthetic.clone();
            let mut cancel_udp = cancel_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut flows: HashMap<(SocketAddr, SocketAddr), TunUdpFlow> = HashMap::new();
                let mut dns_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
                let dns_sem = Arc::new(Semaphore::new(64));
                loop {
                    tokio::select! {
                        _ = cancel_udp.changed() => break,
                        joined = dns_tasks.join_next(), if !dns_tasks.is_empty() => { let _ = joined; }
                        item = udp_read.next() => {
                            let Some((data, local, remote)) = item else { break; };
                            let rules = route_udp.firewall_rules();
                            let path = match firewall::evaluate(
                                &rules,
                                &remote.ip().to_string(),
                                Some(remote.ip()),
                                None,
                            ) {
                                Decision::Block => {
                                    log_udp.warn(&format!("VPN firewall blocked UDP to {remote}"));
                                    continue;
                                }
                                Decision::UnresolvedProcessBlock => {
                                    log_udp.warn(
                                        "VPN firewall process-scoped block rule could not be resolved; dropping UDP datagram (fail closed)",
                                    );
                                    continue;
                                }
                                Decision::AllowDirect => UdpPath::Direct,
                                Decision::Proceed => UdpPath::Tunnel,
                            };
                            if path == UdpPath::Tunnel && remote.port() == 53 {
                                if let Some(answer) = synthetic_dns_answer(&data, &synthetic_udp) {
                                    traffic_udp.add_up(data.len());
                                    traffic_udp.add_down(answer.len());
                                    let _ = resp_tx.send((answer, remote, local));
                                    continue;
                                }
                                if let Ok(permit) = dns_sem.clone().try_acquire_owned() {
                                    let job = VpnDnsJob {
                                        data,
                                        local,
                                        remote,
                                        route: route_udp.clone(),
                                        dns_upstream,
                                        resp_tx: resp_tx.clone(),
                                        logger: log_udp.clone(),
                                        traffic: traffic_udp.clone(),
                                        cancel: cancel_udp.clone(),
                                    };
                                    dns_tasks.spawn(async move {
                                        let _permit = permit;
                                        vpn_dns_task(job).await;
                                    });
                                } else {
                                    log_udp.warn("VPN DNS concurrency limit reached; dropping query");
                                }
                                continue;
                            }
                            let key = (local, remote);
                            if flows.get(&key).is_some_and(|f| f.tx.is_closed())
                                && let Some(old) = flows.remove(&key)
                            {
                                old.abort.abort();
                            }
                            if !flows.contains_key(&key) {
                                if flows.len() >= 2048 {
                                    log_udp.warn("VPN UDP session limit (2048) reached; dropping datagram");
                                    continue;
                                }
                                let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
                                let ctx = VpnFlowCtx {
                                    route: route_udp.clone(),
                                    local,
                                    remote,
                                    resp_tx: resp_tx.clone(),
                                    logger: log_udp.clone(),
                                    traffic: traffic_udp.clone(),
                                    cancel: cancel_udp.clone(),
                                };
                                let handle = tokio::spawn(vpn_udp_flow_task(path, rx, ctx));
                                flows.insert(
                                    key,
                                    TunUdpFlow {
                                        tx,
                                        abort: handle.abort_handle(),
                                    },
                                );
                            }
                            if let Some(flow) = flows.get(&key) {
                                match flow.tx.try_send(data) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        log_udp.warn(&format!(
                                            "VPN UDP queue for {remote} is full; dropping datagram"
                                        ));
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        if let Some(old) = flows.remove(&key) {
                                            old.abort.abort();
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for (_, flow) in flows.drain() {
                    flow.abort.abort();
                }
                dns_tasks.abort_all();
            }));
        }

        let shared = Arc::new(Mutex::new(VpnLiveStatus::default()));
        let fail_closed_task =
            match spawn_loss_monitor(&params, &deps, &plan, &tun_name, &shared, &cancel_tx) {
                Ok(v) => v,
                Err(e) => {
                    let _ = cancel_tx.send(true);
                    for h in tasks {
                        h.abort();
                    }
                    let _ = deps.os.rollback_routes(&plan, &applied);
                    drop(device);
                    return Err(e);
                }
            };

        Ok(VpnSession {
            tun_name,
            phys_iface: pre.physical_iface,
            plan,
            applied: Some(applied),
            os: deps.os.clone(),
            device: Some(device),
            cancel_tx,
            tasks,
            stopped: false,
            fail_closed_task,
            shared,
        })
    }

    pub fn status(&self) -> VpnLiveStatus {
        self.shared.lock().unwrap().clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub async fn stop(&mut self) -> Result<(), String> {
        let _ = self.cancel_tx.send(true);
        if let Some(h) = self.fail_closed_task.take() {
            h.abort();
            let _ = h.await;
        }
        let mut tasks = std::mem::take(&mut self.tasks);
        for h in &mut tasks {
            if tokio::time::timeout(Duration::from_secs(2), &mut *h)
                .await
                .is_err()
            {
                h.abort();
                let _ = h.await;
            }
        }
        let Some(applied) = self.applied.clone() else {
            self.device = None;
            self.stopped = true;
            return Ok(());
        };
        if let Err(e) = self.os.rollback_routes(&self.plan, &applied) {
            return Err(format!("VPN route rollback failed: {e}"));
        }
        self.applied = None;
        // Drop our TUN handle before platform cleanup so cleanup only sees
        // truly leaked devices, never the live one.
        self.device = None;
        let cleanup = self.os.shutdown_cleanup();
        self.stopped = true;
        match cleanup {
            Ok(report) => {
                if report.errors.is_empty() {
                    Ok(())
                } else {
                    Err(format!("VPN cleanup errors: {}", report.errors.join("; ")))
                }
            }
            Err(e) => Err(format!("VPN cleanup failed: {e}")),
        }
    }
}

#[cfg(feature = "platform")]
struct BlockingGuard {
    _device: Arc<dyn TunDevice>,
    plan: RoutePlan,
    applied: AppliedRoutes,
    os: Arc<dyn VpnOs>,
    logger: Arc<Logger>,
}

#[cfg(feature = "platform")]
impl Drop for BlockingGuard {
    fn drop(&mut self) {
        if let Err(e) = self.os.rollback_routes(&self.plan, &self.applied) {
            self.logger
                .warn(&format!("VPN blocking TUN route rollback failed: {e}"));
        }
    }
}

fn spawn_loss_monitor(
    params: &VpnStartParams,
    deps: &VpnDeps,
    plan: &RoutePlan,
    tun_name: &str,
    shared: &Arc<Mutex<VpnLiveStatus>>,
    cancel_tx: &watch::Sender<bool>,
) -> Result<Option<JoinHandle<()>>, String> {
    #[cfg(not(feature = "platform"))]
    {
        let _ = (params, deps, plan, tun_name, shared, cancel_tx);
        if params.fail_closed_enabled {
            return Err(
                "VPN fail-closed protection requires the singctl-platform integration (fail closed)"
                    .into(),
            );
        }
        Ok(None)
    }
    #[cfg(feature = "platform")]
    {
        use singctl_platform::netstate::TargetOs;
        use singctl_platform::vpn::{FailClosedDecision, VpnLossDetector};

        let os_kind = TargetOs::current()?;
        let enabled = params.fail_closed_enabled;
        let detector = VpnLossDetector::new(
            os_kind,
            enabled,
            params.fail_closed_grace_secs,
            params.fail_closed_confirmations,
        )
        .map_err(|e| format!("VPN fail-closed protection unavailable: {e}"))?;
        let os = deps.os.clone();
        let tun_provider = deps.tun.clone();
        let plan = plan.clone();
        let tun_name = tun_name.to_string();
        let shared = shared.clone();
        let cancel_tx = cancel_tx.clone();
        let logger = params.logger.clone();
        let poll = params.loss_poll_interval.max(Duration::from_millis(10));
        let grace = params.fail_closed_grace_secs.max(0.0);
        let confirmations = params.fail_closed_confirmations.max(2);
        let handle = tokio::spawn(async move {
            let mut detector = detector;
            detector.note_forwarder_started(0.0);
            let started = std::time::Instant::now();
            let mut interval = tokio::time::interval(poll);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            let mut blocking: Option<BlockingGuard> = None;
            let mut plain_missing = 0usize;
            loop {
                interval.tick().await;
                let now = started.elapsed().as_secs_f64();
                if let Some(guard) = blocking.as_ref() {
                    let present = os.tunnel_present(&guard.plan.tun_name).unwrap_or(false);
                    if let FailClosedDecision::BlockingTunLost { warning } =
                        detector.observe_blocking_tun(present)
                    {
                        {
                            let mut st = shared.lock().unwrap();
                            st.warning = warning.to_string();
                            st.protection_active = false;
                            st.failure = Some(warning.to_string());
                        }
                        logger.warn(warning);
                        drop(blocking.take());
                        break;
                    }
                    continue;
                }
                let present = os.tunnel_present(&tun_name).unwrap_or(false);
                if !enabled {
                    if present {
                        plain_missing = 0;
                    } else if now >= grace {
                        plain_missing += 1;
                        if plain_missing >= confirmations {
                            let warning = "VPN tunnel lost: data plane stopped; traffic is NOT protected (no direct fallback)";
                            {
                                let mut st = shared.lock().unwrap();
                                st.warning = warning.to_string();
                                st.protection_active = false;
                                st.failure = Some(warning.to_string());
                            }
                            logger.warn(warning);
                            let _ = cancel_tx.send(true);
                            break;
                        }
                    }
                    continue;
                }
                match detector.observe_own_tunnel(present, now) {
                    FailClosedDecision::None | FailClosedDecision::WaitingForSecondCheck => {}
                    FailClosedDecision::ConfirmedLoss { warning } => {
                        let _ = cancel_tx.send(true);
                        logger.warn(warning);
                        let cfg = VpnDeviceConfig {
                            blocking: true,
                            ..Default::default()
                        };
                        match tun_provider.create(&cfg) {
                            Ok(created) => {
                                let blocking_plan = RoutePlan {
                                    tun_name: created.name.clone(),
                                    physical_iface: plan.physical_iface.clone(),
                                    gateway_v4: plan.gateway_v4,
                                    gateway_v6: plan.gateway_v6,
                                    // Blocking TUN must reject ALL traffic, including
                                    // egress endpoints (no bypass routes).
                                    bypass_ips: Vec::new(),
                                    enable_ipv6: plan.enable_ipv6,
                                };
                                match os.apply_route_transaction(&blocking_plan) {
                                    Ok(applied) => {
                                        {
                                            let mut st = shared.lock().unwrap();
                                            st.warning = warning.to_string();
                                            st.protection_active = true;
                                            st.failure = None;
                                        }
                                        blocking = Some(BlockingGuard {
                                            _device: created.device,
                                            plan: blocking_plan,
                                            applied,
                                            os: os.clone(),
                                            logger: logger.clone(),
                                        });
                                    }
                                    Err(e) => {
                                        drop(created);
                                        let msg = format!(
                                            "{warning} Emergency blocking TUN route setup FAILED: {e}; traffic is NOT protected"
                                        );
                                        {
                                            let mut st = shared.lock().unwrap();
                                            st.warning = msg.clone();
                                            st.protection_active = false;
                                            st.failure = Some(msg.clone());
                                        }
                                        logger.warn(&msg);
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                let msg = format!(
                                    "{warning} Emergency blocking TUN creation FAILED: {e}; traffic is NOT protected"
                                );
                                {
                                    let mut st = shared.lock().unwrap();
                                    st.warning = msg.clone();
                                    st.protection_active = false;
                                    st.failure = Some(msg.clone());
                                }
                                logger.warn(&msg);
                                break;
                            }
                        }
                    }
                    FailClosedDecision::BlockingTunLost { warning } => {
                        let mut st = shared.lock().unwrap();
                        st.warning = warning.to_string();
                        st.protection_active = false;
                        st.failure = Some(warning.to_string());
                        logger.warn(warning);
                        break;
                    }
                }
            }
            drop(blocking);
        });
        Ok(Some(handle))
    }
}

// ---------------------------------------------------------------------------
// Manager (Service integration)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct VpnStatusSnapshot {
    pub active: bool,
    pub protection_active: bool,
    pub warning: String,
    pub tun_name: String,
    pub phys_iface: String,
    pub fail_closed_enabled: bool,
    pub generation: u64,
    pub traffic_up: i64,
    pub traffic_down: i64,
}

pub struct VpnManager {
    config_dir: PathBuf,
    deps_provider: VpnDepsProvider,
    traffic: Arc<VpnTraffic>,
    session: tokio::sync::Mutex<Option<VpnSession>>,
    params: Mutex<Option<VpnStartParams>>,
    status: Mutex<VpnStatusSnapshot>,
    op_lock: tokio::sync::Mutex<()>,
    reset_notify: Notify,
    supervisor: Mutex<Option<JoinHandle<()>>>,
    generation: AtomicU64,
}

impl VpnManager {
    pub fn new(config_dir: PathBuf, deps_provider: VpnDepsProvider) -> Self {
        Self {
            config_dir,
            deps_provider,
            traffic: Arc::new(VpnTraffic::default()),
            session: tokio::sync::Mutex::new(None),
            params: Mutex::new(None),
            status: Mutex::new(VpnStatusSnapshot::default()),
            op_lock: tokio::sync::Mutex::new(()),
            reset_notify: Notify::new(),
            supervisor: Mutex::new(None),
            generation: AtomicU64::new(1),
        }
    }

    fn abort_supervisor(&self) {
        if let Some(h) = self.supervisor.lock().unwrap().take() {
            h.abort();
        }
    }

    pub fn traffic(&self) -> (i64, i64) {
        self.traffic.traffic()
    }

    pub fn request_reset(&self) {
        self.reset_notify.notify_one();
    }

    pub fn status(&self) -> VpnStatusSnapshot {
        let mut snap = self.status.lock().unwrap().clone();
        let (up, down) = self.traffic.traffic();
        snap.traffic_up = up;
        snap.traffic_down = down;
        snap
    }

    pub fn is_active(&self) -> bool {
        self.status.lock().unwrap().active
    }

    fn update_status(&self, f: impl FnOnce(&mut VpnStatusSnapshot)) {
        let mut s = self.status.lock().unwrap();
        f(&mut s);
        let (up, down) = self.traffic.traffic();
        s.traffic_up = up;
        s.traffic_down = down;
    }

    async fn refresh_live_status(&self) {
        let session = self.session.lock().await;
        if let Some(s) = session.as_ref() {
            let live = s.status();
            let tun = s.tun_name.clone();
            let phys = s.phys_iface.clone();
            drop(session);
            self.update_status(|st| {
                st.tun_name = tun;
                st.phys_iface = phys;
                st.warning = live.warning;
                st.protection_active = live.protection_active;
                if let Some(failure) = live.failure {
                    st.warning = failure.clone();
                    st.active = false;
                }
            });
        }
    }

    pub async fn start(self: &Arc<Self>, params: VpnStartParams) -> Result<(), String> {
        let _guard = self.op_lock.lock().await;
        self.stop_locked().await?;
        let deps = (self.deps_provider)(&self.config_dir)?;
        self.traffic.reset();
        let session = VpnSession::start(params.clone(), deps, self.traffic.clone()).await?;
        let tun_name = session.tun_name.clone();
        let phys = session.phys_iface.clone();
        let fc = params.fail_closed_enabled;
        let logger = params.logger.clone();
        *self.session.lock().await = Some(session);
        *self.params.lock().unwrap() = Some(params);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.status.lock().unwrap() = VpnStatusSnapshot {
            active: true,
            protection_active: false,
            warning: String::new(),
            tun_name,
            phys_iface: phys,
            fail_closed_enabled: fc,
            generation,
            traffic_up: 0,
            traffic_down: 0,
        };
        self.abort_supervisor();
        let this = self.clone();
        let handle = tokio::spawn(async move {
            this.supervisor_loop(logger).await;
        });
        *self.supervisor.lock().unwrap() = Some(handle);
        Ok(())
    }

    async fn stop_locked(&self) -> Result<(), String> {
        let mut guard = self.session.lock().await;
        let Some(mut session) = guard.take() else {
            *self.params.lock().unwrap() = None;
            return Ok(());
        };
        let res = session.stop().await;
        if let Err(e) = &res {
            if session.is_stopped() {
                // Device/routes are gone; report the cleanup error but do not
                // keep a dead session around.
            } else {
                *guard = Some(session);
                drop(guard);
                self.update_status(|s| {
                    s.active = false;
                    s.warning = format!("VPN teardown failed: {e}");
                });
                return res;
            }
        }
        drop(guard);
        *self.params.lock().unwrap() = None;
        if res.is_ok() {
            self.update_status(|s| {
                s.active = false;
                s.protection_active = false;
                s.warning.clear();
                s.tun_name.clear();
            });
        }
        res
    }

    pub async fn stop(&self) -> Result<(), String> {
        self.abort_supervisor();
        let _guard = self.op_lock.lock().await;
        let res = self.stop_locked().await;
        if let Err(e) = &res {
            self.update_status(|s| {
                s.active = false;
                s.protection_active = false;
                s.warning = format!("VPN teardown failed: {e}");
            });
        }
        res
    }

    async fn supervisor_loop(self: Arc<Self>, logger: Arc<Logger>) {
        loop {
            tokio::select! {
                _ = self.reset_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    self.refresh_live_status().await;
                    let failure = {
                        let guard = self.session.lock().await;
                        guard.as_ref().and_then(|s| s.status().failure)
                    };
                    if let Some(failure) = failure {
                        let _guard = self.op_lock.lock().await;
                        let _ = self.stop_locked().await;
                        self.update_status(|st| {
                            st.active = false;
                            st.protection_active = false;
                            st.warning = failure.clone();
                        });
                        logger.warn(&format!("VPN stopped after tunnel loss: {failure}"));
                    }
                    continue;
                }
            }
            let _guard = self.op_lock.lock().await;
            let Some(params) = self.params.lock().unwrap().clone() else {
                continue;
            };
            if let Err(e) = self.stop_locked().await {
                logger.warn(&format!("VPN reset teardown failed: {e}"));
                self.update_status(|s| {
                    s.active = false;
                    s.warning = format!("VPN reset failed: {e}");
                });
                continue;
            }
            let deps = match (self.deps_provider)(&self.config_dir) {
                Ok(d) => d,
                Err(e) => {
                    logger.warn(&format!("VPN restart after network change failed: {e}"));
                    self.update_status(|s| {
                        s.active = false;
                        s.warning = format!("VPN restart after network change failed: {e}");
                    });
                    continue;
                }
            };
            self.traffic.reset();
            match VpnSession::start(params.clone(), deps, self.traffic.clone()).await {
                Ok(session) => {
                    let tun_name = session.tun_name.clone();
                    let phys = session.phys_iface.clone();
                    let fc = params.fail_closed_enabled;
                    *self.session.lock().await = Some(session);
                    *self.params.lock().unwrap() = Some(params);
                    let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                    *self.status.lock().unwrap() = VpnStatusSnapshot {
                        active: true,
                        protection_active: false,
                        warning: String::new(),
                        tun_name,
                        phys_iface: phys,
                        fail_closed_enabled: fc,
                        generation,
                        traffic_up: 0,
                        traffic_down: 0,
                    };
                    logger.info("VPN data plane restarted after network change");
                }
                Err(e) => {
                    logger.warn(&format!("VPN restart after network change failed: {e}"));
                    self.update_status(|s| {
                        s.active = false;
                        s.warning = format!("VPN restart after network change failed: {e}");
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_bridge::{BoxStream, ConnectFuture, Connector};
    use crate::firewall::Rule;
    use std::net::Ipv6Addr;
    use std::sync::Mutex;

    struct EchoConnector {
        calls: Arc<Mutex<Vec<(String, String, u16)>>>,
    }

    impl Connector for EchoConnector {
        fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture {
            self.calls.lock().unwrap().push((link, host, port));
            Box::pin(async move {
                let (client, mut server) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match server.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if server.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                Ok(Box::new(client) as BoxStream)
            })
        }
    }

    #[tokio::test]
    async fn tcp_stream_relays_bidirectionally_through_tunnel_and_cancels() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let route = Arc::new(RouteState::new(Arc::new(EchoConnector {
            calls: calls.clone(),
        })));
        route.set_links(vec!["vless://synthetic".into()]);
        let logger = Arc::new(Logger::new(None, false));
        let traffic = Arc::new(VpnTraffic::default());
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (mut local, vpn_side) = tokio::io::duplex(4096);
        let remote: SocketAddr = "203.0.113.5:443".parse().unwrap();
        let task = tokio::spawn(handle_tcp_connection(
            vpn_side,
            remote,
            route.clone(),
            logger.clone(),
            traffic.clone(),
            cancel_rx,
        ));
        local.write_all(b"hello-vpn-tcp").await.unwrap();
        local.flush().await.unwrap();
        let mut buf = [0u8; 13];
        tokio::time::timeout(Duration::from_secs(2), local.read_exact(&mut buf))
            .await
            .expect("TCP relay timeout")
            .unwrap();
        assert_eq!(&buf, b"hello-vpn-tcp");
        assert_eq!(traffic.traffic(), (13, 13));
        let seen = calls.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0],
            ("vless://synthetic".into(), "203.0.113.5".into(), 443)
        );
        cancel_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("TCP handler must stop on cancel")
            .unwrap();

        // Firewall block prevents any tunnel dial.
        route.set_firewall_rules(vec![Rule {
            id: "block-tcp".into(),
            action: "block".into(),
            domain: String::new(),
            cidr: "203.0.113.5/32".into(),
            process: String::new(),
            extra: Default::default(),
        }]);
        let (mut local2, vpn_side2) = tokio::io::duplex(4096);
        let (cancel_tx2, cancel_rx2) = watch::channel(false);
        let task2 = tokio::spawn(handle_tcp_connection(
            vpn_side2, remote, route, logger, traffic, cancel_rx2,
        ));
        let _ = local2.write_all(b"blocked").await;
        let _ = cancel_tx2.send(true);
        tokio::time::timeout(Duration::from_secs(2), task2)
            .await
            .expect("blocked TCP handler should return")
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    fn query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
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

    #[test]
    fn synthetic_dns_answers_only_pre_resolved_proxy_hosts() {
        let mut map = HashMap::new();
        map.insert(
            "proxy.example".to_string(),
            vec![
                "198.51.100.9".parse::<IpAddr>().unwrap(),
                "2001:db8::9".parse::<IpAddr>().unwrap(),
            ],
        );
        let a = query(0x1234, "proxy.example", 1);
        let resp = synthetic_dns_answer(&a, &map).expect("A answer");
        assert_eq!(&resp[..2], &0x1234u16.to_be_bytes());
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1);
        assert_eq!(&resp[resp.len() - 4..], &[198, 51, 100, 9]);
        let aaaa = query(0x1235, "PROXY.EXAMPLE", 28);
        let resp6 = synthetic_dns_answer(&aaaa, &map).expect("AAAA answer");
        assert_eq!(u16::from_be_bytes([resp6[6], resp6[7]]), 1);
        assert_eq!(
            &resp6[resp6.len() - 16..],
            &"2001:db8::9".parse::<Ipv6Addr>().unwrap().octets()
        );
        let txt = query(0x1236, "proxy.example", 16);
        let nodata = synthetic_dns_answer(&txt, &map).expect("NODATA");
        assert_eq!(u16::from_be_bytes([nodata[6], nodata[7]]), 0);
        assert!(synthetic_dns_answer(&query(1, "other.example", 1), &map).is_none());
        assert!(synthetic_dns_answer(b"short", &map).is_none());
    }
}
