use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::{AbortHandle, JoinHandle};

use crate::engine_bridge::{BoxStream, UdpRelay};
use crate::failover::{RouteState, parse_tag_index};
use crate::firewall::{self, Decision};
use crate::logger::Logger;
use crate::util::{format_time, now_rfc3339, random_hex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionRow {
    pub id: String,
    pub app: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub port: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub network: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rule: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    pub upload: i64,
    pub download: i64,
    pub start: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppTotal {
    pub app: String,
    pub upload: i64,
    pub download: i64,
    pub count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DestTotal {
    pub host: String,
    pub upload: i64,
    pub download: i64,
    pub count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionsPayload {
    pub state: String,
    pub rows: Option<Vec<ConnectionRow>>,
    pub apps: Option<Vec<AppTotal>>,
    pub dests: Option<Vec<DestTotal>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Default)]
struct TrafficCounters {
    up: AtomicI64,
    down: AtomicI64,
}

#[derive(Clone)]
struct ConnMeta {
    id: String,
    app: String,
    process: String,
    source_ip: String,
    source_port: String,
    dest_host: String,
    dest_ip: String,
    dest_port: String,
    network: String,
    rule: String,
    chain: Vec<String>,
    start: SystemTime,
    upload: Arc<AtomicI64>,
    download: Arc<AtomicI64>,
    abort: Option<AbortHandle>,
}

pub struct ProxyManager {
    state: Arc<RouteState>,
    logger: Arc<Logger>,
    running: AtomicBool,
    socks_port: Mutex<i32>,
    http_port: Mutex<i32>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    clash_handle: Mutex<Option<JoinHandle<()>>>,
    clash_info: Mutex<Option<(String, String)>>,
    traffic: Arc<TrafficCounters>,
    conns: Arc<Mutex<HashMap<String, ConnMeta>>>,
}

struct ProxyInner {
    state: Arc<RouteState>,
    logger: Arc<Logger>,
    traffic: Arc<TrafficCounters>,
    conns: Arc<Mutex<HashMap<String, ConnMeta>>>,
    socks_port: i32,
    http_port: i32,
}

impl ProxyManager {
    pub fn new(state: Arc<RouteState>, logger: Arc<Logger>) -> Self {
        Self {
            state,
            logger,
            running: AtomicBool::new(false),
            socks_port: Mutex::new(0),
            http_port: Mutex::new(0),
            tasks: Mutex::new(Vec::new()),
            clash_handle: Mutex::new(None),
            clash_info: Mutex::new(None),
            traffic: Arc::new(TrafficCounters::default()),
            conns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn ports(&self) -> (i32, i32) {
        (
            *self.socks_port.lock().unwrap(),
            *self.http_port.lock().unwrap(),
        )
    }

    pub fn clash_info(&self) -> Option<(String, String)> {
        self.clash_info.lock().unwrap().clone()
    }

    pub async fn start(
        &self,
        socks_port: i32,
        http_port: i32,
        clash: Option<(String, String)>,
    ) -> Result<(), String> {
        if self.is_running() {
            return Ok(());
        }
        let socks_port = if socks_port == 0 { 1080 } else { socks_port };
        let http_port = if http_port == 0 { 2080 } else { http_port };
        if !(1..=65535).contains(&socks_port) || !(1..=65535).contains(&http_port) {
            return Err(format!(
                "invalid local proxy ports: socks {}, http {}",
                socks_port, http_port
            ));
        }
        let socks_listener = TcpListener::bind(("127.0.0.1", socks_port as u16))
            .await
            .map_err(|e| format!("listen 127.0.0.1:{}: {}", socks_port, e))?;
        let http_listener = match TcpListener::bind(("127.0.0.1", http_port as u16)).await {
            Ok(l) => l,
            Err(e) => {
                drop(socks_listener);
                return Err(format!("listen 127.0.0.1:{}: {}", http_port, e));
            }
        };
        let clash_listener = if let Some((addr, _)) = clash.as_ref() {
            match TcpListener::bind(addr).await {
                Ok(l) => Some(l),
                Err(e) => {
                    drop(socks_listener);
                    drop(http_listener);
                    return Err(format!("listen Clash API {}: {}", addr, e));
                }
            }
        } else {
            None
        };
        self.traffic.up.store(0, Ordering::SeqCst);
        self.traffic.down.store(0, Ordering::SeqCst);
        self.conns.lock().unwrap().clear();
        *self.socks_port.lock().unwrap() = socks_port;
        *self.http_port.lock().unwrap() = http_port;
        self.running.store(true, Ordering::SeqCst);

        let inner = Arc::new(ProxyInner {
            state: self.state.clone(),
            logger: self.logger.clone(),
            traffic: self.traffic.clone(),
            conns: self.conns.clone(),
            socks_port,
            http_port,
        });
        let mut tasks = Vec::new();
        {
            let inner = inner.clone();
            tasks.push(tokio::spawn(async move {
                accept_socks(socks_listener, inner).await;
            }));
        }
        {
            let inner = inner.clone();
            tasks.push(tokio::spawn(async move {
                accept_http(http_listener, inner).await;
            }));
        }
        let clash_task =
            if let (Some(listener), Some((addr, secret))) = (clash_listener, clash.as_ref()) {
                *self.clash_info.lock().unwrap() = Some((addr.clone(), secret.clone()));
                let inner = inner.clone();
                let secret = secret.clone();
                Some(tokio::spawn(async move {
                    accept_clash(listener, inner, secret).await;
                }))
            } else {
                *self.clash_info.lock().unwrap() = None;
                None
            };
        *self.tasks.lock().unwrap() = tasks;
        *self.clash_handle.lock().unwrap() = clash_task;
        self.logger.info(&format!(
            "proxy mode up — socks 127.0.0.1:{}, http 127.0.0.1:{}",
            socks_port, http_port
        ));
        Ok(())
    }

    fn take_tasks_for_stop(&self) -> (Vec<JoinHandle<()>>, Option<JoinHandle<()>>) {
        let was = self.running.swap(false, Ordering::SeqCst);
        let tasks: Vec<JoinHandle<()>> = self.tasks.lock().unwrap().drain(..).collect();
        let clash = self.clash_handle.lock().unwrap().take();
        for t in &tasks {
            t.abort();
        }
        if let Some(t) = clash.as_ref() {
            t.abort();
        }
        self.close_all_connections();
        self.conns.lock().unwrap().clear();
        self.traffic.up.store(0, Ordering::SeqCst);
        self.traffic.down.store(0, Ordering::SeqCst);
        *self.clash_info.lock().unwrap() = None;
        if was {
            self.logger.info("proxy mode stopped");
        }
        (tasks, clash)
    }

    pub fn stop(&self) {
        let _ = self.take_tasks_for_stop();
    }

    /// Stop and wait for the accept tasks (and therefore their listening
    /// sockets) to actually be dropped before returning, so an immediate
    /// restart on the same port/Clash address does not race EADDRINUSE.
    pub async fn stop_async(&self) {
        let (tasks, clash) = self.take_tasks_for_stop();
        for t in tasks {
            let _ = t.await;
        }
        if let Some(t) = clash {
            let _ = t.await;
        }
    }

    /// Reset active connections, probes and cached path state (called on
    /// profile/subscription/settings change and network reset).
    pub fn reset_paths(&self) {
        self.close_all_connections();
        self.state.reset_probes();
    }

    pub fn close_all_connections(&self) {
        let entries: Vec<ConnMeta> = self.conns.lock().unwrap().values().cloned().collect();
        for e in entries {
            if let Some(a) = e.abort {
                a.abort();
            }
        }
    }

    pub fn close_connection(&self, id: &str) -> Result<(), String> {
        let id = id.trim();
        if id.is_empty() {
            return Err("empty connection id".into());
        }
        let mut conns = self.conns.lock().unwrap();
        if let Some(entry) = conns.remove(id) {
            if let Some(a) = entry.abort {
                a.abort();
            }
            Ok(())
        } else {
            Err(format!("no such connection: {}", id))
        }
    }

    pub fn traffic(&self) -> (i64, i64) {
        (
            self.traffic.up.load(Ordering::SeqCst),
            self.traffic.down.load(Ordering::SeqCst),
        )
    }

    pub fn active_connections(&self) -> Vec<ConnectionRow> {
        let conns = self.conns.lock().unwrap();
        let mut rows: Vec<ConnectionRow> = conns
            .values()
            .map(|c| ConnectionRow {
                id: c.id.clone(),
                app: if c.app.is_empty() {
                    c.process.clone()
                } else {
                    c.app.clone()
                },
                process: c.process.clone(),
                host: c.dest_host.clone(),
                port: c.dest_port.clone(),
                network: c.network.clone(),
                rule: c.rule.clone(),
                chain: c.chain.clone(),
                upload: c.upload.load(Ordering::SeqCst),
                download: c.download.load(Ordering::SeqCst),
                start: format_time(c.start),
            })
            .collect();
        rows.sort_by(|a, b| b.start.cmp(&a.start).then(a.id.cmp(&b.id)));
        rows
    }

    pub fn connections_payload(&self, mode_running: bool, api_enabled: bool) -> ConnectionsPayload {
        if !mode_running {
            return ConnectionsPayload {
                state: "no_mode".into(),
                rows: None,
                apps: None,
                dests: None,
                detail: String::new(),
            };
        }
        if !api_enabled {
            return ConnectionsPayload {
                state: "api_disabled".into(),
                rows: None,
                apps: None,
                dests: None,
                detail: String::new(),
            };
        }
        if !self.is_running() {
            return ConnectionsPayload {
                state: "api_unreachable".into(),
                rows: None,
                apps: None,
                dests: None,
                detail: "local Clash API is not running".into(),
            };
        }
        let rows = self.active_connections();
        if rows.is_empty() {
            return ConnectionsPayload {
                state: "idle".into(),
                rows: Some(Vec::new()),
                apps: None,
                dests: None,
                detail: String::new(),
            };
        }
        let (apps, dests) = aggregate_connections(&rows);
        ConnectionsPayload {
            state: "active".into(),
            rows: Some(rows),
            apps: Some(apps),
            dests: Some(dests),
            detail: String::new(),
        }
    }
}

pub fn aggregate_connections(rows: &[ConnectionRow]) -> (Vec<AppTotal>, Vec<DestTotal>) {
    let mut app_idx: HashMap<String, usize> = HashMap::new();
    let mut app_out: Vec<AppTotal> = Vec::new();
    let mut dest_idx: HashMap<String, usize> = HashMap::new();
    let mut dest_out: Vec<DestTotal> = Vec::new();
    for r in rows {
        let app_key = if r.app.is_empty() { "?" } else { &r.app };
        if let Some(&i) = app_idx.get(app_key) {
            app_out[i].upload += r.upload;
            app_out[i].download += r.download;
            app_out[i].count += 1;
        } else {
            app_idx.insert(app_key.to_string(), app_out.len());
            app_out.push(AppTotal {
                app: app_key.to_string(),
                upload: r.upload,
                download: r.download,
                count: 1,
            });
        }
        let dest_key = if r.host.is_empty() { "?" } else { &r.host };
        if let Some(&i) = dest_idx.get(dest_key) {
            dest_out[i].upload += r.upload;
            dest_out[i].download += r.download;
            dest_out[i].count += 1;
        } else {
            dest_idx.insert(dest_key.to_string(), dest_out.len());
            dest_out.push(DestTotal {
                host: dest_key.to_string(),
                upload: r.upload,
                download: r.download,
                count: 1,
            });
        }
    }
    app_out.sort_by(|a, b| a.app.cmp(&b.app));
    dest_out.sort_by(|a, b| a.host.cmp(&b.host));
    (app_out, dest_out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DenyKind {
    NotAllowed,
    General,
    HostUnreachable,
}

struct RouteResult {
    stream: BoxStream,
    tag: String,
    rule: String,
    dest_ip: String,
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

struct Counting<T> {
    inner: T,
    traffic: Arc<TrafficCounters>,
    conn: Arc<AtomicI64>,
    is_up: bool,
}

impl<T: AsyncRead + Unpin> AsyncRead for Counting<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            let n = buf.filled().len() - before;
            if n > 0 {
                let n = n as i64;
                if self.is_up {
                    self.traffic.up.fetch_add(n, Ordering::Relaxed);
                } else {
                    self.traffic.down.fetch_add(n, Ordering::Relaxed);
                }
                self.conn.fetch_add(n, Ordering::Relaxed);
            }
        }
        res
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Counting<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct ConnGuard {
    id: String,
    conns: Arc<Mutex<HashMap<String, ConnMeta>>>,
}
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.conns.lock().unwrap().remove(&self.id);
    }
}

struct RelaySpec<'a> {
    peer: SocketAddr,
    host: String,
    port: u16,
    dest_ip: String,
    rule_override: Option<&'a str>,
    process_name: Option<String>,
}

fn spawn_relay<C>(inner: &Arc<ProxyInner>, client: C, route: RouteResult, spec: RelaySpec<'_>)
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let id = random_hex(8);
    let upload = Arc::new(AtomicI64::new(0));
    let download = Arc::new(AtomicI64::new(0));
    let process = spec.process_name.unwrap_or_default();
    let meta = ConnMeta {
        id: id.clone(),
        app: process.clone(),
        process,
        source_ip: spec.peer.ip().to_string(),
        source_port: spec.peer.port().to_string(),
        dest_host: spec.host,
        dest_ip: spec.dest_ip,
        dest_port: spec.port.to_string(),
        network: "tcp".into(),
        rule: spec.rule_override.unwrap_or(&route.rule).to_string(),
        chain: vec![route.tag.clone()],
        start: SystemTime::now(),
        upload: upload.clone(),
        download: download.clone(),
        abort: None,
    };
    inner.conns.lock().unwrap().insert(id.clone(), meta);
    let traffic = inner.traffic.clone();
    let conns = inner.conns.clone();
    let id_task = id.clone();
    let up_task = upload.clone();
    let down_task = download.clone();
    let tunnel = route.stream;
    let join = tokio::spawn(async move {
        let _guard = ConnGuard { id: id_task, conns };
        let mut c = Counting {
            inner: client,
            traffic: traffic.clone(),
            conn: up_task,
            is_up: true,
        };
        let mut t = Counting {
            inner: tunnel,
            traffic,
            conn: down_task,
            is_up: false,
        };
        let _ = tokio::io::copy_bidirectional(&mut c, &mut t).await;
    });
    let abort = join.abort_handle();
    if let Some(entry) = inner.conns.lock().unwrap().get_mut(&id) {
        entry.abort = Some(abort);
    }
}

async fn accept_socks(listener: TcpListener, inner: Arc<ProxyInner>) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => genetically_socks(stream, peer, inner.clone()),
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

fn genetically_socks(stream: TcpStream, peer: SocketAddr, inner: Arc<ProxyInner>) {
    tokio::spawn(async move {
        let _ = handle_socks(stream, peer, inner).await;
    });
}

async fn handle_socks(
    mut stream: TcpStream,
    peer: SocketAddr,
    inner: Arc<ProxyInner>,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let handshake = tokio::time::timeout(Duration::from_secs(15), async {
        // Greeting
        let mut hdr = [0u8; 2];
        stream
            .read_exact(&mut hdr)
            .await
            .map_err(|e| e.to_string())?;
        if hdr[0] != 5 {
            return Err("unsupported SOCKS version".to_string());
        }
        let mut methods = vec![0u8; hdr[1] as usize];
        stream
            .read_exact(&mut methods)
            .await
            .map_err(|e| e.to_string())?;
        if !methods.contains(&0x00) {
            let _ = stream.write_all(&[0x05, 0xFF]).await;
            return Err("SOCKS client offered no no-auth method".to_string());
        }
        stream
            .write_all(&[0x05, 0x00])
            .await
            .map_err(|e| e.to_string())?;
        // Request
        let mut req = [0u8; 4];
        stream
            .read_exact(&mut req)
            .await
            .map_err(|e| e.to_string())?;
        if req[0] != 5 {
            return Err("unsupported SOCKS request version".to_string());
        }
        let cmd = req[1];
        if req[2] != 0 {
            return Err("invalid SOCKS reserved byte".to_string());
        }
        let (host, ip_hint) = match req[3] {
            0x01 => {
                let mut ip = [0u8; 4];
                stream
                    .read_exact(&mut ip)
                    .await
                    .map_err(|e| e.to_string())?;
                let addr = Ipv4Addr::from(ip);
                (addr.to_string(), Some(IpAddr::V4(addr)))
            }
            0x04 => {
                let mut ip = [0u8; 16];
                stream
                    .read_exact(&mut ip)
                    .await
                    .map_err(|e| e.to_string())?;
                let addr = Ipv6Addr::from(ip);
                (addr.to_string(), Some(IpAddr::V6(addr)))
            }
            0x03 => {
                let mut len = [0u8; 1];
                stream
                    .read_exact(&mut len)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut host = vec![0u8; len[0] as usize];
                stream
                    .read_exact(&mut host)
                    .await
                    .map_err(|e| e.to_string())?;
                let s = String::from_utf8(host).map_err(|_| "invalid SOCKS domain".to_string())?;
                if s.is_empty() || s.contains('\0') {
                    return Err("invalid SOCKS domain".to_string());
                }
                (s, None)
            }
            other => {
                let _ = stream
                    .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(format!("unsupported SOCKS address type {}", other));
            }
        };
        let mut port_b = [0u8; 2];
        stream
            .read_exact(&mut port_b)
            .await
            .map_err(|e| e.to_string())?;
        let port = u16::from_be_bytes(port_b);
        if cmd != 0x01 && cmd != 0x03 {
            let _ = stream
                .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(format!("unsupported SOCKS command {}", cmd));
        }
        if cmd == 0x01 && port == 0 {
            let _ = stream
                .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err("SOCKS destination port 0 is invalid".to_string());
        }
        Ok::<Option<(u8, String, Option<IpAddr>, u16)>, String>(Some((cmd, host, ip_hint, port)))
    })
    .await;
    let (cmd, host, ip_hint, port) = match handshake {
        Ok(Ok(Some(v))) => v,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("SOCKS handshake timed out".to_string()),
    };
    if cmd == 0x03 {
        let _ = (host, ip_hint, port);
        return handle_udp_associate(stream, peer, inner).await;
    }
    let _ = ip_hint;
    let has_process_rule = inner
        .state
        .firewall_rules()
        .iter()
        .any(|r| !r.process.is_empty());
    let process = if has_process_rule {
        resolve_process(peer, inner.socks_port, inner.http_port).await
    } else {
        None
    };
    let route =
        match route_connection_with_process(&inner, &host, port, peer, process.clone()).await {
            Ok(r) => r,
            Err((kind, msg)) => {
                inner.logger.warn(&format!(
                    "SOCKS connect {}:{} denied/failed: {}",
                    host, port, msg
                ));
                let rep = match kind {
                    DenyKind::NotAllowed => 0x02u8,
                    DenyKind::HostUnreachable => 0x04,
                    DenyKind::General => 0x01,
                };
                let _ = stream
                    .write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err(msg);
            }
        };
    let _ = stream
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await;
    let dest_ip = route.dest_ip.clone();
    let rule = route.rule.clone();
    spawn_relay(
        &inner,
        stream,
        route,
        RelaySpec {
            peer,
            host,
            port,
            dest_ip,
            rule_override: Some(&rule),
            process_name: process,
        },
    );
    Ok(())
}

struct DirectUdp(UdpSocket);

impl UdpRelay for DirectUdp {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + 'a>> {
        Box::pin(async move { self.0.send(data).await.map(|_| ()) })
    }

    fn recv<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            let mut buf = vec![0u8; 65535];
            let n = self.0.recv(&mut buf).await?;
            buf.truncate(n);
            Ok(buf)
        })
    }
}

