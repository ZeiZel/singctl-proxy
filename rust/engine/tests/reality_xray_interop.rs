//! Optional REALITY interoperability tests against locally supplied Xray
//! reference binaries.
//!
//! Each test is selected by an environment variable pointing at a binary:
//! `XRAY_BIN_26_7_11`, `XRAY_BIN_26_7_28`, `XRAY_BIN_26_9_9`. When the
//! variable is unset the test is a no-op. All credentials are generated
//! in-memory, every server binds 127.0.0.1, and scratch files live under
//! `target/test-tmp/`.

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use rcgen::CertifiedKey;
use rustls_upstream::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;
use x25519_dalek::{PublicKey, StaticSecret};

const REALITY_SNI: &str = "xhttp.test";
const GRPC_SERVICE: &str = "singctl-reality-grpc";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp");
        std::fs::create_dir_all(&base).expect("create target/test-tmp");
        let path = base.join(format!(
            "{tag}-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&path).expect("create test temp dir");
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Child,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    redact: String,
}

impl ChildGuard {
    fn stderr_redacted(&self) -> String {
        let raw = format!(
            "stdout: {}\nstderr: {}",
            std::fs::read_to_string(&self.stdout_path).unwrap_or_default(),
            std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
        );
        let redacted = if self.redact.is_empty() {
            raw
        } else {
            raw.replace(&self.redact, "<redacted>")
        };
        redacted.chars().take(4000).collect()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TaskGuard(tokio::task::JoinHandle<()>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct SyntheticReality {
    uuid: String,
    private_key_b64: String,
    public_key_b64: String,
    short_id: String,
    bad_short_id: String,
}

impl SyntheticReality {
    fn new() -> Self {
        let mut private_bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut private_bytes);
        // Emit a canonically clamped X25519 scalar, matching `xray x25519`.
        private_bytes[0] &= 0xf8;
        private_bytes[31] &= 0x7f;
        private_bytes[31] |= 0x40;
        let secret = StaticSecret::from(private_bytes);
        let public = PublicKey::from(&secret);
        let private_key_b64 =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret.to_bytes());
        let public_key_b64 =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public.as_bytes());
        let mut sid_bytes = [0u8; 4];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut sid_bytes);
        let short_id = sid_bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut bad_bytes = sid_bytes;
        bad_bytes[0] ^= 0xff;
        let bad_short_id = bad_bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        Self {
            uuid: Uuid::new_v4().to_string(),
            private_key_b64,
            public_key_b64,
            short_id,
            bad_short_id,
        }
    }
}

fn xray_binary(env_name: &str) -> Option<PathBuf> {
    let raw = std::env::var(env_name).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    let path = if path.is_absolute() {
        path
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
    };
    assert!(
        path.is_file(),
        "{env_name} does not point to a file: {path:?}"
    );
    Some(path)
}

fn available_binaries() -> Vec<(PathBuf, &'static str)> {
    let mut binaries = Vec::new();
    for (env_name, version) in [
        ("XRAY_BIN_26_7_11", "26.7.11"),
        ("XRAY_BIN_26_7_28", "26.7.28"),
        ("XRAY_BIN_26_9_9", "26.9.9"),
    ] {
        if let Some(bin) = xray_binary(env_name) {
            binaries.push((bin, version));
        }
    }
    binaries
}

async fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    listener.local_addr().unwrap().port()
}

