//! Minimal HTTPS/1.1 GET client built on rustls and OS sockets.
//!
//! Only HTTPS URLs on an explicit host allowlist are accepted, redirects are
//! re-validated, and bodies are always read through a hard size limit and a
//! total deadline. No shell or external `curl` process is involved.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use url::Url;

use crate::error::{Result, UpdateError};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_STATUS_LINE_BYTES: usize = 8 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 256;

#[derive(Debug, Clone)]
pub enum TlsRoots {
    /// Public Mozilla root set bundled with the crate (production default).
    Webpki,
    /// Explicit DER trust anchors (isolated loopback tests only).
    Custom(Vec<Vec<u8>>),
}

#[allow(deprecated)]
pub fn build_tls_config(roots: &TlsRoots) -> Result<Arc<ClientConfig>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut store = RootCertStore::empty();
    match roots {
        TlsRoots::Webpki => {
            store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        TlsRoots::Custom(certs) => {
            if certs.is_empty() {
                return Err(UpdateError::new("no TLS trust anchors configured"));
            }
            for der in certs {
                store
                    .add(CertificateDer::from(der.clone()))
                    .map_err(|e| UpdateError::new(format!("invalid TLS trust anchor: {e}")))?;
            }
        }
    }
    let config = ClientConfig::builder()
        .with_root_certificates(store)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

pub fn host_allowed(url: &Url, allowed_hosts: &[String]) -> Result<()> {
    if url.scheme() != "https" {
        return Err(UpdateError::new(format!(
            "refusing non-HTTPS update URL scheme {:?}",
            url.scheme()
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UpdateError::new(
            "refusing update URL that embeds credentials",
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| UpdateError::new("update URL has no host"))?
        .to_ascii_lowercase();
    if !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return Err(UpdateError::new(format!(
            "refusing update URL on host {host:?}: not an allowed GitHub host"
        )));
    }
    Ok(())
}

pub fn validate_update_url(url: &Url, allowed_hosts: &[String]) -> Result<()> {
    host_allowed(url, allowed_hosts)
}

/// Fixed response header list; lookup is case-insensitive.
#[derive(Debug, Clone, Default)]
pub struct Headers(pub Vec<(String, String)>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn get_all(&self, name: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

struct Deadline {
    start: Instant,
    limit: Duration,
}

impl Deadline {
    fn new(limit: Duration) -> Self {
        Self {
            start: Instant::now(),
            limit,
        }
    }

    fn remaining(&self) -> io::Result<Duration> {
        let elapsed = self.start.elapsed();
        if elapsed >= self.limit {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTPS request exceeded its total time limit",
            ))
        } else {
            Ok(self.limit - elapsed)
        }
    }

    fn check(&self) -> io::Result<()> {
        self.remaining().map(|_| ())
    }
}

enum Framing {
    Plain { remaining: Option<u64> },
    Chunked(ChunkState),
}

enum ChunkState {
    Size,
    Data { remaining: u64 },
    DataCrlf,
    Trailers,
    Done,
}

struct BodyReader {
    reader: BufReader<StreamOwned<ClientConnection, TcpStream>>,
    framing: Framing,
    deadline: Deadline,
}

impl Read for BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.deadline.check()?;
        loop {
            match &mut self.framing {
                Framing::Plain { remaining } => {
                    let want = match remaining {
                        Some(0) => return Ok(0),
                        Some(rem) => buf.len().min(*rem as usize),
                        None => buf.len(),
                    };
                    let n = self.reader.read(&mut buf[..want])?;
                    if n == 0 {
                        if let Some(rem) = remaining {
                            if *rem != 0 {
                                return Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "HTTPS response ended before Content-Length was satisfied",
                                ));
                            }
                        }
                        return Ok(0);
                    }
                    if let Some(rem) = remaining {
                        *rem -= n as u64;
                    }
                    return Ok(n);
                }
                Framing::Chunked(state) => match state {
                    ChunkState::Done => return Ok(0),
                    ChunkState::Size => {
                        let line = read_line_limited(&mut self.reader, MAX_CHUNK_LINE_BYTES)?;
                        let size_part = line.split(';').next().unwrap_or("").trim().to_string();
                        if size_part.is_empty() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "empty HTTP chunk size",
                            ));
                        }
                        let size = u64::from_str_radix(&size_part, 16).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP chunk size")
                        })?;
                        if size == 0 {
                            *state = ChunkState::Trailers;
                        } else {
                            *state = ChunkState::Data { remaining: size };
                        }
                    }
                    ChunkState::Data { remaining } => {
                        let want = buf.len().min(*remaining as usize);
                        let n = self.reader.read(&mut buf[..want])?;
                        if n == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "HTTPS chunked response ended early",
                            ));
                        }
                        *remaining -= n as u64;
                        if *remaining == 0 {
                            *state = ChunkState::DataCrlf;
                        }
                        return Ok(n);
                    }
                    ChunkState::DataCrlf => {
                        let mut crlf = [0u8; 2];
                        self.reader.read_exact(&mut crlf)?;
                        if &crlf != b"\r\n" {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "malformed HTTP chunk terminator",
                            ));
                        }
                        *state = ChunkState::Size;
                    }
                    ChunkState::Trailers => loop {
                        let line = read_line_limited(&mut self.reader, MAX_CHUNK_LINE_BYTES)?;
                        if line.trim().is_empty() {
                            *state = ChunkState::Done;
                            break;
                        }
                    },
                },
            }
        }
    }
}

