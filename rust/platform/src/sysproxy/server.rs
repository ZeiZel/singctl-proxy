use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindErrorKind {
    AddrInUse,
    Other,
}

#[derive(Clone, Debug)]
pub struct BindError {
    pub kind: BindErrorKind,
    pub message: String,
}

struct RunningServer {
    port: u16,
    body: Arc<RwLock<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop eagerly so shutdown does not wait for its poll
        // interval.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Clone)]
struct CandidateInner {
    port: u16,
    body: Arc<RwLock<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

pub struct PacCandidate {
    inner: Option<CandidateInner>,
}

impl Drop for PacCandidate {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.as_ref() {
            inner.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", inner.port));
            if let Some(h) = inner.handle.lock().unwrap().take() {
                let _ = h.join();
            }
        }
    }
}

impl PacCandidate {
    pub fn port(&self) -> u16 {
        self.inner.as_ref().map(|i| i.port).unwrap_or(0)
    }
}

pub struct PacServer {
    inner: Mutex<Option<RunningServer>>,
}

impl Default for PacServer {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

impl PacServer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn url(&self) -> String {
        let guard = self.inner.lock().unwrap();
        match guard.as_ref() {
            Some(s) => format!("http://127.0.0.1:{}/proxy.pac", s.port),
            None => String::new(),
        }
    }

    pub fn port(&self) -> Option<u16> {
        self.inner.lock().unwrap().as_ref().map(|s| s.port)
    }

