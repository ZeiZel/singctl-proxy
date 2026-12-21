#![allow(dead_code, deprecated)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use sha2::{Digest, Sha256};
use singctl_update::error::{Result, UpdateError};
use singctl_update::github::Policy;
use singctl_update::http::TlsRoots;
use singctl_update::manifest::{Artifact, Manifest, PRODUCT, Target, offer_token};
use singctl_update::platform::{BundleInfo, SignatureIdentity, SignatureVerifier, SpaceProbe};
use singctl_update::runtime::{RuntimeOptions, TrustKeySpec};
use singctl_update::sign::{
    TrustedKey, encode_b64, generate_signing_key, key_fingerprint, sign_manifest_bytes,
};

pub const OLD_VERSION: &str = "1.0.0";
pub const NEW_VERSION: &str = "2.0.0";
pub const TEAM_ID: &str = "TESTTEAM01";
pub const BUNDLE_ID: &str = "com.singctl.proxy";

pub struct TestClock {
    now: AtomicI64,
}

impl TestClock {
    pub fn new(now: i64) -> Arc<Self> {
        Arc::new(Self {
            now: AtomicI64::new(now),
        })
    }

    pub fn now(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    pub fn advance(&self, secs: i64) {
        self.now.fetch_add(secs, Ordering::SeqCst);
    }
}

pub struct FixedSpace {
    pub available: AtomicI64,
}

impl FixedSpace {
    pub fn new(available: u64) -> Arc<Self> {
        Arc::new(Self {
            available: AtomicI64::new(available.min(i64::MAX as u64) as i64),
        })
    }
}

impl SpaceProbe for FixedSpace {
    fn available(&self, _path: &Path) -> Result<u64> {
        Ok(self.available.load(Ordering::SeqCst) as u64)
    }
}

#[derive(Clone, Default)]
pub struct SyntheticVerifier;

impl SignatureVerifier for SyntheticVerifier {
    fn verify_bundle(&self, bundle_root: &Path, info: &BundleInfo) -> Result<SignatureIdentity> {
        let marker = bundle_root.join("Contents").join("_testsig");
        let text = fs::read_to_string(&marker).map_err(|_| {
            UpdateError::new("synthetic bundle is unsigned (missing test signature marker)")
        })?;
        let mut lines = text.lines();
        let team = lines.next().unwrap_or("").trim().to_string();
        let identifier = lines.next().unwrap_or("").trim().to_string();
        if team.is_empty() || identifier.is_empty() {
            return Err(UpdateError::new(
                "synthetic bundle signature marker is malformed",
            ));
        }
        if identifier != info.identifier {
            return Err(UpdateError::new(format!(
                "synthetic code signature identifier {identifier:?} does not match bundle identifier {:?}",
                info.identifier
            )));
        }
        Ok(SignatureIdentity {
            identifier,
            team_id: team.clone(),
            authority: format!("Developer ID Application: Test Publisher ({team})"),
        })
    }
}

pub struct HttpRequest {
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    truncate_at: Option<usize>,
    chunked: bool,
}

impl MockResponse {
    fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            truncate_at: None,
            chunked: false,
        }
    }

    fn with_body(status: u16, body: Vec<u8>) -> Self {
        let mut r = Self::new(status);
        r.body = body;
        r
    }

    fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }
}

pub struct MockState {
    pub release_json: String,
    pub release_etag: String,
    pub release_status: u16,
    pub release_headers: Vec<(String, String)>,
    pub release_fail_count: u32,
    pub rate_limit_first: u32,
    pub release_delay_ms: u64,
    pub assets: HashMap<String, Vec<u8>>,
    pub requests: Vec<HttpRequest>,
    pub package_requests: usize,
    pub manifest_requests: usize,
    pub truncate_package_at: Option<usize>,
    pub chunked_package: bool,
    pub package_status: u16,
    pub redirect_package_allowed: bool,
    pub redirect_package_disallowed: bool,
    pub if_none_match_seen: Vec<String>,
}

impl MockState {
    fn new() -> Self {
        Self {
            release_json: String::new(),
            release_etag: String::new(),
            release_status: 200,
            release_headers: Vec::new(),
            release_fail_count: 0,
            rate_limit_first: 0,
            release_delay_ms: 0,
            assets: HashMap::new(),
            requests: Vec::new(),
            package_requests: 0,
            manifest_requests: 0,
            truncate_package_at: None,
            chunked_package: false,
            package_status: 200,
            redirect_package_allowed: false,
            redirect_package_disallowed: false,
            if_none_match_seen: Vec::new(),
        }
    }
}

