use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use singctl_engine::egress::{Egress, EgressEntry};
use singctl_engine::network::{NetworkEvent, network_generation, notify_network_change};
use singctl_engine::urltest::{
    ProbeResult, URLTestGroup, URLTestParams, clamp_latency, probe_link_inner,
};

const UUID: &str = "4ce58870-27d3-489b-87a0-3109db4fb919";

fn vless_link(port: u16) -> String {
    format!("vless://{UUID}@127.0.0.1:{port}?type=tcp#node")
}

#[tokio::test]
async fn urltest_probe_success_through_local_vless_and_timeout_distinguished() {
    // Success server: completes VLESS handshake and answers the HTTP probe.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut version = [0u8; 1];
        sock.read_exact(&mut version).await.unwrap();
        let mut uuid = [0u8; 16];
        sock.read_exact(&mut uuid).await.unwrap();
        let mut addons = [0u8; 1];
        sock.read_exact(&mut addons).await.unwrap();
        let mut cmd = [0u8; 1];
        sock.read_exact(&mut cmd).await.unwrap();
        let mut port_b = [0u8; 2];
        sock.read_exact(&mut port_b).await.unwrap();
        let mut atyp = [0u8; 1];
        sock.read_exact(&mut atyp).await.unwrap();
        assert_eq!(atyp[0], 2);
        let mut len = [0u8; 1];
        sock.read_exact(&mut len).await.unwrap();
        let mut domain = vec![0u8; len[0] as usize];
        sock.read_exact(&mut domain).await.unwrap();
        assert_eq!(u16::from_be_bytes(port_b), 8080);
        assert_eq!(&domain, b"example.test");
        sock.write_all(&[0, 0]).await.unwrap();
        let mut buf = [0u8; 2048];
        let n = sock.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]);
        assert!(req.starts_with("GET /generate_204 "), "{req}");
        sock.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        sock.flush().await.unwrap();
    });
    let link = vless_link(port);
    let res = probe_link_inner(
        &link,
        "http://example.test:8080/generate_204",
        Duration::from_secs(3),
        None,
    )
    .await;
    assert!(res.is_success(), "{res:?}");
    let latency = res.latency_ms.unwrap();
    assert!((1..=65535).contains(&latency));
    assert!(!res.is_timeout());
    server.await.unwrap();

    // Timeout: server accepts and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hold = tokio::spawn(async move {
        let (_sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let link = vless_link(port);
    let res = probe_link_inner(
        &link,
        "http://example.test:8080/generate_204",
        Duration::from_millis(250),
        None,
    )
    .await;
    assert!(res.is_timeout(), "{res:?}");
    assert_eq!(res.latency_ms, None);
    assert!(!res.is_success());
    hold.abort();

    // Closed port is an ordinary error, not timeout.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = listener.local_addr().unwrap().port();
    drop(listener);
    let link = vless_link(dead_port);
    let res = probe_link_inner(
        &link,
        "http://example.test:8080/generate_204",
        Duration::from_millis(500),
        None,
    )
    .await;
    assert!(!res.is_timeout(), "{res:?}");
    assert!(res.latency_ms.is_none());
    assert!(res.error.is_some());
}

#[test]
fn clamp_latency_rules() {
    assert_eq!(clamp_latency(Duration::from_micros(100)), 1);
    assert_eq!(clamp_latency(Duration::from_millis(1)), 1);
    assert_eq!(clamp_latency(Duration::from_millis(1234)), 1234);
    assert_eq!(clamp_latency(Duration::from_secs(120)), 65535);
}

#[test]
fn urltest_tolerance_manual_and_stale_generation() {
    let gen1 = network_generation();
    let mut group = URLTestGroup::new(
        URLTestParams {
            url: "http://example.test/generate_204".into(),
            interval: Duration::from_secs(60),
            tolerance_ms: 50,
        },
        vec![("a".into(), vless_link(1)), ("b".into(), vless_link(2))],
    );

    group.apply_result(
        "a",
        &ProbeResult {
            latency_ms: Some(100),
            error: None,
            generation: gen1,
            stale: false,
        },
    );
    assert_eq!(group.current(), Some("a"));

    // 80ms is faster but within the 50ms tolerance: keep a.
    group.apply_result(
        "b",
        &ProbeResult {
            latency_ms: Some(80),
            error: None,
            generation: gen1,
            stale: false,
        },
    );
    assert_eq!(group.current(), Some("a"));

    // 30ms + 50ms tolerance < 100ms: switch to b.
    group.apply_result(
        "b",
        &ProbeResult {
            latency_ms: Some(30),
            error: None,
            generation: gen1,
            stale: false,
        },
    );
    assert_eq!(group.current(), Some("b"));

    // Manual pin preserved across automatic rounds.
    group.pin("a").unwrap();
    group.apply_result(
        "b",
        &ProbeResult {
            latency_ms: Some(5),
            error: None,
            generation: gen1,
            stale: false,
        },
    );
    assert_eq!(group.manual(), Some("a"));
    assert_eq!(group.current(), Some("a"));
    group.clear_manual();
    group.apply_result(
        "b",
        &ProbeResult {
            latency_ms: Some(5),
            error: None,
            generation: gen1,
            stale: false,
        },
    );
    assert_eq!(group.current(), Some("b"));

    // A network change invalidates old-generation results for selection.
    let gen2 = notify_network_change(NetworkEvent::Wake);
    assert!(gen2 > gen1);
    group.apply_result(
        "a",
        &ProbeResult {
            latency_ms: Some(1),
            error: None,
            generation: gen1,
            stale: false,
        },
    );
    assert_eq!(group.current(), Some("b"));
    let st = group.state();
    let a = st.members.iter().find(|m| m.tag == "a").unwrap();
    assert!(a.stale);

    // A result from the new generation is accepted.
    group.apply_result(
        "a",
        &ProbeResult {
            latency_ms: Some(1),
            error: None,
            generation: gen2,
            stale: false,
        },
    );
    assert_eq!(group.current(), Some("a"));

    // A timeout never becomes a numeric latency.
    group.apply_result(
        "a",
        &ProbeResult {
            latency_ms: None,
            error: Some("timeout".into()),
            generation: gen2,
            stale: false,
        },
    );
    let st = group.state();
    let a = st.members.iter().find(|m| m.tag == "a").unwrap();
    assert_eq!(a.latency_ms, None);
    assert!(a.error.as_deref() == Some("timeout"));
}

#[tokio::test]
async fn egress_selection_never_falls_back_to_direct() {
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let mut egress = Egress::new(
        vec![EgressEntry {
            tag: "dead".into(),
            link: vless_link(dead_port),
        }],
        URLTestParams::default(),
    )
    .unwrap();
    assert_eq!(egress.state().now.as_deref(), Some("dead"));
    // Connection attempt fails through the dead tunnel instead of succeeding directly.
    let err = egress.connect("example.test", 80).await;
    assert!(err.is_err());
    assert!(egress.select_manual("missing").is_err());
    let gen_now = network_generation();
    egress.apply_probe_result(
        "dead",
        &ProbeResult {
            latency_ms: Some(10),
            error: None,
            generation: gen_now,
            stale: false,
        },
    );
    assert_eq!(egress.state().now.as_deref(), Some("dead"));
    egress.select_auto().unwrap();
}