fn read_line_limited<R: BufRead>(reader: &mut R, max: usize) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if line.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected end of HTTPS stream",
                ));
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if line.len() + take > max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTPS response line is too long",
                ));
            }
            line.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if line.len() + len > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTPS response line is too long",
            ));
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
    String::from_utf8(line)
        .map(|s| s.trim_end_matches(['\r', '\n']).to_string())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTPS response line"))
}

pub struct HttpResponse {
    pub status: u16,
    pub final_url: Url,
    pub headers: Headers,
    body: BodyReader,
}

impl HttpResponse {
    /// Read the complete response body up to `max_bytes`. Exceeding the limit is
    /// an error, never a silently truncated success.
    pub fn read_limited(&mut self, max_bytes: u64) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = self.body.read(&mut buf).map_err(io_http_error)?;
            if n == 0 {
                break;
            }
            if out.len() as u64 + n as u64 > max_bytes {
                return Err(UpdateError::new(format!(
                    "HTTPS response exceeds the {} byte limit",
                    max_bytes
                )));
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    /// Stream the body into `sink`, enforcing `max_bytes` and the total deadline.
    pub fn stream_limited(
        &mut self,
        max_bytes: u64,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<u64> {
        let mut total = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = self.body.read(&mut buf).map_err(io_http_error)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > max_bytes {
                return Err(UpdateError::new(format!(
                    "downloaded package exceeds the allowed {} byte limit",
                    max_bytes
                )));
            }
            sink(&buf[..n])?;
        }
        Ok(total)
    }
}

fn io_http_error(err: io::Error) -> UpdateError {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            UpdateError::new("HTTPS request timed out or was interrupted")
        }
        _ => UpdateError::new(format!("HTTPS response error: {err}")),
    }
}

#[derive(Debug, Clone)]
pub struct HttpsClient {
    tls: Arc<ClientConfig>,
    connect_timeout: Duration,
    request_timeout: Duration,
    max_redirects: usize,
}

impl HttpsClient {
    pub fn new(
        roots: &TlsRoots,
        connect_timeout: Duration,
        request_timeout: Duration,
        max_redirects: usize,
    ) -> Result<Self> {
        let tls = build_tls_config(roots)?;
        Ok(Self {
            tls,
            connect_timeout,
            request_timeout,
            max_redirects,
        })
    }

    /// GET a URL, following at most `max_redirects` redirects. Every URL
    /// (initial and each redirect) must stay on the HTTPS allowlist.
    pub fn get(
        &self,
        initial_url: &Url,
        extra_headers: &[(&str, &str)],
        allowed_hosts: &[String],
        max_redirects: usize,
    ) -> Result<HttpResponse> {
        let mut current = initial_url.clone();
        let limit = max_redirects.min(self.max_redirects);
        let mut redirects = 0usize;
        loop {
            host_allowed(&current, allowed_hosts)?;
            let response = self.get_once(&current, extra_headers)?;
            match response.status {
                301 | 302 | 303 | 307 | 308 => {
                    if redirects >= limit {
                        return Err(UpdateError::new(
                            "HTTPS redirect limit exceeded while fetching update data",
                        ));
                    }
                    let location = response.headers.get("location").ok_or_else(|| {
                        UpdateError::new("HTTPS redirect response is missing a Location header")
                    })?;
                    let next = current.join(location).map_err(|_| {
                        UpdateError::new("HTTPS redirect returned an invalid Location URL")
                    })?;
                    host_allowed(&next, allowed_hosts)?;
                    if next.scheme() != "https" {
                        return Err(UpdateError::new(
                            "refusing redirect from HTTPS to a non-HTTPS URL",
                        ));
                    }
                    redirects += 1;
                    current = next;
                }
                _ => {
                    let mut response = response;
                    response.final_url = current;
                    return Ok(response);
                }
            }
        }
    }

    fn get_once(&self, url: &Url, extra_headers: &[(&str, &str)]) -> Result<HttpResponse> {
        let host = url
            .host_str()
            .ok_or_else(|| UpdateError::new("update URL has no host"))?
            .to_string();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| UpdateError::new("update URL has no port"))?;
        let server_name = ServerName::try_from(host.clone())
            .map_err(|_| UpdateError::new("update URL host is not a valid TLS server name"))?;
        let deadline = Deadline::new(self.request_timeout);