    pub fn prepare(&self, port: u16, body: &[u8]) -> Result<Option<PacCandidate>, BindError> {
        let guard = self.inner.lock().unwrap();
        if let Some(running) = guard.as_ref()
            && (port == 0 || running.port == port)
        {
            return Ok(None);
        }
        let addr = format!("127.0.0.1:{port}");
        let listener = TcpListener::bind(&addr).map_err(|e| BindError {
            kind: if e.kind() == io::ErrorKind::AddrInUse {
                BindErrorKind::AddrInUse
            } else {
                BindErrorKind::Other
            },
            message: if e.kind() == io::ErrorKind::AddrInUse {
                format!("sysproxy: pac server listen on {port}: address already in use ({e})")
            } else {
                format!("sysproxy: pac server listen on {port}: {e}")
            },
        })?;
        let bound_port = listener
            .local_addr()
            .map_err(|e| BindError {
                kind: BindErrorKind::Other,
                message: format!("sysproxy: pac server local_addr: {e}"),
            })?
            .port();
        listener.set_nonblocking(true).map_err(|e| BindError {
            kind: BindErrorKind::Other,
            message: format!("sysproxy: pac server nonblocking {port}: {e}"),
        })?;
        let content = Arc::new(RwLock::new(body.to_vec()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn_accept_loop(listener, content.clone(), stop.clone());
        Ok(Some(PacCandidate {
            inner: Some(CandidateInner {
                port: bound_port,
                body: content,
                stop,
                handle: Arc::new(Mutex::new(Some(handle))),
            }),
        }))
    }

    pub fn candidate_url(&self, candidate: &Option<PacCandidate>) -> String {
        if let Some(c) = candidate
            && let Some(inner) = c.inner.as_ref()
        {
            return format!("http://127.0.0.1:{}/proxy.pac", inner.port);
        }
        self.url()
    }

    pub fn commit(&self, candidate: Option<PacCandidate>, body: &[u8]) {
        let mut guard = self.inner.lock().unwrap();
        if let Some(mut c) = candidate
            && let Some(inner) = c.inner.take()
        {
            let handle = inner.handle.lock().unwrap().take();
            let new_server = RunningServer {
                port: inner.port,
                body: inner.body,
                stop: inner.stop,
                handle,
            };
            let old = guard.replace(new_server);
            drop(old);
        }
        if let Some(running) = guard.as_ref()
            && let Ok(mut b) = running.body.write()
        {
            *b = body.to_vec();
        }
    }

    pub fn abort(&self, candidate: &mut Option<PacCandidate>) {
        // Dropping the candidate stops its listener and joins the accept
        // thread; taking it ensures a second abort is a no-op.
        candidate.take();
    }

    pub fn close(&self) -> Result<(), String> {
        let old = self.inner.lock().unwrap().take();
        drop(old);
        Ok(())
    }

    /// Update the body served by an already-running listener (used to verify
    /// a replacement PAC on the same pinned port before applying the URL).
    pub fn set_body(&self, body: &[u8]) {
        let guard = self.inner.lock().unwrap();
        if let Some(running) = guard.as_ref()
            && let Ok(mut b) = running.body.write()
        {
            *b = body.to_vec();
        }
    }

    pub fn snapshot_body(&self) -> Option<Vec<u8>> {
        let guard = self.inner.lock().unwrap();
        guard
            .as_ref()
            .and_then(|r| r.body.read().ok().map(|b| b.clone()))
    }

    pub fn answers(&self) -> bool {
        let url = self.url();
        if url.is_empty() {
            return false;
        }
        probe_url(&url, 500).is_ok()
    }

    pub fn probe_candidate(&self, candidate: &Option<PacCandidate>, expected_body: &[u8]) -> bool {
        let url = self.candidate_url(candidate);
        match probe_url(&url, 1000) {
            Ok((status, body)) => status == 200 && body == expected_body,
            Err(_) => false,
        }
    }
}

fn spawn_accept_loop(
    listener: TcpListener,
    body: Arc<RwLock<Vec<u8>>>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let body = body.clone();
                    thread::spawn(move || {
                        let _ = serve_connection(stream, body);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    })
}

fn serve_connection(mut stream: TcpStream, body: Arc<RwLock<Vec<u8>>>) -> io::Result<()> {
    // Accepted sockets can inherit O_NONBLOCK from the polling listener on
    // some platforms; force blocking mode before applying read timeouts so the
    // request line is not missed on a WouldBlock race.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 4096];
    let mut req = Vec::new();
    // Read only the request line + headers up to a small bound.
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                req.extend_from_slice(&buf[..n]);
                if req.len() >= 16384 || req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(e) => return Err(e),
        }
    }
    let first_line = String::from_utf8_lossy(&req)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let (status_line, content_type, payload): (&str, &str, Vec<u8>) =
        if method == "GET" && target == "/proxy.pac" {
            (
                "HTTP/1.1 200 OK",
                "application/x-ns-proxy-autoconfig",
                body.read().map(|b| b.clone()).unwrap_or_default(),
            )
        } else {
            (
                "HTTP/1.1 404 Not Found",
                "text/plain",
                b"not found\n".to_vec(),
            )
        };
    let response = format!(
        "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()
}

/// Loopback HTTP probe with hard timeout. Returns (status code, body) only for
/// canonical http://127.0.0.1:<port>/proxy.pac URLs (no redirects accepted).
pub fn probe_url(url: &str, timeout_ms: u64) -> Result<(u16, Vec<u8>), String> {
    let rest = url
        .strip_prefix("http://127.0.0.1:")
        .ok_or_else(|| format!("sysproxy: probe refusing non-loopback URL {url}"))?;
    let (port_s, path) = rest
        .split_once('/')
        .ok_or_else(|| format!("sysproxy: invalid PAC URL {url}"))?;
    if path != "proxy.pac" {
        return Err(format!("sysproxy: invalid PAC path in {url}"));
    }
    let port: u16 = port_s
        .parse()
        .map_err(|_| format!("sysproxy: invalid PAC port in {url}"))?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_millis(timeout_ms);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("sysproxy: PAC probe connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream
        .write_all(b"GET /proxy.pac HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .map_err(|e| format!("sysproxy: PAC probe write: {e}"))?;
    let mut resp = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut total = 0usize;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if total > 4 * 1024 * 1024 {
                    return Err("sysproxy: PAC response too large".to_string());
                }
                resp.extend_from_slice(&chunk[..n]);
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                return Err("sysproxy: PAC probe timed out".to_string());
            }
            Err(e) => return Err(format!("sysproxy: PAC probe read: {e}")),
        }
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "sysproxy: malformed PAC HTTP response".to_string())?;
    let header = String::from_utf8_lossy(&resp[..split]);
    let status: u16 = header
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "sysproxy: malformed PAC status line".to_string())?;
    Ok((status, resp[split + 4..].to_vec()))
}

/// TCP connect test used by stale-PAC cleanup; distinguishes ECONNREFUSED
/// from live/ambiguous endpoints.
pub fn endpoint_refused(addr: &str) -> bool {
    let timeout = Duration::from_millis(250);
    let target: std::net::SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    match TcpStream::connect_timeout(&target, timeout) {
        Ok(_) => false,
        Err(e) => e.kind() == io::ErrorKind::ConnectionRefused,
    }
}
