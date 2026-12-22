use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use singctl::engine_bridge::{BoxStream, ConnectFuture, Connector};
use singctl::failover::{ProbeResult, RouteState, probe_link};
use singctl::firewall::Rule;
use singctl::logger::Logger;
use singctl::proxy::ProxyManager;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const L1: &str =
    "vless://4ce58870-27d3-489b-87a0-3109db4fb919@dead.example.com:443?security=tls#France 🇫🇷";
const L2: &str =
    "vless://4ce58870-27d3-489b-87a0-3109db4fb919@live.example.com:443?security=tls#Poland";
const L3: &str =
    "vless://4ce58870-27d3-489b-87a0-3109db4fb919@third.example.com:443?security=tls#Germany";

#[derive(Clone)]
enum MockMode {
    Tcp,
    Fail,
    ImmediateHttp(&'static [u8]),
    Pending,
    FailIfDead,
}

#[derive(Clone)]
struct MockConnector {
    mode: MockMode,
    calls: Arc<Mutex<Vec<(String, String, u16)>>>,
}

impl MockConnector {
    fn new(mode: MockMode) -> Self {
        Self {
            mode,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
    fn calls(&self) -> Vec<(String, String, u16)> {
        self.calls.lock().unwrap().clone()
    }
}

impl Connector for MockConnector {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture {
        let mode = self.mode.clone();
        let calls = self.calls.clone();
        Box::pin(async move {
            calls
                .lock()
                .unwrap()
                .push((link.clone(), host.clone(), port));
            match mode {
                MockMode::Fail => Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "mock tunnel refused",
                )),
                MockMode::FailIfDead => {
                    if link.contains("dead.example.com") {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionRefused,
                            "dead member",
                        ))
                    } else {
                        let addr = format!("{}:{}", host, port);
                        let s = TcpStream::connect(&addr).await?;
                        let _ = s.set_nodelay(true);
                        Ok(Box::new(s) as BoxStream)
                    }
                }
                MockMode::Tcp => {
                    let addr = format!("{}:{}", host, port);
                    let s = TcpStream::connect(&addr).await?;
                    let _ = s.set_nodelay(true);
                    Ok(Box::new(s) as BoxStream)
                }
                MockMode::ImmediateHttp(resp) => {
                    let (client, mut server) = tokio::io::duplex(2048);
                    tokio::spawn(async move {
                        let mut b = [0u8; 512];
                        let _ = server.read(&mut b).await;
                        let _ = server.write_all(resp).await;
                        let _ = server.shutdown().await;
                    });
                    Ok(Box::new(client) as BoxStream)
                }
                MockMode::Pending => {
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            }
        })
    }
}

struct EchoServer {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
}

async fn start_echo() -> EchoServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    EchoServer { addr, accepted }
}

fn free_ports(n: usize) -> Vec<u16> {
    let mut listeners = Vec::new();
    for _ in 0..n {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listeners.push(l);
    }
    listeners
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect()
}

async fn socks_connect(port: u16, dest: SocketAddr) -> Result<TcpStream, u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(&[5, 1, 0]).await.unwrap();
    let mut g = [0u8; 2];
    s.read_exact(&mut g).await.unwrap();
    assert_eq!(g, [5, 0]);
    let ip = match dest.ip() {
        std::net::IpAddr::V4(v4) => v4.octets(),
        _ => unreachable!(),
    };
    let mut req = vec![5, 1, 0, 1];
    req.extend_from_slice(&ip);
    req.extend_from_slice(&dest.port().to_be_bytes());
    s.write_all(&req).await.unwrap();
    let mut rep = [0u8; 10];
    s.read_exact(&mut rep).await.unwrap();
    assert_eq!(rep[0], 5);
    if rep[1] != 0 {
        return Err(rep[1]);
    }
    Ok(s)
}

async fn http_connect(port: u16, target: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("CONNECT {} HTTP/1.1\r\nHost: {}\r\n\r\n", target, target);
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).await.unwrap();
        buf.push(b[0]);
    }
    let head = String::from_utf8_lossy(&buf);
    assert!(head.starts_with("HTTP/1.1 200"), "got {head}");
    s
}