fn spawn_xray(
    bin: &Path,
    dir: &TempDir,
    reality: &SyntheticReality,
    transport: &str,
    port: u16,
    dest_port: u16,
) -> ChildGuard {
    let reality_settings = serde_json::json!({
        "show": false,
        "dest": format!("127.0.0.1:{dest_port}"),
        "serverNames": [REALITY_SNI],
        "privateKey": reality.private_key_b64,
        "shortIds": [reality.short_id],
    });
    let mut stream_settings = serde_json::json!({
        "network": transport,
        "security": "reality",
        "realitySettings": reality_settings,
    });
    match transport {
        "grpc" => {
            stream_settings["grpcSettings"] = serde_json::json!({"serviceName": GRPC_SERVICE});
        }
        "xhttp" => {
            stream_settings["xhttpSettings"] = serde_json::json!({"path": "/xh", "mode": "auto"});
        }
        "tcp" => {}
        other => panic!("unsupported test transport {other}"),
    }
    let config = serde_json::json!({
        "log": {"loglevel": "warning"},
        "inbounds": [{
            "listen": "127.0.0.1",
            "port": port,
            "protocol": "vless",
            "settings": {
                "clients": [{"id": reality.uuid}],
                "decryption": "none"
            },
            "streamSettings": stream_settings
        }],
        "outbounds": [{
            "protocol": "freedom",
            "settings": {"finalRules": [{"action": "allow", "ip": ["127.0.0.0/8"]}]}
        }]
    });
    let config_path = dir.path.join(format!("xray-{transport}.json"));
    let bytes = serde_json::to_vec(&config).unwrap();
    let mut cfg_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&config_path)
        .unwrap();
    cfg_file.write_all(&bytes).unwrap();
    drop(cfg_file);

    let stdout_path = dir.path.join(format!("xray-{transport}.stdout.log"));
    let stdout_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stdout_path)
        .unwrap();
    let stderr_path = dir.path.join(format!("xray-{transport}.stderr.log"));
    let stderr_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stderr_path)
        .unwrap();
    let child = Command::new(bin)
        .arg("run")
        .arg("-c")
        .arg(&config_path)
        .current_dir(&dir.path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn local Xray reference binary");
    ChildGuard {
        child,
        stdout_path,
        stderr_path,
        redact: reality.private_key_b64.clone(),
    }
}

async fn wait_for_xray_port(port: u16, guard: &mut ChildGuard) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(Some(status)) = guard.child.try_wait() {
            panic!(
                "local Xray exited before listening ({status}); stderr: {}",
                guard.stderr_redacted()
            );
        }
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "local Xray did not listen on 127.0.0.1:{port} within 10s; stderr: {}",
                guard.stderr_redacted()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn start_echo_server() -> (u16, TaskGuard) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                            let _ = sock.flush().await;
                        }
                    }
                }
            });
        }
    });
    (port, TaskGuard(task))
}

async fn start_tls_dest() -> (u16, TaskGuard) {
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![REALITY_SNI.to_string()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut buf = [0u8; 2048];
                if let Ok(n) = tls.read(&mut buf).await
                    && n > 0
                {
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndest",
                        )
                        .await;
                    let _ = tls.flush().await;
                }
            });
        }
    });
    (port, TaskGuard(task))
}

fn engine_link(
    reality: &SyntheticReality,
    xray_port: u16,
    transport: &str,
    short_id: &str,
    client_version: Option<&str>,
) -> String {
    let mut query = format!(
        "type={transport}&security=reality&pbk={}&sid={short_id}&sni={REALITY_SNI}&fp=chrome",
        reality.public_key_b64
    );
    if transport == "grpc" {
        query.push_str("&serviceName=");
        query.push_str(GRPC_SERVICE);
    } else if transport == "xhttp" {
        query.push_str("&path=%2Fxh");
    }
    if let Some(version) = client_version {
        query.push_str("&realityClientVersion=");
        query.push_str(version);
    }
    format!(
        "vless://{}@127.0.0.1:{xray_port}?{query}#reality-{transport}",
        reality.uuid
    )
}

async fn run_transport_case(
    bin: &Path,
    version: &str,
    transport: &str,
    target_port: u16,
    dest_port: u16,
) {
    let reality = SyntheticReality::new();
    let dir = TempDir::new(&format!("xray-{version}-{transport}"));
    let xray_port = free_loopback_port().await;
    let mut xray = spawn_xray(bin, &dir, &reality, transport, xray_port, dest_port);
    wait_for_xray_port(xray_port, &mut xray).await;

    let link = engine_link(&reality, xray_port, transport, &reality.short_id, None);
    let mut stream = tokio::time::timeout(
        Duration::from_secs(20),
        singctl_engine::connect(&link, "127.0.0.1", target_port),
    )
    .await
    .unwrap_or_else(|_| panic!("{version}/{transport}: engine connect timed out"))
    .unwrap_or_else(|e| {
        panic!(
            "{version}/{transport}: engine connect failed: {e}; xray stderr: {}",
            xray.stderr_redacted()
        )
    });

    let payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    tokio::time::timeout(Duration::from_secs(10), async {
        stream.write_all(&payload).await?;
        stream.flush().await?;
        let mut got = vec![0u8; payload.len()];
        stream.read_exact(&mut got).await?;
        assert_eq!(got, payload, "{version}/{transport}: echo mismatch");
        Ok::<(), std::io::Error>(())
    })
    .await
    .unwrap_or_else(|_| panic!("{version}/{transport}: engine data exchange timed out"))
    .unwrap_or_else(|e| panic!("{version}/{transport}: engine data exchange failed: {e}"));
    let _ = stream.shutdown().await;
    drop(stream);
}