pub struct MockServer {
    pub port: u16,
    pub root_der: Vec<u8>,
    pub state: Arc<Mutex<MockState>>,
    shutdown: Arc<AtomicBool>,
    handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn build_server_tls() -> (ServerConfig, Vec<u8>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let mut server_params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    server_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let server_key = KeyPair::generate().unwrap();
    let server_cert = server_params
        .signed_by(&server_key, &ca_cert, &ca_key)
        .unwrap();
    let cert_der = server_cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(server_key.serialize_der().into());
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    (config, ca_cert.der().to_vec())
}

impl MockServer {
    pub fn start() -> Arc<Self> {
        let (tls_config, root_der) = build_server_tls();
        let tls_config = Arc::new(tls_config);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockState::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let state_clone = state.clone();
        let shutdown_clone = shutdown.clone();
        let handle = thread::spawn(move || {
            while !shutdown_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let state = state_clone.clone();
                        let cfg = tls_config.clone();
                        thread::spawn(move || {
                            handle_connection(stream, cfg, state);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Arc::new(Self {
            port,
            root_der,
            state,
            shutdown,
            handle: Mutex::new(Some(handle)),
        })
    }

    pub fn base(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    pub fn api_url(&self) -> String {
        format!("{}/repos/ZeiZel/singctl-proxy/releases/latest", self.base())
    }

    pub fn update_state<R>(&self, f: impl FnOnce(&mut MockState) -> R) -> R {
        let mut guard = self.state.lock().unwrap();
        f(&mut guard)
    }

    pub fn request_count(&self, path_suffix: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.path.ends_with(path_suffix))
            .count()
    }

    pub fn package_requests(&self) -> usize {
        self.state.lock().unwrap().package_requests
    }

    pub fn manifest_requests(&self) -> usize {
        self.state.lock().unwrap().manifest_requests
    }

    /// Publish a release with a signed manifest and one or more artifacts.
    pub fn publish_release(
        &self,
        key: &SigningKey,
        version: &str,
        artifacts: Vec<TestArtifact>,
        notes: &str,
        now_unix: i64,
    ) -> PublishedRelease {
        self.publish_release_with_ttl(key, version, artifacts, notes, now_unix, 3600)
    }

    pub fn publish_release_with_ttl(
        &self,
        key: &SigningKey,
        version: &str,
        artifacts: Vec<TestArtifact>,
        notes: &str,
        now_unix: i64,
        ttl_secs: i64,
    ) -> PublishedRelease {
        use std::sync::atomic::AtomicU64;
        static PUBLISH_COUNTER: AtomicU64 = AtomicU64::new(1);
        let expires = time::OffsetDateTime::from_unix_timestamp(now_unix + ttl_secs).unwrap();
        let expires_at = expires
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let issued = time::OffsetDateTime::from_unix_timestamp(now_unix - 60).unwrap();
        let issued_at = issued
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let manifest_artifacts: Vec<Artifact> = artifacts
            .iter()
            .map(|a| Artifact {
                os: a.target.os.clone(),
                arch: a.target.arch.clone(),
                kind: a.target.kind.clone(),
                filename: a.filename.clone(),
                size: a.bytes.len() as u64,
                sha256: hex(&Sha256::digest(&a.bytes)),
            })
            .collect();
        let manifest = Manifest {
            format: 1,
            product: PRODUCT.to_string(),
            version: version.to_string(),
            issued_at: Some(issued_at),
            expires_at: expires_at.clone(),
            artifacts: manifest_artifacts.clone(),
        };
        let raw = serde_json::to_vec(&manifest).unwrap();
        let envelope = sign_manifest_bytes(key, &raw, now_unix).unwrap();
        let envelope_bytes = serde_json::to_vec_pretty(&envelope).unwrap();
        let tag = format!("v{version}");
        let base = self.base();
        let manifest_url = format!("{base}/assets/singctl-update-manifest.json");
        let mut assets_json = vec![serde_json::json!({
            "name": "singctl-update-manifest.json",
            "size": envelope_bytes.len(),
            "browser_download_url": manifest_url,
        })];
        for (a, _ma) in artifacts.iter().zip(manifest_artifacts.iter()) {
            assets_json.push(serde_json::json!({
                "name": a.filename,
                "size": a.bytes.len(),
                "browser_download_url": format!("{base}/assets/{}", a.filename),
            }));
        }
        let html_url = format!("{base}/releases/tag/{tag}");
        let release_json = serde_json::json!({
            "tag_name": tag,
            "name": format!("v{version}"),
            "body": notes,
            "draft": false,
            "prerelease": false,
            "html_url": html_url,
            "assets": assets_json,
        });
        let etag = format!(
            "\"etag-{version}-{}-{}\"",
            now_unix,
            PUBLISH_COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        {
            let mut st = self.state.lock().unwrap();
            st.release_json = release_json.to_string();
            st.release_etag = etag.clone();
            st.release_status = 200;
            st.release_headers.clear();
            st.assets.insert(
                "/assets/singctl-update-manifest.json".to_string(),
                envelope_bytes.clone(),
            );
            for a in &artifacts {
                st.assets
                    .insert(format!("/assets/{}", a.filename), a.bytes.clone());
            }
            st.package_requests = 0;
            st.manifest_requests = 0;
        }
        PublishedRelease {
            version: version.to_string(),
            manifest_raw: raw,
            manifest_envelope: envelope_bytes,
            token: manifest_artifacts
                .first()
                .map(|a| offer_token(version, a))
                .unwrap_or_default(),
            artifacts: manifest_artifacts,
            html_url,
            expires_at,
        }
    }
}

pub struct TestArtifact {
    pub target: Target,
    pub filename: String,
    pub bytes: Vec<u8>,
}

pub struct PublishedRelease {
    pub version: String,
    pub manifest_raw: Vec<u8>,
    pub manifest_envelope: Vec<u8>,
    pub artifacts: Vec<Artifact>,
    pub token: String,
    pub html_url: String,
    pub expires_at: String,
}

pub fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::new();
    for b in bytes {
        out.push(H[(b >> 4) as usize] as char);
        out.push(H[(b & 0x0f) as usize] as char);
    }
    out
}

type ParsedRequest = (String, String, Vec<(String, String)>);

fn read_request(stream: &mut StreamOwned<ServerConnection, TcpStream>) -> Option<ParsedRequest> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(1) => {
                buf.push(byte[0]);
                if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
                    break;
                }
                if buf.len() > 64 * 1024 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Some((method, target, headers))
}

fn write_response(stream: &mut StreamOwned<ServerConnection, TcpStream>, resp: MockResponse) {
    let reason = match resp.status {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason);
    if resp.status != 304 {
        if resp.chunked {
            head.push_str("Transfer-Encoding: chunked\r\n");
        } else {
            head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
        }
    }
    head.push_str("Connection: close\r\n");
    for (name, value) in &resp.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if resp.status == 304 {
        let _ = stream.flush();
        return;
    }
    if resp.chunked {
        let half = resp.body.len() / 2;
        for part in [&resp.body[..half], &resp.body[half..]] {
            if part.is_empty() {
                continue;
            }
            let _ = stream.write_all(format!("{:x}\r\n", part.len()).as_bytes());
            let _ = stream.write_all(part);
            let _ = stream.write_all(b"\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else if let Some(cut) = resp.truncate_at {
        let n = cut.min(resp.body.len());
        let _ = stream.write_all(&resp.body[..n]);
    } else {
        let _ = stream.write_all(&resp.body);
    }
    let _ = stream.flush();
}

fn handle_connection(stream: TcpStream, cfg: Arc<ServerConfig>, state: Arc<Mutex<MockState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(conn) = ServerConnection::new(cfg) else {
        return;
    };
    let mut tls = StreamOwned::new(conn, stream);
    let Some((method, target, headers)) = read_request(&mut tls) else {
        return;
    };
    let path = target.split('?').next().unwrap_or(&target).to_string();
    let delay;
    let response;
    {
        let mut st = state.lock().unwrap();
        st.requests.push(HttpRequest {
            path: path.clone(),
            headers: headers.clone(),
        });
        delay = if path.ends_with("/releases/latest") {
            st.release_delay_ms
        } else {
            0
        };
    }
    if delay > 0 {
        thread::sleep(Duration::from_millis(delay));
    }
    if method != "GET" {
        response = MockResponse::with_body(405, b"method not allowed".to_vec());
    } else if path == "/repos/ZeiZel/singctl-proxy/releases/latest" {
        let mut st = state.lock().unwrap();
        let inm = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("if-none-match"))
            .map(|(_, v)| v.clone());
        if let Some(v) = &inm {
            st.if_none_match_seen.push(v.clone());
        }
        if st.release_fail_count > 0 {
            st.release_fail_count -= 1;
            let mut r = MockResponse::with_body(503, b"temporarily unavailable".to_vec());
            for (k, v) in st.release_headers.clone() {
                r = r.header(&k, v);
            }
            response = r;
        } else if st.rate_limit_first > 0 {
            st.rate_limit_first -= 1;
            response =
                MockResponse::with_body(429, b"slow down".to_vec()).header("Retry-After", "1");
        } else if st.release_status != 200 {
            let mut r = MockResponse::with_body(st.release_status, b"error response".to_vec());
            for (k, v) in st.release_headers.clone() {
                r = r.header(&k, v);
            }
            response = r;
        } else if !st.release_etag.is_empty() && inm.as_deref() == Some(st.release_etag.as_str()) {
            let mut r = MockResponse::new(304);
            r = r.header("ETag", st.release_etag.clone());
            response = r;
        } else {
            let body = st.release_json.clone().into_bytes();
            let etag = st.release_etag.clone();
            let mut r =
                MockResponse::with_body(200, body).header("Content-Type", "application/json");
            if !etag.is_empty() {
                r = r.header("ETag", etag);
            }
            response = r;
        }
    } else if path == "/assets/singctl-update-manifest.json" {
        let mut st = state.lock().unwrap();
        st.manifest_requests += 1;
        let body = st.assets.get(&path).cloned().unwrap_or_default();
        if body.is_empty() {
            response = MockResponse::with_body(404, b"missing manifest".to_vec());
        } else {
            response =
                MockResponse::with_body(200, body).header("Content-Type", "application/json");
        }
    } else if let Some(name) = path.strip_prefix("/assets/") {
        let mut st = state.lock().unwrap();
        st.package_requests += 1;
        if st.redirect_package_disallowed {
            response =
                MockResponse::new(302).header("Location", format!("https://evil.example/{name}"));
        } else if st.redirect_package_allowed {
            response = MockResponse::new(302).header("Location", format!("/download/{name}"));
        } else if st.package_status != 200 {
            response = MockResponse::with_body(st.package_status, b"package error".to_vec());
        } else {
            let body = st.assets.get(&path).cloned().unwrap_or_default();
            if body.is_empty() {
                response = MockResponse::with_body(404, b"missing package".to_vec());
            } else {
                let mut r = MockResponse::with_body(200, body);
                if let Some(cut) = st.truncate_package_at {
                    r.truncate_at = Some(cut);
                }
                if st.chunked_package {
                    r.chunked = true;
                }
                response = r;
            }
        }
    } else if let Some(name) = path.strip_prefix("/download/") {
        let mut st = state.lock().unwrap();
        let path = format!("/assets/{name}");
        st.package_requests += 1;
        let body = st.assets.get(&path).cloned().unwrap_or_default();
        if body.is_empty() {
            response = MockResponse::with_body(404, b"missing package".to_vec());
        } else {
            let mut r = MockResponse::with_body(200, body);
            if st.chunked_package {
                r.chunked = true;
            }
            response = r;
        }
    } else {
        response = MockResponse::with_body(404, b"not found".to_vec());
    }
    write_response(&mut tls, response);
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

pub fn test_key() -> (SigningKey, TrustedKey) {
    let sk = generate_signing_key().unwrap();
    let tk = TrustedKey::from_public_key_text(&encode_b64(&sk.verifying_key().to_bytes())).unwrap();
    (sk, tk)
}

pub fn base_policy(server: &MockServer) -> Policy {
    let mut policy = Policy::production();
    policy.api_url = server.api_url();
    policy.allowed_hosts = vec!["127.0.0.1".to_string()];
    policy.release_web_base = format!("{}/releases/", server.base());
    policy.connect_timeout = Duration::from_secs(3);
    policy.request_timeout = Duration::from_secs(5);
    policy.max_retries = 2;
    policy.inline_retry_cap = Duration::from_millis(100);
    policy
}

pub struct TestEnv {
    pub dir: tempfile::TempDir,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub install_root: PathBuf,
    pub server: Arc<MockServer>,
    pub key: SigningKey,
    pub trusted_key: TrustedKey,
    pub root_der: Vec<u8>,
    pub clock: Arc<TestClock>,
    pub space: Arc<FixedSpace>,
}

impl TestEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config").join("singctl");
        let state_dir = config_dir.clone();
        let install_root = dir.path().join("install");
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        let server = MockServer::start();
        let (key, trusted_key) = test_key();
        let root_der = server.root_der.clone();
        let clock = TestClock::new(1_800_000_000);
        let space = FixedSpace::new(u64::MAX / 2);
        Self {
            dir,
            config_dir,
            state_dir,
            install_root,
            server,
            key,
            trusted_key,
            root_der,
            clock,
            space,
        }
    }

    pub fn options(
        &self,
        target: Target,
        install_target: Option<PathBuf>,
        current_version: &str,
    ) -> RuntimeOptions {
        let mut opts = RuntimeOptions::production();
        opts.state_dir = Some(self.state_dir.clone());
        opts.install_target = install_target;
        opts.target = Some(target);
        opts.trust_key = TrustKeySpec::Explicit(self.trusted_key.clone());
        opts.policy = base_policy(&self.server);
        opts.tls_roots = TlsRoots::Custom(vec![self.root_der.clone()]);
        let clock = self.clock.clone();
        opts.now_unix = Some(Arc::new(move || clock.now()));
        opts.sleep = Some(Arc::new(|_| {}));
        opts.space_probe = Some(self.space.clone());
        opts.signature_verifier = Some(Arc::new(SyntheticVerifier));
        opts.current_version = Some(current_version.to_string());
        opts.jitter_override = Some(0);
        opts.service_timeout = Duration::from_secs(4);
        opts.service_command_timeout = Duration::from_secs(2);
        opts.binary_check_timeout = Duration::from_secs(4);
        opts
    }

    pub fn linux_options(&self, current_version: &str) -> (RuntimeOptions, PathBuf) {
        let target = Target::new(
            "linux",
            if cfg!(target_arch = "aarch64") {
                "aarch64"
            } else {
                "x86_64"
            },
            "linux-binary",
        );
        let bin_dir = self.install_root.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("singctl");
        (
            self.options(target, Some(bin.clone()), current_version),
            bin,
        )
    }

    pub fn mac_options(&self, bundle: &Path, current_version: &str) -> RuntimeOptions {
        let target = Target::new(
            "macos",
            if cfg!(target_arch = "aarch64") {
                "aarch64"
            } else {
                "x86_64"
            },
            "macos-app",
        );
        self.options(target, Some(bundle.to_path_buf()), current_version)
    }

    pub fn write_config_file(&self, name: &str, contents: &str) {
        fs::write(self.config_dir.join(name), contents).unwrap();
    }

    pub fn read_state(&self) -> serde_json::Value {
        let path = self.state_dir.join("update").join("update-state.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}

pub fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

// ---------------------------------------------------------------------------
// Synthetic singctl executable compiled with rustc into a shared temp cache
// ---------------------------------------------------------------------------

fn helper_compile_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn helper_cache_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "singctl-update-test-helpers-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    })
}

pub fn helper_binary(version: &str, mode: &str) -> Vec<u8> {
    let name = format!(
        "helper-{}-{}-{}",
        version.replace('.', "_"),
        mode,
        if cfg!(target_os = "macos") {
            "mac"
        } else {
            "linux"
        }
    );
    let _guard = helper_compile_lock().lock().unwrap();
    let dir = helper_cache_dir();
    let bin_path = dir.join(&name);
    let src_path = dir.join(format!("{name}.rs"));
    if !bin_path.exists() {
        let source = format!(
            r#"use std::fs;
use std::io::{{BufRead, BufReader, Write}};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

const VERSION: &str = "{version}";
const MODE: &str = "{mode}";

fn main() {{
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {{
        println!("singctl {{}}", VERSION);
        return;
    }}
    if args.iter().any(|a| a == "--daemon") {{
        let config = std::env::var("SINGCTL_CONFIG_DIR").expect("config dir");
        if MODE == "corrupt_config_fail_daemon" {{
            let _ = fs::write(PathBuf::from(&config).join("profile.txt"), "CORRUPTED-BY-NEW-VERSION");
        }}
        if MODE == "fail_daemon" || MODE == "corrupt_config_fail_daemon" {{
            std::process::exit(1);
        }}
        let sock = PathBuf::from(&config).join("control.sock");
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind control socket");
        let mut mode = "off".to_string();
        for stream in listener.incoming() {{
            let mut s = match stream {{ Ok(s) => s, Err(_) => break }};
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.is_empty() {{ continue; }}
            let parts: Vec<&str> = line.trim().splitn(2, ' ').collect();
            let cmd = parts[0].to_uppercase();
            match cmd.as_str() {{
                "STATUS" => {{
                    if MODE == "fail_status" {{
                        let _ = s.write_all(b"ERR simulated status failure\n");
                    }} else {{
                        let reported = if MODE == "ignore_mode" {{ "off".to_string() }} else {{ mode.clone() }};
                        let ver = if MODE == "wrong_status_version" {{ "0.0.0" }} else {{ VERSION }};
                        let json = format!(
                            "{{{{\"pid\":{{}},\"mode\":\"{{}}\",\"version\":\"{{}}\"}}}}\n",
                            std::process::id(), reported, ver
                        );
                        let _ = s.write_all(json.as_bytes());
                    }}
                }}
                "MODE" => {{
                    let requested = parts.get(1).unwrap_or(&"").trim();
                    if requested == "off" || requested == "proxy" || requested == "vpn" {{
                        if MODE != "ignore_mode" {{ mode = requested.to_string(); }}
                        let _ = s.write_all(b"OK\n");
                    }} else {{
                        let _ = s.write_all(b"ERR unknown mode\n");
                    }}
                }}
                "STOP" => {{
                    let _ = s.write_all(b"OK\n");
                    let _ = fs::remove_file(&sock);
                    std::process::exit(0);
                }}
                _ => {{
                    let _ = s.write_all(b"ERR unknown command\n");
                }}
            }}
            let _ = s.flush();
        }}
        return;
    }}
}}
"#
        );
        fs::write(&src_path, source).unwrap();
        let tmp_out = dir.join(format!("{name}.tmp"));
        let status = Command::new("rustc")
            .args(["--edition=2024", "-C", "opt-level=0", "-o"])
            .arg(&tmp_out)
            .arg(&src_path)
            .status()
            .expect("rustc must be available for helper compilation");
        assert!(
            status.success(),
            "failed to compile synthetic singctl helper"
        );
        fs::rename(&tmp_out, &bin_path).unwrap();
    }
    fs::read(&bin_path).unwrap()
}

// ---- synthetic mac app bundle helpers ----

pub fn write_plist(path: &Path, identifier: &str, version: &str, executable: &str) {
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{identifier}</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleExecutable</key><string>{executable}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict>
</plist>
"#
    );
    fs::write(path, xml).unwrap();
}

pub fn create_bundle(
    root: &Path,
    version: &str,
    helper_mode: &str,
    team_id: &str,
    identifier: &str,
    signed: bool,
) {
    let contents = root.join("Contents");
    let macos = contents.join("MacOS");
    fs::create_dir_all(&macos).unwrap();
    write_plist(&contents.join("Info.plist"), identifier, version, "Singctl");
    let bin = macos.join("Singctl");
    fs::write(&bin, helper_binary(version, helper_mode)).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    if signed {
        fs::write(
            contents.join("_testsig"),
            format!("{team_id}\n{identifier}\n"),
        )
        .unwrap();
    }
}

pub fn zip_bundle(bundle_root: &Path, out_zip: &Path) {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use zip::write::SimpleFileOptions;
    fn walk(zip: &mut zip::ZipWriter<fs::File>, root: &Path, rel: &Path, top: &str) {
        for entry in fs::read_dir(root.join(rel)).unwrap() {
            let entry = entry.unwrap();
            let child_rel = rel.join(entry.file_name());
            let full = root.join(&child_rel);
            let name = format!("{}/{}", top, child_rel.to_string_lossy());
            let meta = fs::symlink_metadata(&full).unwrap();
            if meta.is_dir() {
                let opts = SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated)
                    .unix_permissions(0o755);
                zip.start_file(format!("{name}/"), opts).unwrap();
                walk(zip, root, &child_rel, top);
            } else {
                let executable = meta.permissions().mode() & 0o111 != 0;
                let opts = SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated)
                    .unix_permissions(if executable { 0o755 } else { 0o644 });
                zip.start_file(name, opts).unwrap();
                let bytes = fs::read(&full).unwrap();
                zip.write_all(&bytes).unwrap();
            }
        }
    }
    let file = fs::File::create(out_zip).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let top_name = bundle_root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let dir_opts = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o755);
    zip.start_file(format!("{top_name}/"), dir_opts).unwrap();
    walk(&mut zip, bundle_root, Path::new(""), &top_name);
    zip.finish().unwrap();
}

pub fn make_zip_with_symlink(link_name: &str, target: &str, out_zip: &Path) {
    use zip::write::SimpleFileOptions;
    let file = fs::File::create(out_zip).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    zip.start_file("Singctl.app/", SimpleFileOptions::default())
        .unwrap();
    zip.add_symlink(link_name, target, SimpleFileOptions::default())
        .unwrap();
    let _ = zip.finish().unwrap();
}

pub fn make_zip_with_entries(entries: &[(&str, &[u8], u32)], out_zip: &Path) {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let file = fs::File::create(out_zip).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for (name, data, mode) in entries {
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(*mode);
        zip.start_file(*name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

// ---- service helpers for assertions ----

pub fn query_status_raw(config_dir: &Path) -> Option<serde_json::Value> {
    use std::os::unix::net::UnixStream;
    let sock = config_dir.join("control.sock");
    let mut stream = UnixStream::connect(&sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(b"STATUS\n").ok()?;
    let mut out = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut out).ok()?;
    serde_json::from_str(out.trim()).ok()
}

pub fn send_control(config_dir: &Path, line: &str) -> Option<String> {
    use std::os::unix::net::UnixStream;
    let sock = config_dir.join("control.sock");
    let mut stream = UnixStream::connect(&sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(format!("{line}\n").as_bytes()).ok()?;
    let mut out = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut out).ok()?;
    Some(out.trim().to_string())
}

pub fn start_helper_service(
    config_dir: &Path,
    executable: &Path,
    version: &str,
    mode: &str,
) -> u32 {
    let mut child = Command::new(executable)
        .arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env("SINGCTL_CONFIG_DIR", config_dir)
        .spawn()
        .unwrap();
    let pid = child.id();
    thread::spawn(move || {
        let _ = child.wait();
    });
    for _ in 0..100 {
        if query_status_raw(config_dir).is_some() {
            if mode != "off" {
                let _ = send_control(config_dir, &format!("MODE {mode}"));
            }
            if let Some(st) = query_status_raw(config_dir) {
                if st.get("mode").and_then(|m| m.as_str()) == Some(mode)
                    && st.get("version").and_then(|v| v.as_str()) == Some(version)
                {
                    return pid;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("helper service did not start");
}

pub fn stop_helper_service(config_dir: &Path) {
    let _ = send_control(config_dir, "STOP");
    for _ in 0..100 {
        if query_status_raw(config_dir).is_none() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

pub fn wait_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    f()
}

pub fn linux_artifact(filename: &str, bytes: Vec<u8>) -> TestArtifact {
    TestArtifact {
        target: Target::new("linux", host_arch(), "linux-binary"),
        filename: filename.to_string(),
        bytes,
    }
}

pub fn mac_artifact(filename: &str, bytes: Vec<u8>) -> TestArtifact {
    TestArtifact {
        target: Target::new("macos", host_arch(), "macos-app"),
        filename: filename.to_string(),
        bytes,
    }
}

pub fn sign_raw_manifest(key: &SigningKey, raw: &[u8]) -> Vec<u8> {
    use ed25519_dalek::Signer;
    let sig = key.sign(raw);
    let envelope = serde_json::json!({
        "format": 1,
        "algorithm": "ed25519",
        "key_id": key_fingerprint(&key.verifying_key()),
        "manifest": encode_b64(raw),
        "signature": encode_b64(&sig.to_bytes()),
    });
    serde_json::to_vec(&envelope).unwrap()
}