async fn read_until_closed(mut s: TcpStream) -> String {
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        match s.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn wait_for<F: Fn() -> bool>(f: F) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not reached");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socks_http_relay_connections_traffic_and_clash_api() {
    let echo = start_echo().await;
    let mock = MockConnector::new(MockMode::Tcp);
    let state = Arc::new(RouteState::new(Arc::new(mock.clone())));
    state.set_links(vec![L1.to_string()]);
    let logger = Arc::new(Logger::new(None, false));
    let mgr = ProxyManager::new(state.clone(), logger);
    let ports = free_ports(3);
    let (socks, http, clash) = (ports[0], ports[1], ports[2]);
    mgr.start(
        socks as i32,
        http as i32,
        Some((format!("127.0.0.1:{}", clash), "s3cret".into())),
    )
    .await
    .unwrap();
    assert!(mgr.is_running());

    // SOCKS5 CONNECT relay through the tunnel connector.
    let mut s = socks_connect(socks, echo.addr).await.unwrap();
    s.write_all(b"hello-socks").await.unwrap();
    let mut buf = [0u8; 11];
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello-socks");
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 1);
    let calls = mock.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, L1);
    assert_eq!(calls[0].1, "127.0.0.1");
    assert_eq!(calls[0].2, echo.addr.port());

    wait_for(|| mgr.active_connections().len() == 1).await;
    let rows = mgr.active_connections();
    assert_eq!(rows[0].host, "127.0.0.1");
    assert_eq!(rows[0].chain, vec!["proxy".to_string()]);
    assert_eq!(rows[0].rule, "final");
    let id = rows[0].id.clone();
    wait_for(|| mgr.traffic().0 >= 11 && mgr.traffic().1 >= 11).await;
    let payload = mgr.connections_payload(true, true);
    assert_eq!(payload.state, "active");
    assert_eq!(payload.rows.as_ref().unwrap().len(), 1);
    assert_eq!(payload.apps.as_ref().unwrap().len(), 1);
    assert_eq!(payload.apps.as_ref().unwrap()[0].app, "?");
    assert_eq!(payload.dests.as_ref().unwrap()[0].host, "127.0.0.1");
    assert_eq!(mgr.connections_payload(false, true).state, "no_mode");
    assert_eq!(mgr.connections_payload(true, false).state, "api_disabled");
    assert!(mgr.connections_payload(false, true).rows.is_none());
    assert!(mgr.connections_payload(true, false).apps.is_none());

    // Clash API auth and endpoints.
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", clash);
    let r = client
        .get(format!("{}/version", base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
    let r = client
        .get(format!("{}/version", base))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let v: serde_json::Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert!(v["version"].as_str().unwrap().starts_with("1.18"));
    let r = client
        .get(format!("{}/connections", base))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    let cj: serde_json::Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert_eq!(cj["connections"][0]["id"], id);
    assert!(cj["uploadTotal"].as_i64().unwrap() >= 11);
    let r = client
        .get(format!("{}/traffic?once=1", base))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    let tj: serde_json::Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert!(tj["up"].as_i64().unwrap() >= 11);
    assert_eq!(tj["active"], 1);
    let r = client
        .get(format!("{}/proxies", base))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    let pj: serde_json::Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert!(pj["proxies"]["proxy"].is_object());

    // DELETE /connections/{id} closes the active relay.
    let r = client
        .delete(format!("{}/connections/{}", base, id))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 204);
    wait_for(|| mgr.active_connections().is_empty()).await;

    // HTTP CONNECT relay.
    let mut h = http_connect(http, echo.addr).await;
    h.write_all(b"ping-http").await.unwrap();
    let mut hb = [0u8; 9];
    h.read_exact(&mut hb).await.unwrap();
    assert_eq!(&hb, b"ping-http");
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 2);
    wait_for(|| mgr.active_connections().len() == 1).await;
    let id2 = mgr.active_connections()[0].id.clone();
    mgr.close_connection(&id2).unwrap();
    wait_for(|| mgr.active_connections().is_empty()).await;
    assert!(mgr.close_connection(&id2).is_err());

    // Plain HTTP proxy request (absolute-form) is forwarded through the
    // tunnel with an origin-form request line; Proxy-* headers are stripped.
    let mut p = TcpStream::connect(("127.0.0.1", http)).await.unwrap();
    let plain_req = format!(
        "GET http://{}/hello?x=1 HTTP/1.1\r\nHost: {}\r\nX-Test: yes\r\nProxy-Connection: keep-alive\r\n\r\n",
        echo.addr, echo.addr
    );
    p.write_all(plain_req.as_bytes()).await.unwrap();
    let mut echoed = Vec::new();
    let mut one = [0u8; 1];
    while !echoed.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(2), p.read(&mut one))
            .await
            .expect("plain proxy read timeout")
            .unwrap();
        assert_eq!(n, 1);
        echoed.push(one[0]);
    }
    let echoed = String::from_utf8_lossy(&echoed);
    assert!(
        echoed.starts_with("GET /hello?x=1 HTTP/1.1\r\n"),
        "{echoed}"
    );
    assert!(echoed.contains("X-Test: yes"), "{echoed}");
    assert!(!echoed.contains("Proxy-Connection"), "{echoed}");
    assert!(!echoed.contains("http://"), "{echoed}");
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 3);
    wait_for(|| mgr.active_connections().len() == 1).await;
    assert_eq!(mgr.active_connections()[0].rule, "final");
    drop(p);
    wait_for(|| mgr.active_connections().is_empty()).await;

    // Origin-form non-CONNECT HTTP method is refused explicitly.
    let mut g = TcpStream::connect(("127.0.0.1", http)).await.unwrap();
    g.write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
        .await
        .unwrap();
    let resp = read_until_closed(g).await;
    assert!(resp.contains("405"), "{resp}");
    assert!(resp.contains("only HTTP CONNECT"), "{resp}");

    // Idle state after closing connections.
    let idle = mgr.connections_payload(true, true);
    assert_eq!(idle.state, "idle");
    assert_eq!(idle.rows.unwrap().len(), 0);
    assert!(idle.apps.is_none());

    // BIND is refused with command-not-supported (0x07), never leaked.
    let mut b = TcpStream::connect(("127.0.0.1", socks)).await.unwrap();
    b.write_all(&[5, 1, 0]).await.unwrap();
    let mut g = [0u8; 2];
    b.read_exact(&mut g).await.unwrap();
    b.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
    let mut rep = [0u8; 10];
    b.read_exact(&mut rep).await.unwrap();
    assert_eq!(&rep[..2], &[5, 7]);
    let mut eof = [0u8; 1];
    assert_eq!(b.read(&mut eof).await.unwrap(), 0);

    // Stop closes listeners and registries.
    mgr.stop();
    wait_for(|| !mgr.is_running()).await;
    assert!(TcpStream::connect(("127.0.0.1", socks)).await.is_err());
    assert!(mgr.traffic() == (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fail_closed_no_direct_leak_and_firewall_rules_enforced() {
    let echo = start_echo().await;
    let mock = MockConnector::new(MockMode::Fail);
    let state = Arc::new(RouteState::new(Arc::new(mock.clone())));
    state.set_links(vec![L1.to_string()]);
    let logger = Arc::new(Logger::new(None, false));
    let mgr = ProxyManager::new(state.clone(), logger);
    let ports = free_ports(2);
    mgr.start(ports[0] as i32, ports[1] as i32, None)
        .await
        .unwrap();

    // Tunnel failure: SOCKS general failure and HTTP 502, no direct egress.
    let err = socks_connect(ports[0], echo.addr).await.err().unwrap();
    assert_eq!(err, 0x01);
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 0);
    let mut h = TcpStream::connect(("127.0.0.1", ports[1])).await.unwrap();
    h.write_all(format!("CONNECT {} HTTP/1.1\r\n\r\n", echo.addr).as_bytes())
        .await
        .unwrap();
    let resp = read_until_closed(h).await;
    assert!(resp.contains("502"), "{resp}");
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 0);
    let calls_before = mock.calls().len();

    // No links loaded: fail closed too.
    state.set_links(vec![]);
    let err = socks_connect(ports[0], echo.addr).await.err().unwrap();
    assert_eq!(err, 0x01);
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(mock.calls().len(), calls_before);

    // Firewall block wins before dialing and returns not-allowed (0x02).
    state.set_links(vec![L1.to_string()]);
    state.set_firewall_rules(vec![Rule {
        id: "b1".into(),
        action: "block".into(),
        domain: "127.0.0.1".into(),
        cidr: String::new(),
        process: String::new(),
        extra: Default::default(),
    }]);
    let err = socks_connect(ports[0], echo.addr).await.err().unwrap();
    assert_eq!(err, 0x02);
    assert_eq!(mock.calls().len(), calls_before);
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 0);

    // HTTP blocked -> 403.
    let mut h = TcpStream::connect(("127.0.0.1", ports[1])).await.unwrap();
    h.write_all(format!("CONNECT {} HTTP/1.1\r\n\r\n", echo.addr).as_bytes())
        .await
        .unwrap();
    let resp = read_until_closed(h).await;
    assert!(resp.contains("403"), "{resp}");
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 0);

    // Firewall allow CIDR explicitly bypasses the tunnel (direct connect).
    state.set_firewall_rules(vec![Rule {
        id: "a1".into(),
        action: "allow".into(),
        domain: String::new(),
        cidr: "127.0.0.1/32".into(),
        process: String::new(),
        extra: Default::default(),
    }]);
    let calls_before_allow = mock.calls().len();
    let mut s = socks_connect(ports[0], echo.addr).await.unwrap();
    s.write_all(b"direct-allow").await.unwrap();
    let mut b = [0u8; 12];
    s.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"direct-allow");
    assert_eq!(mock.calls().len(), calls_before_allow);
    assert_eq!(echo.accepted.load(Ordering::SeqCst), 1);
    wait_for(|| mgr.active_connections().len() == 1).await;
    assert_eq!(mgr.active_connections()[0].rule, "firewall:allow");
    assert_eq!(
        mgr.active_connections()[0].chain,
        vec!["direct".to_string()]
    );
    mgr.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_manual_selection_probes_hysteresis_and_timeout() {
    let echo = start_echo().await;
    let mock = MockConnector::new(MockMode::FailIfDead);
    let state = Arc::new(RouteState::new(Arc::new(mock.clone())));
    state.set_links(vec![L1.to_string(), L2.to_string(), L3.to_string()]);
    let group = state.group();
    assert!(group.available && group.auto);
    assert_eq!(group.members.len(), 3);
    assert_eq!(group.members[0].tag, "proxy-0");
    assert_eq!(group.members[0].name, "France 🇫🇷");
    assert_eq!(group.members[2].name, "Germany");

    // Auto tries dead member first, fails over to live without direct fallback.
    let (mut stream, tag) = state
        .connect_through("127.0.0.1", echo.addr.port())
        .await
        .unwrap();
    stream.write_all(b"failover").await.unwrap();
    let mut b = [0u8; 8];
    stream.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"failover");
    assert_eq!(tag, "proxy-1");
    let calls = mock.calls();
    assert!(calls[0].0.contains("dead.example.com"));
    assert!(calls[1].0.contains("live.example.com"));

    // Manual pin to the dead member fails closed (no fallback to live).
    state.select("proxy-0").unwrap();
    let res = state.connect_through("127.0.0.1", echo.addr.port()).await;
    assert!(res.is_err());
    assert!(res.err().unwrap().contains("refusing direct fallback"));
    let g = state.group();
    assert!(!g.auto);
    assert_eq!(g.selected, "proxy-0");
    assert!(state.select("auto").is_ok());
    assert!(state.group().auto);
    assert!(state.select("proxy-9").unwrap_err().contains("proxy-0"));
    state.set_links(vec![L1.to_string()]);
    assert!(state.select("auto").is_err());
    assert!(!state.group().available);
    state.set_links(vec![L1.to_string(), L2.to_string()]);

    // Probe: fast response (<1ms) has delay_ms>=1 and no error; timeout has
    // delay_ms=0 and a "timeout" error — the two are distinguishable.
    let fast_mock = MockConnector::new(MockMode::ImmediateHttp(b"HTTP/1.1 204 No Content\r\n\r\n"));
    let fast = probe_link(
        Arc::new(fast_mock),
        L2,
        "http://probe.example/generate_204",
        Duration::from_secs(1),
    )
    .await;
    assert!(fast.ok);
    assert!(fast.delay_ms >= 1);
    assert!(fast.error.is_empty());
    let pending_mock = MockConnector::new(MockMode::Pending);
    let timed_out = probe_link(
        Arc::new(pending_mock),
        L2,
        "http://probe.example/generate_204",
        Duration::from_millis(80),
    )
    .await;
    assert!(!timed_out.ok);
    assert_eq!(timed_out.delay_ms, 0);
    assert!(timed_out.error.contains("timeout"), "{}", timed_out.error);

    // Hysteresis: a faster candidate only takes over when it beats the
    // current member by more than tolerance (50ms).
    state.apply_probe(
        0,
        ProbeResult {
            ok: true,
            delay_ms: 100,
            delay_us: 100_000,
            error: String::new(),
            at: None,
        },
        50,
    );
    assert_eq!(state.group().selected, "proxy-0");
    state.apply_probe(
        1,
        ProbeResult {
            ok: true,
            delay_ms: 80,
            delay_us: 80_000,
            error: String::new(),
            at: None,
        },
        50,
    );
    assert_eq!(state.group().selected, "proxy-0");
    assert_eq!(state.group().members[1].delay, 80);
    state.apply_probe(
        1,
        ProbeResult {
            ok: true,
            delay_ms: 30,
            delay_us: 30_000,
            error: String::new(),
            at: None,
        },
        50,
    );
    assert_eq!(state.group().selected, "proxy-1");
    state.apply_probe(
        1,
        ProbeResult {
            ok: false,
            delay_ms: 0,
            delay_us: 0,
            error: "timeout after 5000ms".into(),
            at: None,
        },
        50,
    );
    let g = state.group();
    assert_eq!(g.selected, "proxy-0");
    assert_eq!(g.members[1].delay, 0);
    assert!(g.members[1].error.contains("timeout"));

    // Generation changes on profile updates so stale probes can be discarded.
    let before = state.generation();
    state.set_links(vec![L1.to_string(), L3.to_string()]);
    assert!(state.generation() > before);
}