#[derive(Clone)]
enum UdpRouteKind {
    Tunnel(Arc<RouteState>),
    Direct,
}

async fn udp_session_task(
    route: UdpRouteKind,
    host: String,
    port: u16,
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    resp_tx: tokio::sync::mpsc::UnboundedSender<(String, u16, Vec<u8>)>,
    logger: Arc<Logger>,
    traffic: Arc<TrafficCounters>,
) {
    let mut dgram: Box<dyn UdpRelay> = match route {
        UdpRouteKind::Direct => match crate::netutil::connect_direct_udp(&host, port).await {
            Ok(sock) => Box::new(DirectUdp(sock)),
            Err(e) => {
                logger.warn(&format!(
                    "UDP direct relay connect {}:{} failed: {} (explicit firewall allow)",
                    host, port, e
                ));
                return;
            }
        },
        UdpRouteKind::Tunnel(state) => match state.connect_udp_through(&host, port).await {
            Ok((relay, _tag)) => relay,
            Err(e) => {
                logger.warn(&format!(
                    "UDP relay {}:{} unavailable (fail closed, no direct fallback): {}",
                    host, port, e
                ));
                return;
            }
        },
    };
    // A UDP relay datagram reader (e.g. VLESS UDP-over-TCP frames) is not
    // cancel-safe: dropping a recv future mid-frame would corrupt the framing.
    // Keep each recv awaited to completion; after a response, return to
    // awaiting the next client datagram without holding a pending recv future
    // so new requests are sent immediately. On an idle/response timeout drop
    // the whole session instead of reusing a possibly partial stream; a later
    // client datagram starts a fresh session.
    let mut pending: Vec<Vec<u8>> = Vec::new();
    loop {
        if pending.is_empty() {
            let Some(first) = rx.recv().await else {
                return;
            };
            pending.push(first);
            while pending.len() < 256 {
                match rx.try_recv() {
                    Ok(payload) => pending.push(payload),
                    Err(_) => break,
                }
            }
        }
        for payload in pending.drain(..) {
            if let Err(e) = dgram.send(&payload).await {
                logger.warn(&format!("UDP tunnel send {}:{} failed: {}", host, port, e));
                return;
            }
        }
        let recv_timeout = Duration::from_secs(10);
        match tokio::time::timeout(recv_timeout, dgram.recv()).await {
            Ok(Ok(data)) => {
                traffic.down.fetch_add(data.len() as i64, Ordering::Relaxed);
                if resp_tx.send((host.clone(), port, data)).is_err() {
                    return;
                }
            }
            Ok(Err(e)) => {
                logger.warn(&format!("UDP tunnel recv {}:{} failed: {}", host, port, e));
                return;
            }
            Err(_) => {
                logger.info(&format!(
                    "UDP tunnel session {}:{} idle/slow response; closing session (no partial stream reuse)",
                    host, port
                ));
                return;
            }
        }
    }
}