        let addrs: Vec<_> = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| UpdateError::new(format!("could not resolve {host}: {e}")))?
            .collect();
        if addrs.is_empty() {
            return Err(UpdateError::new(format!(
                "no network address found for {host}"
            )));
        }
        let mut last_err = None;
        let mut stream_opt = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.connect_timeout) {
                Ok(stream) => {
                    stream_opt = Some(stream);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = stream_opt.ok_or_else(|| {
            UpdateError::new(format!(
                "could not connect to {host}: {}",
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "connection failed".to_string())
            ))
        })?;
        let remaining = deadline
            .remaining()
            .map_err(|e| UpdateError::new(format!("HTTPS request timed out: {e}")))?;
        let _ = tcp.set_read_timeout(Some(remaining.max(Duration::from_millis(1))));
        let _ = tcp.set_write_timeout(Some(remaining.max(Duration::from_millis(1))));

        let conn = ClientConnection::new(self.tls.clone(), server_name)
            .map_err(|e| UpdateError::new(format!("TLS setup failed: {e}")))?;
        let mut tls = StreamOwned::new(conn, tcp);

        let mut path = url.path().to_string();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(query) = url.query() {
            path.push('?');
            path.push_str(query);
        }
        let default_port = port == 443;
        let host_header = if default_port {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: singctl-update/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
            env!("CARGO_PKG_VERSION")
        );
        for (name, value) in extra_headers {
            if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                return Err(UpdateError::new("refusing header with control characters"));
            }
            request.push_str(name);
            request.push_str(": ");
            request.push_str(value);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        tls.write_all(request.as_bytes())
            .map_err(|e| UpdateError::new(format!("HTTPS request write failed: {e}")))?;
        tls.flush()
            .map_err(|e| UpdateError::new(format!("HTTPS request flush failed: {e}")))?;

        let mut reader = BufReader::new(tls);
        deadline
            .remaining()
            .map_err(|e| UpdateError::new(format!("HTTPS request timed out: {e}")))?;
        let status_line =
            read_line_limited(&mut reader, MAX_STATUS_LINE_BYTES).map_err(io_http_error)?;
        let mut parts = status_line.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") {
            return Err(UpdateError::new(format!(
                "unexpected HTTPS response status line {status_line:?}"
            )));
        }
        let status: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| UpdateError::new("invalid HTTPS response status code"))?;

        let mut headers = Headers::default();
        let mut header_bytes = status_line.len() + 2;
        loop {
            deadline
                .remaining()
                .map_err(|e| UpdateError::new(format!("HTTPS request timed out: {e}")))?;
            let line = read_line_limited(&mut reader, MAX_HEADER_BYTES).map_err(io_http_error)?;
            header_bytes += line.len() + 2;
            if header_bytes > MAX_HEADER_BYTES {
                return Err(UpdateError::new("HTTPS response headers are too large"));
            }
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                return Err(UpdateError::new("malformed HTTPS response header"));
            };
            headers
                .0
                .push((name.trim().to_string(), value.trim().to_string()));
        }

        if let Some(encoding) = headers.get("content-encoding") {
            if !encoding.eq_ignore_ascii_case("identity") && !encoding.is_empty() {
                return Err(UpdateError::new(format!(
                    "unsupported HTTPS content encoding {encoding:?}"
                )));
            }
        }

        let transfer_chunked = headers.get_all("transfer-encoding").iter().any(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("chunked"))
        });
        let framing = if transfer_chunked {
            Framing::Chunked(ChunkState::Size)
        } else {
            let content_lengths = headers.get_all("content-length");
            let remaining = if content_lengths.is_empty() {
                None
            } else {
                let mut parsed: Option<u64> = None;
                for raw in content_lengths {
                    for part in raw.split(',') {
                        let val: u64 = part
                            .trim()
                            .parse()
                            .map_err(|_| UpdateError::new("invalid HTTPS Content-Length header"))?;
                        if let Some(prev) = parsed {
                            if prev != val {
                                return Err(UpdateError::new(
                                    "conflicting HTTPS Content-Length headers",
                                ));
                            }
                        }
                        parsed = Some(val);
                    }
                }
                parsed
            };
            // 304 and 1xx/204 responses carry no body regardless of headers.
            if status == 304 || status == 204 || (100..200).contains(&status) {
                Framing::Plain { remaining: Some(0) }
            } else {
                Framing::Plain { remaining }
            }
        };

        Ok(HttpResponse {
            status,
            final_url: url.clone(),
            headers,
            body: BodyReader {
                reader,
                framing,
                deadline,
            },
        })
    }
}