#[cfg(not(feature = "engine"))]
#[tokio::test]
async fn system_connector_without_engine_fails_closed() {
    use singctl::engine_bridge::{Connector, ENGINE_UNAVAILABLE_MESSAGE, SystemConnector};
    let err = SystemConnector
        .connect(
            "vless://4ce58870-27d3-489b-87a0-3109db4fb919@example.com:443?security=tls".to_string(),
            "127.0.0.1".to_string(),
            1,
        )
        .await
        .err()
        .expect("missing engine must fail before any network dial");
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("protocol engine unavailable"));
    assert!(err.to_string().contains("fail closed"));
    assert_eq!(err.to_string(), ENGINE_UNAVAILABLE_MESSAGE);
}

fn free_socks_port_for_service() -> u16 {
    for _ in 0..200 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        if p >= 65534 {
            continue;
        }
        if std::net::TcpListener::bind(("127.0.0.1", p + 1)).is_ok() {
            return p;
        }
    }
    panic!("no consecutive free loopback ports");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_with_explicit_mock_connector_enables_proxy_mode_lifecycle() {
    use singctl::service::{Service, ServiceConfig};
    let mock = Arc::new(MockConnector::new(MockMode::Tcp));
    let mut last_err = String::new();
    for attempt in 0..20 {
        let base = std::fs::canonicalize("/tmp").ok().unwrap_or_else(|| {
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir())
        });
        let dir = base.join(format!(
            "sg-mocksvc-{}-{}-{}",
            std::process::id(),
            random_suffix(),
            attempt
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socks = free_socks_port_for_service();
        let cfg = ServiceConfig {
            config_dir: dir.clone(),
            initial_link: L2.to_string(),
            no_save: true,
            socks_port: socks as i32,
            no_clash_api: true,
            clash_api: String::new(),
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
        let svc = match Service::open_with_connector(cfg, mock.clone()) {
            Ok(svc) => svc,
            Err(e) => {
                last_err = e;
                let _ = std::fs::remove_dir_all(&dir);
                continue;
            }
        };
        assert_eq!(svc.mode_label(), "off");
        match svc.set_mode("proxy").await {
            Ok(()) => {
                assert_eq!(svc.mode_label(), "proxy");
                assert!(svc.proxy.is_running());
                assert_eq!(svc.proxy.ports(), (socks as i32, socks as i32 + 1));
                svc.set_mode("off").await.unwrap();
                assert_eq!(svc.mode_label(), "off");
                assert!(!svc.proxy.is_running());
                svc.shutdown().await;
                drop(svc);
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => {
                last_err = e;
                svc.shutdown().await;
                drop(svc);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
    panic!("injected mock service could not bind a free loopback port: {last_err}");
}

fn random_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socks_udp_direct_allow_ipv6_loopback_uses_matching_socket_family() {
    use tokio::net::UdpSocket;
    // Explicit firewall allow of an IPv6 loopback destination must bind the
    // IPv6 loopback family, not 127.0.0.1 (the previous behavior failed or
    // leaked the wrong family for non-loopback IPv4/IPv6).
    let Ok(echo) = UdpSocket::bind("[::1]:0").await else {
        return; // host has IPv6 loopback disabled; unit test still checks mapping
    };
    let echo_addr = echo.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = echo.recv_from(&mut buf).await {
            let _ = echo.send_to(&buf[..n], from).await;
        }
    });
    let mock = MockConnector::new(MockMode::Tcp);
    let state = Arc::new(RouteState::new(Arc::new(mock.clone())));
    state.set_links(vec![L1.to_string()]);
    state.set_firewall_rules(vec![Rule {
        id: "allow-v6".into(),
        action: "allow".into(),
        domain: String::new(),
        cidr: "::1/128".into(),
        process: String::new(),
        extra: Default::default(),
    }]);
    let logger = Arc::new(Logger::new(None, false));
    let mgr = ProxyManager::new(state, logger);
    let ports = free_ports(2);
    mgr.start(ports[0] as i32, ports[1] as i32, None)
        .await
        .unwrap();
    let mut ctrl = TcpStream::connect(("127.0.0.1", ports[0])).await.unwrap();
    ctrl.write_all(&[5, 1, 0]).await.unwrap();
    let mut g = [0u8; 2];
    ctrl.read_exact(&mut g).await.unwrap();
    assert_eq!(g, [5, 0]);
    ctrl.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0])
        .await
        .unwrap();
    let mut rep = [0u8; 10];
    ctrl.read_exact(&mut rep).await.unwrap();
    assert_eq!(&rep[..2], &[5, 0]);
    let relay = std::net::SocketAddr::from((
        [rep[4], rep[5], rep[6], rep[7]],
        u16::from_be_bytes([rep[8], rep[9]]),
    ));
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut pkt = vec![0, 0, 0, 4];
    pkt.extend_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
    pkt.extend_from_slice(&echo_addr.port().to_be_bytes());
    pkt.extend_from_slice(b"v6-direct");
    client.send_to(&pkt, relay).await.unwrap();
    let mut buf = [0u8; 512];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
        .await
        .expect("IPv6 direct UDP response timeout")
        .unwrap();
    assert_eq!(&buf[..4], &[0, 0, 0, 4]);
    assert_eq!(&buf[4..20], &std::net::Ipv6Addr::LOCALHOST.octets());
    assert_eq!(u16::from_be_bytes([buf[20], buf[21]]), echo_addr.port());
    assert_eq!(&buf[22..n], b"v6-direct");
    assert!(
        mock.calls().is_empty(),
        "explicit allow must not dial tunnel"
    );
    mgr.stop();
}

#[cfg(feature = "engine")]
mod real_engine_loopback {
    use super::*;
    use singctl::engine_bridge::SystemConnector;
    use std::net::Ipv6Addr;
    use tokio::net::UdpSocket;

    const UUID: &str = "4ce58870-27d3-489b-87a0-3109db4fb919";
    type VlessObs = Arc<Mutex<Vec<(String, u16, u8)>>>;

    async fn read_n<S: tokio::io::AsyncRead + Unpin>(
        s: &mut S,
        n: usize,
    ) -> std::io::Result<Vec<u8>> {
        let mut v = vec![0u8; n];
        s.read_exact(&mut v).await?;
        Ok(v)
    }

    async fn read_vless_request<S: tokio::io::AsyncRead + Unpin>(
        s: &mut S,
    ) -> std::io::Result<(String, u16, u8)> {
        let version = s.read_u8().await?;
        if version != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "bad vless version",
            ));
        }
        let mut uuid = [0u8; 16];
        s.read_exact(&mut uuid).await?;
        let expected = [
            0x4c, 0xe5, 0x88, 0x70, 0x27, 0xd3, 0x48, 0x9b, 0x87, 0xa0, 0x31, 0x09, 0xdb, 0x4f,
            0xb9, 0x19,
        ];
        if uuid != expected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "wrong uuid",
            ));
        }
        let addons_len = s.read_u8().await? as usize;
        if addons_len > 0 {
            let _ = read_n(s, addons_len).await?;
        }
        let cmd = s.read_u8().await?;
        let port = s.read_u16().await?;
        let atyp = s.read_u8().await?;
        let host = match atyp {
            1 => {
                let o = read_n(s, 4).await?;
                format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
            }
            2 => {
                let len = s.read_u8().await? as usize;
                let d = read_n(s, len).await?;
                String::from_utf8_lossy(&d).into_owned()
            }
            3 => {
                let o = read_n(s, 16).await?;
                let mut arr = [0u8; 16];
                arr.copy_from_slice(&o);
                Ipv6Addr::from(arr).to_string()
            }
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "bad atyp",
                ));
            }
        };
        Ok((host, port, cmd))
    }

    async fn handle_vless(mut sock: TcpStream, obs: VlessObs) {
        let Ok((host, port, cmd)) = read_vless_request(&mut sock).await else {
            return;
        };
        obs.lock().unwrap().push((host.clone(), port, cmd));
        if cmd == 1 {
            let Ok(mut target) = TcpStream::connect((host.as_str(), port)).await else {
                return;
            };
            if sock.write_all(&[0, 0]).await.is_err() {
                return;
            }
            let _ = sock.flush().await;
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut target).await;
        } else if cmd == 2 {
            // VLESS UDP-over-TCP: response header [0,0] then length-prefixed
            // datagrams. Synthesise a DNS-tunnel answer for the synthetic
            // domain so the test proves the unresolved name reached the tunnel
            // server without local DNS or direct egress.
            if sock.write_all(&[0, 0]).await.is_err() {
                return;
            }
            let _ = sock.flush().await;
            loop {
                let mut len = [0u8; 2];
                if sock.read_exact(&mut len).await.is_err() {
                    break;
                }
                let n = u16::from_be_bytes(len) as usize;
                let mut data = vec![0u8; n];
                if sock.read_exact(&mut data).await.is_err() {
                    break;
                }
                let mut answer = if host == "dns.example.test" && port == 53 {
                    b"DNS-ANSWER:".to_vec()
                } else {
                    Vec::new()
                };
                answer.extend_from_slice(&data);
                let mut frame = (answer.len() as u16).to_be_bytes().to_vec();
                frame.extend_from_slice(&answer);
                if sock.write_all(&frame).await.is_err() {
                    break;
                }
                let _ = sock.flush().await;
            }
        }
    }

    async fn start_vless_server() -> (u16, VlessObs, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let obs: VlessObs = Arc::new(Mutex::new(Vec::new()));
        let obs_task = obs.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let obs = obs_task.clone();
                tokio::spawn(async move {
                    handle_vless(sock, obs).await;
                });
            }
        });
        (port, obs, handle)
    }

    fn vless_link(port: u16) -> String {
        format!("vless://{UUID}@127.0.0.1:{port}?type=tcp#Loopback")
    }

    fn encode_domain_packet(host: &str, port: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 3];
        out.push(host.len() as u8);
        out.extend_from_slice(host.as_bytes());
        out.extend_from_slice(&port.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn decode_domain_packet(data: &[u8]) -> (String, u16, Vec<u8>) {
        assert_eq!(&data[..4], &[0, 0, 0, 3]);
        let len = data[4] as usize;
        let host = String::from_utf8(data[5..5 + len].to_vec()).unwrap();
        let port = u16::from_be_bytes([data[5 + len], data[6 + len]]);
        (host, port, data[7 + len..].to_vec())
    }

    async fn udp_associate(socks_port: u16) -> (TcpStream, std::net::SocketAddr) {
        let mut ctrl = TcpStream::connect(("127.0.0.1", socks_port)).await.unwrap();
        ctrl.write_all(&[5, 1, 0]).await.unwrap();
        let mut greeting = [0u8; 2];
        ctrl.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 0]);
        ctrl.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut rep = [0u8; 10];
        ctrl.read_exact(&mut rep).await.unwrap();
        assert_eq!(&rep[..2], &[5, 0], "UDP ASSOCIATE failed: {rep:?}");
        assert_eq!(rep[3], 1);
        let relay = std::net::SocketAddr::from((
            [rep[4], rep[5], rep[6], rep[7]],
            u16::from_be_bytes([rep[8], rep[9]]),
        ));
        (ctrl, relay)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_engine_socks_tcp_and_udp_dns_through_vless_loopback() {
        let echo = start_echo().await;
        let (vless_port, obs, server) = start_vless_server().await;
        let link = vless_link(vless_port);
        let state = Arc::new(RouteState::new(Arc::new(SystemConnector)));
        state.set_links(vec![link]);
        let logger = Arc::new(Logger::new(None, false));
        let mgr = ProxyManager::new(state, logger);
        let ports = free_ports(2);
        mgr.start(ports[0] as i32, ports[1] as i32, None)
            .await
            .unwrap();

        // SOCKS5 CONNECT through real engine VLESS client to loopback echo.
        let mut s = socks_connect(ports[0], echo.addr).await.unwrap();
        s.write_all(b"real-engine-tcp").await.unwrap();
        let mut buf = [0u8; 15];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"real-engine-tcp");
        drop(s);
        assert_eq!(echo.accepted.load(Ordering::SeqCst), 1);
        assert!(
            obs.lock()
                .unwrap()
                .iter()
                .any(|(h, p, c)| h == "127.0.0.1" && *p == echo.addr.port() && *c == 1),
            "VLESS server did not see TCP request: {:?}",
            *obs.lock().unwrap()
        );

        // SOCKS5 UDP ASSOCIATE with a domain destination: the DNS name must
        // be sent unresolved through the tunnel (VLESS cmd=2 to dns.example.test:53).
        let (ctrl, relay) = udp_associate(ports[0]).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let query = b"\x12\x34\x01\x00query";
        let packet = encode_domain_packet("dns.example.test", 53, query);
        client.send_to(&packet, relay).await.unwrap();
        let mut rbuf = vec![0u8; 65535];
        let (n, from) = tokio::time::timeout(Duration::from_secs(4), client.recv_from(&mut rbuf))
            .await
            .expect("UDP relay response timeout")
            .unwrap();
        assert_eq!(from, relay);
        let (host, port, payload) = decode_domain_packet(&rbuf[..n]);
        assert_eq!(host, "dns.example.test");
        assert_eq!(port, 53);
        assert_eq!(payload, b"DNS-ANSWER:\x12\x34\x01\x00query");
        assert!(
            obs.lock()
                .unwrap()
                .iter()
                .any(|(h, p, c)| h == "dns.example.test" && *p == 53 && *c == 2),
            "VLESS server did not receive unresolved DNS tunnel request: {:?}",
            *obs.lock().unwrap()
        );
        // A second datagram on the same association is sent immediately (no
        // idle-response stall) and keeps the unresolved tunnelled DNS path.
        let query2 = b"second-query";
        let packet2 = encode_domain_packet("dns.example.test", 53, query2);
        client.send_to(&packet2, relay).await.unwrap();
        let (n2, _) = tokio::time::timeout(Duration::from_secs(4), client.recv_from(&mut rbuf))
            .await
            .expect("second UDP relay response timeout")
            .unwrap();
        let (host2, port2, payload2) = decode_domain_packet(&rbuf[..n2]);
        assert_eq!((host2.as_str(), port2), ("dns.example.test", 53));
        assert_eq!(payload2, b"DNS-ANSWER:second-query");
        // Control connection close tears down the UDP association.
        drop(ctrl);
        wait_for(|| mgr.active_connections().is_empty()).await;
        mgr.stop();
        server.abort();
    }

    #[tokio::test]
    async fn system_connector_unsupported_udp_feature_fails_closed() {
        // VLESS XTLS Vision flow is unsupported for UDP; the error must be
        // explicit and unsupported, never a direct UDP fallback.
        let err = SystemConnector
            .connect_udp(
                "vless://4ce58870-27d3-489b-87a0-3109db4fb919@127.0.0.1:1?type=tcp&flow=xtls-rprx-vision#a"
                    .to_string(),
                "dns.example.test".to_string(),
                53,
            )
            .await
            .err()
            .expect("unsupported UDP feature must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported, "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("flow") || msg.contains("UDP"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn socks_udp_unsupported_connector_fails_closed_without_direct_leak() {
        // Destination UDP echo on loopback: if the proxy leaked directly, it
        // would receive something. The mock connector does not implement UDP
        // relay, so the association must fail closed.
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let mock = MockConnector::new(MockMode::Tcp);
        let state = Arc::new(RouteState::new(Arc::new(mock)));
        state.set_links(vec![L1.to_string()]);
        let logger = Arc::new(Logger::new(None, false));
        let mgr = ProxyManager::new(state, logger);
        let ports = free_ports(2);
        mgr.start(ports[0] as i32, ports[1] as i32, None)
            .await
            .unwrap();
        let (_ctrl, relay) = udp_associate(ports[0]).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ip = match target_addr.ip() {
            std::net::IpAddr::V4(v4) => v4.octets(),
            _ => unreachable!(),
        };
        let mut pkt = vec![0, 0, 0, 1];
        pkt.extend_from_slice(&ip);
        pkt.extend_from_slice(&target_addr.port().to_be_bytes());
        pkt.extend_from_slice(b"no-leak");
        client.send_to(&pkt, relay).await.unwrap();
        let mut buf = [0u8; 256];
        let relayed = tokio::time::timeout(Duration::from_millis(400), client.recv_from(&mut buf))
            .await
            .is_ok();
        assert!(!relayed, "unsupported UDP relay must not return a response");
        let direct = tokio::time::timeout(Duration::from_millis(300), target.recv_from(&mut buf))
            .await
            .is_ok();
        assert!(!direct, "unsupported UDP relay must not leak direct egress");
        mgr.stop();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn service_with_real_engine_proxy_lifecycle_and_network_reset() {
        use singctl::service::{Service, ServiceConfig};
        let echo = start_echo().await;
        let (vless_port, _obs, server) = start_vless_server().await;
        let link = vless_link(vless_port);
        let mut last_err = String::new();
        for attempt in 0..20 {
            let base = std::fs::canonicalize("/tmp").ok().unwrap_or_else(|| {
                std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir())
            });
            let dir = base.join(format!(
                "sg-realsvc-{}-{}-{}",
                std::process::id(),
                random_suffix(),
                attempt
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let socks = free_socks_port_for_service();
            let cfg = ServiceConfig {
                config_dir: dir.clone(),
                initial_link: link.clone(),
                no_save: true,
                socks_port: socks as i32,
                no_clash_api: true,
                clash_api: String::new(),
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
            let svc = match Service::open(cfg) {
                Ok(svc) => svc,
                Err(e) => {
                    last_err = e;
                    let _ = std::fs::remove_dir_all(&dir);
                    continue;
                }
            };
            assert_eq!(svc.mode_label(), "off");
            match svc.set_mode("proxy").await {
                Ok(()) => {
                    assert_eq!(svc.mode_label(), "proxy");
                    assert!(svc.proxy.is_running());
                    let mut s = socks_connect(socks, echo.addr).await.unwrap();
                    s.write_all(b"service-real").await.unwrap();
                    let mut b = [0u8; 12];
                    s.read_exact(&mut b).await.unwrap();
                    assert_eq!(&b, b"service-real");
                    wait_for(|| svc.proxy.active_connections().len() == 1).await;
                    let gen0 = singctl::engine_bridge::network_generation();
                    let route_gen0 = svc.route.generation();
                    let got = svc.handle_network_change("interface test0");
                    assert!(got > gen0, "engine generation must advance");
                    assert!(svc.route.generation() > route_gen0);
                    wait_for(|| svc.proxy.active_connections().is_empty()).await;
                    // New connections work after reset using the new generation.
                    let mut s2 = socks_connect(socks, echo.addr).await.unwrap();
                    s2.write_all(b"after-reset!").await.unwrap();
                    let mut b2 = [0u8; 12];
                    s2.read_exact(&mut b2).await.unwrap();
                    assert_eq!(&b2, b"after-reset!");
                    // Active connections are reset when the network changes.
                    wait_for(|| svc.proxy.active_connections().len() == 1).await;
                    svc.handle_network_change("wake");
                    wait_for(|| svc.proxy.active_connections().is_empty()).await;
                    svc.set_mode("off").await.unwrap();
                    assert_eq!(svc.mode_label(), "off");
                    assert!(!svc.proxy.is_running());
                    svc.shutdown().await;
                    drop(svc);
                    let _ = std::fs::remove_dir_all(&dir);
                    server.abort();
                    return;
                }
                Err(e) => {
                    last_err = e;
                    svc.shutdown().await;
                    drop(svc);
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        server.abort();
        panic!("real engine service could not bind a free loopback port: {last_err}");
    }
}