fn parse_socks_udp_packet(data: &[u8]) -> Option<(String, u16, Vec<u8>)> {
    if data.len() < 4 || data[0] != 0 || data[1] != 0 || data[2] != 0 {
        return None;
    }
    let atyp = data[3];
    let mut idx = 4usize;
    let host = match atyp {
        0x01 => {
            if data.len() < idx + 4 + 2 {
                return None;
            }
            let ip = Ipv4Addr::new(data[idx], data[idx + 1], data[idx + 2], data[idx + 3]);
            idx += 4;
            ip.to_string()
        }
        0x04 => {
            if data.len() < idx + 16 + 2 {
                return None;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&data[idx..idx + 16]);
            idx += 16;
            Ipv6Addr::from(octets).to_string()
        }
        0x03 => {
            if data.len() < idx + 1 {
                return None;
            }
            let len = data[idx] as usize;
            idx += 1;
            if len == 0 || data.len() < idx + len + 2 {
                return None;
            }
            let host = std::str::from_utf8(&data[idx..idx + len]).ok()?;
            if host.contains('\0') {
                return None;
            }
            idx += len;
            host.to_string()
        }
        _ => return None,
    };
    let port = u16::from_be_bytes([data[idx], data[idx + 1]]);
    idx += 2;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host, port, data[idx..].to_vec()))
}