async fn run_matrix(env_name: &str, version: &str) {
    let Some(bin) = xray_binary(env_name) else {
        return;
    };
    let (target_port, _target_guard) = start_echo_server().await;
    let (dest_port, _dest_guard) = start_tls_dest().await;
    for transport in ["tcp", "grpc", "xhttp"] {
        run_transport_case(&bin, version, transport, target_port, dest_port).await;
    }
}

#[tokio::test]
async fn reality_xray_26_7_11_tcp_grpc_xhttp() {
    run_matrix("XRAY_BIN_26_7_11", "26.7.11").await;
}

#[tokio::test]
async fn reality_xray_26_7_28_tcp_grpc_xhttp() {
    run_matrix("XRAY_BIN_26_7_28", "26.7.28").await;
}

#[tokio::test]
async fn reality_xray_26_9_9_tcp_grpc_xhttp() {
    run_matrix("XRAY_BIN_26_9_9", "26.9.9").await;
}

#[tokio::test]
async fn reality_xray_bad_short_id_rejected() {
    let binaries = available_binaries();
    if binaries.is_empty() {
        return;
    }
    let (_target_port, _target_guard) = start_echo_server().await;
    let (dest_port, _dest_guard) = start_tls_dest().await;
    for (bin, version) in binaries {
        for transport in ["tcp", "grpc", "xhttp"] {
            let reality = SyntheticReality::new();
            let dir = TempDir::new(&format!("xray-{version}-{transport}-badsid"));
            let xray_port = free_loopback_port().await;
            let mut xray = spawn_xray(&bin, &dir, &reality, transport, xray_port, dest_port);
            wait_for_xray_port(xray_port, &mut xray).await;
            let link = engine_link(&reality, xray_port, transport, &reality.bad_short_id, None);
            let result = tokio::time::timeout(
                Duration::from_secs(8),
                singctl_engine::connect(&link, "127.0.0.1", 9),
            )
            .await;
            match result {
                Ok(Err(_)) => {}
                Ok(Ok(_)) => {
                    panic!("{version}/{transport}: bad REALITY short ID unexpectedly connected")
                }
                Err(_) => {
                    panic!("{version}/{transport}: bad REALITY short ID failed to reject quickly")
                }
            }
        }
    }
}

#[tokio::test]
async fn reality_xray_old_client_version_rejected() {
    let Some(bin) = xray_binary("XRAY_BIN_26_7_11") else {
        return;
    };
    let (_target_port, _target_guard) = start_echo_server().await;
    let (dest_port, _dest_guard) = start_tls_dest().await;
    let transport = "tcp";
    let reality = SyntheticReality::new();
    let dir = TempDir::new("xray-26.7.11-oldver");
    let xray_port = free_loopback_port().await;
    let mut xray = spawn_xray(&bin, &dir, &reality, transport, xray_port, dest_port);
    wait_for_xray_port(xray_port, &mut xray).await;
    let link = engine_link(
        &reality,
        xray_port,
        transport,
        &reality.short_id,
        Some("1.0.0"),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        singctl_engine::connect(&link, "127.0.0.1", 9),
    )
    .await;
    match result {
        Ok(Err(_)) => {}
        Ok(Ok(_)) => panic!("26.7.11: old REALITY client version unexpectedly connected"),
        Err(_) => panic!("26.7.11: old REALITY client version failed to reject quickly"),
    }
}
