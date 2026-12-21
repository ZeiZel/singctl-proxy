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

    // UDP ASSOCIATE is refused with command-not-supported (0x07), never leaked.
    let mut u = TcpStream::connect(("127.0.0.1", socks)).await.unwrap();
    u.write_all(&[5, 1, 0]).await.unwrap();
    let mut g = [0u8; 2];
    u.read_exact(&mut g).await.unwrap();
    u.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
    let mut rep = [0u8; 10];
    u.read_exact(&mut rep).await.unwrap();
    assert_eq!(&rep[..2], &[5, 7]);
    let mut eof = [0u8; 1];
    assert_eq!(u.read(&mut eof).await.unwrap(), 0);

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
    let dir = std::env::temp_dir().join(format!(
        "sg-mocksvc-{}-{}",
        std::process::id(),
        random_suffix()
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
    let mock = Arc::new(MockConnector::new(MockMode::Tcp));
    let svc = Service::open_with_connector(cfg, mock).expect("mock service open");
    assert_eq!(svc.mode_label(), "off");
    svc.set_mode("proxy")
        .await
        .expect("injected mock can enable proxy");
    assert_eq!(svc.mode_label(), "proxy");
    assert!(svc.proxy.is_running());
    assert_eq!(svc.proxy.ports(), (socks as i32, socks as i32 + 1));
    svc.set_mode("off").await.unwrap();
    assert_eq!(svc.mode_label(), "off");
    assert!(!svc.proxy.is_running());
    svc.shutdown().await;
    drop(svc);
    let _ = std::fs::remove_dir_all(&dir);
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