fn encode_socks_udp_packet(host: &str, port: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 32);
    out.extend_from_slice(&[0x00, 0x00, 0x00]);
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                out.push(0x01);
                out.extend_from_slice(&v4.octets());
            }
            std::net::IpAddr::V6(v6) => {
                out.push(0x04);
                out.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let bytes = host.as_bytes();
        let len = bytes.len().min(255);
        out.push(0x03);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.extend_from_slice(&port.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

async fn handle_udp_associate(
    mut stream: TcpStream,
    peer: SocketAddr,
    inner: Arc<ProxyInner>,
) -> Result<(), String> {
    let udp = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("UDP ASSOCIATE bind failed: {}", e))?;
    let udp_port = udp
        .local_addr()
        .map_err(|e| format!("UDP ASSOCIATE local_addr failed: {}", e))?
        .port();
    stream
        .write_all(&[
            0x05,
            0x00,
            0x00,
            0x01,
            127,
            0,
            0,
            1,
            (udp_port >> 8) as u8,
            (udp_port & 0xff) as u8,
        ])
        .await
        .map_err(|e| e.to_string())?;
    let rules = inner.state.firewall_rules();
    let has_process_rule = rules.iter().any(|r| !r.process.is_empty());
    let process = if has_process_rule {
        resolve_process(peer, inner.socks_port, inner.http_port).await
    } else {
        None
    };
    struct UdpSession {
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        abort: AbortHandle,
    }
    let (resp_tx, mut resp_rx) = tokio::sync::mpsc::unbounded_channel::<(String, u16, Vec<u8>)>();
    let mut sessions: HashMap<(String, u16), UdpSession> = HashMap::new();
    let mut client_addr: Option<SocketAddr> = None;
    let mut buf = vec![0u8; 65535];
    let mut ctrl = [0u8; 64];
    loop {
        tokio::select! {
            r = stream.read(&mut ctrl) => {
                match r {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            r = udp.recv_from(&mut buf) => {
                let (n, from) = match r {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if from.ip() != peer.ip() {
                    continue;
                }
                // Bind the association to the first client UDP socket; other
                // local sockets cannot hijack replies or inject datagrams.
                if let Some(existing) = client_addr {
                    if existing != from {
                        continue;
                    }
                } else {
                    client_addr = Some(from);
                }
                let Some((host, dport, payload)) = parse_socks_udp_packet(&buf[..n]) else {
                    continue;
                };
                let ip_hint = host.parse::<IpAddr>().ok();
                // Re-read firewall rules per datagram so newly added block
                // rules take effect immediately on a live UDP association.
                let rules = inner.state.firewall_rules();
                let route_kind = match firewall::evaluate(&rules, &host, ip_hint, process.as_deref()) {
                    Decision::Block => {
                        inner.logger.warn(&format!(
                            "UDP firewall blocked datagram to {}:{}",
                            host, dport
                        ));
                        continue;
                    }
                    Decision::UnresolvedProcessBlock => {
                        inner.logger.warn(
                            "UDP firewall process-scoped block rule could not be resolved; dropping datagram (fail closed)",
                        );
                        continue;
                    }
                    Decision::AllowDirect => UdpRouteKind::Direct,
                    Decision::Proceed => UdpRouteKind::Tunnel(inner.state.clone()),
                };
                let key = (host.clone(), dport);
                let payload_len = payload.len();
                let mut payload = Some(payload);
                for _ in 0..2 {
                    if sessions.get(&key).is_some_and(|e| e.tx.is_closed())
                        && let Some(old) = sessions.remove(&key)
                    {
                        old.abort.abort();
                    }
                    if !sessions.contains_key(&key) {
                        if sessions.len() >= 1024 {
                            inner.logger.warn(
                                "UDP association destination limit (1024) reached; dropping datagram",
                            );
                            break;
                        }
                        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(256);
                        let resp_tx_task = resp_tx.clone();
                        let logger_task = inner.logger.clone();
                        let traffic_task = inner.traffic.clone();
                        let host_task = host.clone();
                        let handle = tokio::spawn(udp_session_task(
                            route_kind.clone(),
                            host_task,
                            dport,
                            rx,
                            resp_tx_task,
                            logger_task,
                            traffic_task,
                        ));
                        sessions.insert(
                            key.clone(),
                            UdpSession {
                                tx,
                                abort: handle.abort_handle(),
                            },
                        );
                    }
                    let Some(entry) = sessions.get(&key) else {
                        break;
                    };
                    let Some(data) = payload.take() else {
                        break;
                    };
                    match entry.tx.try_send(data) {
                        Ok(()) => {
                            inner
                                .traffic
                                .up
                                .fetch_add(payload_len as i64, Ordering::Relaxed);
                            break;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            inner.logger.warn(&format!(
                                "UDP association queue for {}:{} is full; dropping datagram",
                                host, dport
                            ));
                            break;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(data)) => {
                            if let Some(old) = sessions.remove(&key) {
                                old.abort.abort();
                            }
                            // Retry once by spawning a fresh session for this
                            // datagram (the previous session ended/timed out).
                            payload = Some(data);
                        }
                    }
                }
            }
            resp = resp_rx.recv() => {
                let Some((host, dport, data)) = resp else { break };
                if let Some(to) = client_addr {
                    let frame = encode_socks_udp_packet(&host, dport, &data);
                    if udp.send_to(&frame, to).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
    for (_, entry) in sessions.drain() {
        entry.abort.abort();
    }
    drop(resp_tx);
    Ok(())
}

async fn route_connection_with_process(
    inner: &Arc<ProxyInner>,
    host: &str,
    port: u16,
    _peer: SocketAddr,
    process: Option<String>,
) -> Result<RouteResult, (DenyKind, String)> {
    let dest_ip_hint: Option<IpAddr> = host.parse().ok();
    let rules = inner.state.firewall_rules();
    match firewall::evaluate(&rules, host, dest_ip_hint, process.as_deref()) {
        Decision::Block => {
            return Err((
                DenyKind::NotAllowed,
                format!("firewall blocked connection to {}:{}", host, port),
            ))
        }
        Decision::UnresolvedProcessBlock => {
            return Err((
                DenyKind::NotAllowed,
                "firewall has a process-scoped block rule but the local process could not be identified; refusing to avoid bypassing the rule".into(),
            ))
        }
        Decision::AllowDirect => {
            let addr = format_host_port(host, port);
            let tcp = TcpStream::connect(&addr).await.map_err(|e| {
                (
                    DenyKind::HostUnreachable,
                    format!("firewall allow-direct connect {}: {}", addr, e),
                )
            })?;
            let _ = tcp.set_nodelay(true);
            let ip = tcp
                .peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default();
            return Ok(RouteResult {
                stream: Box::new(tcp),
                tag: "direct".into(),
                rule: "firewall:allow".into(),
                dest_ip: ip,
            });
        }
        Decision::Proceed => {}
    }
    let (stream, tag) = inner
        .state
        .connect_through(host, port)
        .await
        .map_err(|e| (DenyKind::General, e))?;
    Ok(RouteResult {
        stream,
        tag,
        rule: "final".into(),
        dest_ip: dest_ip_hint.map(|i| i.to_string()).unwrap_or_default(),
    })
}

async fn accept_http(listener: TcpListener, inner: Arc<ProxyInner>) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let inner = inner.clone();
                tokio::spawn(async move {
                    let _ = handle_http(stream, peer, inner).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

async fn read_http_headers(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::with_capacity(512);
    loop {
        if buf.len() >= 64 * 1024 {
            return Err("HTTP request headers too large".into());
        }
        let b = stream.read_u8().await.map_err(|e| e.to_string())?;
        buf.push(b);
        if buf.ends_with(b"\r\n\r\n") {
            return String::from_utf8(buf).map_err(|_| "invalid HTTP headers (non-UTF8)".into());
        }
    }
}

fn parse_http_target(target: &str) -> Option<(String, u16)> {
    if target.is_empty() || target.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
        return None;
    }
    if let Some(rest) = target.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let port_s = rest[end + 1..].strip_prefix(':')?;
        let port = port_s.parse::<u16>().ok()?;
        if host.is_empty() || port == 0 {
            return None;
        }
        return Some((host, port));
    }
    let idx = target.rfind(':')?;
    let host = target[..idx].to_string();
    let port = target[idx + 1..].parse::<u16>().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host, port))
}

async fn http_error(stream: &mut TcpStream, status: &str, msg: &str) {
    let body = format!("{}\n", msg);
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn handle_http(
    mut stream: TcpStream,
    peer: SocketAddr,
    inner: Arc<ProxyInner>,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let headers =
        match tokio::time::timeout(Duration::from_secs(15), read_http_headers(&mut stream)).await {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                http_error(
                    &mut stream,
                    "408 Request Timeout",
                    "request headers timed out",
                )
                .await;
                return Err("HTTP headers timed out".into());
            }
        };
    let request_line = headers.lines().next().unwrap_or("");
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() != 3 {
        http_error(
            &mut stream,
            "400 Bad Request",
            "malformed HTTP request line",
        )
        .await;
        return Err("malformed HTTP request line".into());
    }
    let (method, target, version) = (parts[0], parts[1], parts[2]);
    if !version.starts_with("HTTP/1.") {
        http_error(
            &mut stream,
            "505 HTTP Version Not Supported",
            "only HTTP/1.x CONNECT is supported",
        )
        .await;
        return Ok(());
    }
    if method != "CONNECT" {
        if target.starts_with("http://") {
            // Plain-HTTP proxying (absolute-form request target) is needed for
            // subscription retry through this local HTTP listener. Forward
            // the request through the same firewall/tunnel path, rewriting
            // the request line to origin-form.
            let parsed = match url::Url::parse(target) {
                Ok(u) => u,
                Err(_) => {
                    http_error(&mut stream, "400 Bad Request", "invalid proxy request URL").await;
                    return Ok(());
                }
            };
            let host = match parsed.host() {
                Some(url::Host::Ipv6(ip)) => ip.to_string(),
                Some(url::Host::Ipv4(ip)) => ip.to_string(),
                Some(url::Host::Domain(d)) if !d.is_empty() => d.to_string(),
                _ => {
                    http_error(
                        &mut stream,
                        "400 Bad Request",
                        "proxy request URL has no host",
                    )
                    .await;
                    return Ok(());
                }
            };
            let port = parsed.port().unwrap_or(80);
            let mut path_query = parsed.path().to_string();
            if path_query.is_empty() {
                path_query = "/".into();
            }
            if let Some(q) = parsed.query() {
                path_query.push('?');
                path_query.push_str(q);
            }
            let rules = inner.state.firewall_rules();
            let has_process_rule = rules.iter().any(|r| !r.process.is_empty());
            let process = if has_process_rule {
                resolve_process(peer, inner.socks_port, inner.http_port).await
            } else {
                None
            };
            let route =
                match route_connection_with_process(&inner, &host, port, peer, process.clone())
                    .await
                {
                    Ok(r) => r,
                    Err((kind, msg)) => {
                        inner.logger.warn(&format!(
                            "HTTP proxy {}:{} denied/failed: {}",
                            host, port, msg
                        ));
                        let status = match kind {
                            DenyKind::NotAllowed => "403 Forbidden",
                            DenyKind::HostUnreachable | DenyKind::General => "502 Bad Gateway",
                        };
                        http_error(&mut stream, status, &msg).await;
                        return Err(msg);
                    }
                };
            let mut rewritten = format!("{} {} HTTP/1.1\r\n", method, path_query);
            for line in headers.lines().skip(1) {
                let trimmed = line.trim_end_matches('\r');
                if trimmed.is_empty() {
                    break;
                }
                let name = trimmed.split(':').next().unwrap_or("");
                if name.eq_ignore_ascii_case("Proxy-Connection")
                    || name.eq_ignore_ascii_case("Proxy-Authorization")
                {
                    continue;
                }
                rewritten.push_str(trimmed);
                rewritten.push_str("\r\n");
            }
            rewritten.push_str("\r\n");
            let mut route = route;
            if let Err(e) = route.stream.write_all(rewritten.as_bytes()).await {
                http_error(
                    &mut stream,
                    "502 Bad Gateway",
                    &format!("upstream write failed: {}", e),
                )
                .await;
                return Err(e.to_string());
            }
            let dest_ip = route.dest_ip.clone();
            let rule = route.rule.clone();
            spawn_relay(
                &inner,
                stream,
                route,
                RelaySpec {
                    peer,
                    host,
                    port,
                    dest_ip,
                    rule_override: Some(&rule),
                    process_name: process,
                },
            );
            return Ok(());
        }
        http_error(
            &mut stream,
            "405 Method Not Allowed",
            "only HTTP CONNECT (and absolute-form http:// proxy requests) are supported by this listener; use SOCKS5 for general TCP traffic",
        )
        .await;
        return Ok(());
    }
    let Some((host, port)) = parse_http_target(target) else {
        http_error(
            &mut stream,
            "400 Bad Request",
            "CONNECT target must be host:port",
        )
        .await;
        return Err(format!("invalid CONNECT target {:?}", target));
    };
    let rules = inner.state.firewall_rules();
    let has_process_rule = rules.iter().any(|r| !r.process.is_empty());
    let process = if has_process_rule {
        resolve_process(peer, inner.socks_port, inner.http_port).await
    } else {
        None
    };
    let route =
        match route_connection_with_process(&inner, &host, port, peer, process.clone()).await {
            Ok(r) => r,
            Err((kind, msg)) => {
                inner.logger.warn(&format!(
                    "HTTP CONNECT {}:{} denied/failed: {}",
                    host, port, msg
                ));
                let status = match kind {
                    DenyKind::NotAllowed => "403 Forbidden",
                    DenyKind::HostUnreachable => "502 Bad Gateway",
                    DenyKind::General => "502 Bad Gateway",
                };
                http_error(&mut stream, status, &msg).await;
                return Err(msg);
            }
        };
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: singctl\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    let dest_ip = route.dest_ip.clone();
    let rule = route.rule.clone();
    spawn_relay(
        &inner,
        stream,
        route,
        RelaySpec {
            peer,
            host,
            port,
            dest_ip,
            rule_override: Some(&rule),
            process_name: process,
        },
    );
    Ok(())
}

/// Best-effort attribution of a local loopback connection to its originating
/// process. Linux reads /proc/net/tcp* + /proc/*/fd; macOS shells out to lsof
/// with fixed arguments. Failure returns None (process block rules then fail
/// closed rather than bypassing).
async fn resolve_process(peer: SocketAddr, socks_port: i32, http_port: i32) -> Option<String> {
    let peer_port = peer.port() as u32;
    let server_port = if socks_port > 0 && socks_port <= 65535 {
        socks_port as u32
    } else {
        http_port as u32
    };
    let _ = server_port;
    #[cfg(target_os = "linux")]
    {
        let res = tokio::task::spawn_blocking(move || linux_resolve_process(peer_port))
            .await
            .ok()
            .flatten();
        if res.is_some() {
            return res;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let output = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::process::Command::new("/usr/sbin/lsof")
                .args(["-nP", "-iTCP", "-sTCP:ESTABLISHED", "-FpcPn"])
                .output(),
        )
        .await;
        if let Ok(Ok(out)) = output {
            let text = String::from_utf8_lossy(&out.stdout);
            let needle = format!(":{}", peer_port);
            let mut current_name = String::new();
            let mut matched_name: Option<String> = None;
            for line in text.lines() {
                if let Some(pid) = line.strip_prefix('p') {
                    let _ = pid;
                    current_name.clear();
                    matched_name = None;
                } else if let Some(name) = line.strip_prefix('c') {
                    current_name = name.trim().to_string();
                } else if let Some(n) = line.strip_prefix('n')
                    && n.contains(&needle)
                    && !current_name.is_empty()
                {
                    matched_name = Some(current_name.clone());
                }
            }
            if let Some(name) = matched_name {
                return Some(name);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_resolve_process(peer_port: u32) -> Option<String> {
    use std::fs;
    let mut inodes: Vec<String> = Vec::new();
    for file in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(data) = fs::read_to_string(file) else {
            continue;
        };
        for line in data.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            let local = cols[1];
            let state = cols[3];
            if state != "01" {
                continue;
            }
            let Some((_, lport)) = local.split_once(':') else {
                continue;
            };
            let Ok(port) = u32::from_str_radix(lport, 16) else {
                continue;
            };
            if port == peer_port {
                inodes.push(cols[9].to_string());
            }
        }
    }
    if inodes.is_empty() {
        return None;
    }
    let Ok(procs) = fs::read_dir("/proc") else {
        return None;
    };
    for ent in procs.flatten() {
        let name = ent.file_name();
        let s = name.to_string_lossy();
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let fd_dir = ent.path().join("fd");
        let Ok(fds) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path()) {
                let t = target.to_string_lossy();
                if let Some(inode) = t.strip_prefix("socket:[") {
                    let inode = inode.trim_end_matches(']');
                    if inodes.iter().any(|i| i == inode) {
                        let comm = fs::read_to_string(ent.path().join("comm")).ok()?;
                        return Some(comm.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Minimal Clash-compatible HTTP API (auth + connections/proxies/traffic)
// ---------------------------------------------------------------------------

async fn accept_clash(listener: TcpListener, inner: Arc<ProxyInner>, secret: String) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let inner = inner.clone();
                let secret = secret.clone();
                tokio::spawn(async move {
                    let _ = handle_clash(stream, inner, secret).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

async fn handle_clash(
    mut stream: TcpStream,
    inner: Arc<ProxyInner>,
    secret: String,
) -> Result<(), String> {
    let headers =
        match tokio::time::timeout(Duration::from_secs(10), read_http_headers(&mut stream)).await {
            Ok(Ok(h)) => h,
            _ => return Ok(()),
        };
    let request_line = headers.lines().next().unwrap_or("");
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        let _ = write_http_json(
            &mut stream,
            400,
            "Bad Request",
            "{\"message\":\"bad request\"}",
        )
        .await;
        return Ok(());
    }
    let (method, target) = (parts[0], parts[1]);
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    if !secret.is_empty() {
        let mut ok = false;
        for line in headers.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("authorization")
                && v.trim() == format!("Bearer {}", secret)
            {
                ok = true;
            }
        }
        if !ok {
            let _ = write_http_json(
                &mut stream,
                401,
                "Unauthorized",
                "{\"message\":\"unauthorized\"}",
            )
            .await;
            return Ok(());
        }
    }
    match (method, path) {
        ("GET", "/version") => {
            let body = format!("{{\"version\":\"{}\"}}", crate::VERSION);
            write_http_json(&mut stream, 200, "OK", &body).await?;
        }
        ("GET", "/traffic") => {
            let up = inner.traffic.up.load(Ordering::Relaxed);
            let down = inner.traffic.down.load(Ordering::Relaxed);
            let active = inner.conns.lock().unwrap().len();
            let body = format!("{{\"up\":{},\"down\":{},\"active\":{}}}", up, down, active);
            write_http_json(&mut stream, 200, "OK", &body).await?;
        }
        ("GET", "/connections") => {
            let up = inner.traffic.up.load(Ordering::Relaxed);
            let down = inner.traffic.down.load(Ordering::Relaxed);
            let conns_json: Vec<serde_json::Value> = {
                let conns = inner.conns.lock().unwrap();
                conns
                    .values()
                    .map(|c| {
                        serde_json::json!({
                            "id": c.id,
                            "metadata": {
                                "network": c.network,
                                "type": "tcp",
                                "sourceIP": c.source_ip,
                                "destinationIP": c.dest_ip,
                                "sourcePort": c.source_port,
                                "destinationPort": c.dest_port,
                                "host": c.dest_host,
                                "process": c.process,
                                "processPath": ""
                            },
                            "upload": c.upload.load(Ordering::Relaxed),
                            "download": c.download.load(Ordering::Relaxed),
                            "start": format_time(c.start),
                            "chains": c.chain,
                            "rule": c.rule
                        })
                    })
                    .collect()
            };
            let body = serde_json::json!({
                "downloadTotal": down,
                "uploadTotal": up,
                "connections": conns_json
            });
            write_http_json(&mut stream, 200, "OK", &body.to_string()).await?;
        }
        ("DELETE", p) if p.starts_with("/connections/") => {
            let id = &p["/connections/".len()..];
            let entry = { inner.conns.lock().unwrap().remove(id) };
            if let Some(entry) = entry
                && let Some(a) = entry.abort
            {
                a.abort();
            }
            let _ = stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
        }
        ("DELETE", "/connections") => {
            let entries: Vec<ConnMeta> = {
                let mut conns = inner.conns.lock().unwrap();
                let v: Vec<ConnMeta> = conns.values().cloned().collect();
                conns.clear();
                v
            };
            for e in entries {
                if let Some(a) = e.abort {
                    a.abort();
                }
            }
            let _ = stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
        }
        ("GET", "/proxies") => {
            let group = inner.state.group();
            let mut proxies = serde_json::Map::new();
            if !group.available {
                // Single-server: expose the lone outbound as "proxy".
                let delay = group.members.first().map(|m| m.delay).unwrap_or(0);
                proxies.insert(
                    "proxy".into(),
                    serde_json::json!({
                        "type": "Direct",
                        "name": "proxy",
                        "history": [{"time": now_rfc3339(), "delay": delay}]
                    }),
                );
            } else {
                let mut tags = vec!["auto".to_string()];
                let mut selector = serde_json::json!({
                    "type": "Selector",
                    "name": "proxy",
                    "now": if group.auto { "auto" } else { group.selected.as_str() },
                    "all": []
                });
                let mut auto_json = serde_json::json!({
                    "type": "URLTest",
                    "name": "auto",
                    "now": group.selected.as_str(),
                    "all": []
                });
                for m in &group.members {
                    tags.push(m.tag.clone());
                    let mut history = Vec::new();
                    if m.delay > 0 || !m.error.is_empty() {
                        let mut h = serde_json::Map::new();
                        h.insert("time".into(), serde_json::Value::String(now_rfc3339()));
                        h.insert(
                            "delay".into(),
                            serde_json::Value::Number(
                                (if m.delay > 0 { m.delay } else { 0 }).into(),
                            ),
                        );
                        if !m.error.is_empty() {
                            h.insert("error".into(), serde_json::Value::String(m.error.clone()));
                        }
                        history.push(serde_json::Value::Object(h));
                    }
                    proxies.insert(
                        m.tag.clone(),
                        serde_json::json!({
                            "type": "VLESS",
                            "name": m.name,
                            "history": history
                        }),
                    );
                }
                selector["all"] = serde_json::json!(tags);
                auto_json["all"] = serde_json::json!(
                    group
                        .members
                        .iter()
                        .map(|m| m.tag.clone())
                        .collect::<Vec<_>>()
                );
                proxies.insert("proxy".into(), selector);
                proxies.insert("auto".into(), auto_json);
            }
            let body = serde_json::json!({"proxies": proxies});
            write_http_json(&mut stream, 200, "OK", &body.to_string()).await?;
        }
        ("PUT", "/proxies/proxy") => {
            // Body follows header end; body length is small. Read what's in
            // the remaining header buffer isn't retained by read_http_headers,
            // so read Content-Length bytes from the stream.
            let len = headers
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            let mut body = vec![0u8; len.min(65536)];
            if !body.is_empty() {
                let _ = stream.read_exact(&mut body).await;
            }
            let val: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            let name = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match inner.state.select(name) {
                Ok(()) => {
                    let _ = stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
                Err(e) => {
                    let body = serde_json::json!({"message": e});
                    write_http_json(&mut stream, 400, "Bad Request", &body.to_string()).await?;
                }
            }
        }
        ("GET", p) if p.starts_with("/proxies/") && p.ends_with("/delay") => {
            let tag = &p["/proxies/".len()..p.len() - "/delay".len()];
            let links = inner.state.links();
            let idx = if links.len() == 1 {
                Some(0)
            } else {
                parse_tag_index(tag)
            };
            let Some(idx) = idx.filter(|i| *i < links.len()) else {
                let body = serde_json::json!({"message":"unknown proxy"});
                write_http_json(&mut stream, 404, "Not Found", &body.to_string()).await?;
                return Ok(());
            };
            let test_url = query
                .and_then(|q| {
                    q.split('&').find_map(|kv| {
                        let (k, v) = kv.split_once('=')?;
                        if k == "url" {
                            Some(percent_decode(v))
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_else(|| "https://www.gstatic.com/generate_204".into());
            let res = crate::failover::probe_link(
                inner.state.connector.clone(),
                &links[idx],
                &test_url,
                Duration::from_secs(5),
            )
            .await;
            if res.ok {
                let body = format!("{{\"delay\":{}}}", res.delay_ms.max(1));
                write_http_json(&mut stream, 200, "OK", &body).await?;
            } else {
                let body = serde_json::json!({"message": res.error});
                write_http_json(&mut stream, 504, "Gateway Timeout", &body.to_string()).await?;
            }
        }
        _ => {
            write_http_json(&mut stream, 404, "Not Found", "{\"message\":\"not found\"}").await?;
        }
    }
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&String::from_utf8_lossy(&b[i + 1..i + 3]), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        if b[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn write_http_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> Result<(), String> {
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        reason,
        body.len(),
        body
    );
    stream
        .write_all(resp.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream.shutdown().await;
    Ok(())
}
