//! URLTest health checking and automatic/manual server selection.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::network;
use crate::parse::parse_url_host_port;
use crate::stream::Stream;
use crate::tls::{TlsOptions, connect_tls};

pub const DEFAULT_URLTEST_URL: &str = "https://www.gstatic.com/generate_204";
pub const DEFAULT_URLTEST_INTERVAL_SECS: u64 = 180;
pub const DEFAULT_URLTEST_TOLERANCE_MS: u16 = 50;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// One probe sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    /// Successful latency clamped to 1..=65535 ms; `None` means timeout/failure.
    pub latency_ms: Option<u16>,
    /// Explicit failure reason, distinguishing timeout from other errors.
    pub error: Option<String>,
    /// Network generation the probe started in.
    pub generation: u64,
    /// True when a network change occurred during the probe.
    pub stale: bool,
}

impl ProbeResult {
    pub fn is_timeout(&self) -> bool {
        self.error.as_deref() == Some("timeout")
    }

    pub fn is_success(&self) -> bool {
        self.latency_ms.is_some() && !self.stale
    }
}

/// Clamp a successful latency like sing-box URLTest: <1 ms becomes 1 ms,
/// >65535 ms becomes 65535 ms.
pub fn clamp_latency(elapsed: Duration) -> u16 {
    let millis = elapsed.as_millis();
    if millis < 1 {
        1
    } else if millis > u16::MAX as u128 {
        u16::MAX
    } else {
        millis as u16
    }
}

/// Probe a URL through one share link. Never falls back to direct.
pub async fn probe_link(link: &str, url: &str, timeout: Duration) -> ProbeResult {
    probe_link_inner(link, url, timeout, None).await
}

pub async fn probe_link_inner(
    link: &str,
    url: &str,
    timeout: Duration,
    pinned_sni: Option<&str>,
) -> ProbeResult {
    let generation = network::network_generation();
    let (host, port, tls_needed) = match parse_url_host_port(url) {
        Ok(v) => v,
        Err(e) => {
            return ProbeResult {
                latency_ms: None,
                error: Some(format!("invalid probe url: {e}")),
                generation,
                stale: false,
            };
        }
    };
    let parsed_url = match url::Url::parse(url) {
        Ok(u) => u,
        Err(e) => {
            return ProbeResult {
                latency_ms: None,
                error: Some(format!("invalid probe url: {e}")),
                generation,
                stale: false,
            };
        }
    };
    let path = if parsed_url.path().is_empty() {
        "/".to_string()
    } else {
        parsed_url.path().to_string()
    };
    let query = parsed_url
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let host_header = crate::parse::format_host_port(
        parsed_url.host_str().unwrap_or(&host),
        parsed_url.port_or_known_default().unwrap_or(port),
    );

    let started = Instant::now();
    let result = tokio::time::timeout(timeout, async {
        let stream = crate::connect(link, &host, port).await?;
        let mut stream: Box<dyn Stream> = if tls_needed {
            let sni = pinned_sni.unwrap_or(&host).to_string();
            let opts = TlsOptions {
                server_name: sni,
                alpn: vec!["http/1.1".to_string()],
                insecure: false,
            };
            Box::new(connect_tls(stream, &opts).await?)
        } else {
            stream
        };
        let request = format!(
            "GET {path}{query} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: singctl-urltest\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 8192 {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf);
        let status_line = head.lines().next().unwrap_or("");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "urltest: no HTTP status"))?;
        if !(200..400).contains(&status) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("urltest: HTTP status {status}"),
            ));
        }
        Ok::<(), io::Error>(())
    })
    .await;

    let stale = network::network_generation() != generation;
    match result {
        Ok(Ok(())) => ProbeResult {
            latency_ms: Some(clamp_latency(started.elapsed())),
            error: None,
            generation,
            stale,
        },
        Ok(Err(e)) => {
            let is_timeout = e.kind() == io::ErrorKind::TimedOut;
            ProbeResult {
                latency_ms: None,
                error: Some(if is_timeout {
                    "timeout".to_string()
                } else {
                    e.to_string()
                }),
                generation,
                stale,
            }
        }
        Err(_) => ProbeResult {
            latency_ms: None,
            error: Some("timeout".to_string()),
            generation,
            stale,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct URLTestParams {
    pub url: String,
    pub interval: Duration,
    pub tolerance_ms: u16,
}

impl Default for URLTestParams {
    fn default() -> Self {
        Self {
            url: DEFAULT_URLTEST_URL.to_string(),
            interval: Duration::from_secs(DEFAULT_URLTEST_INTERVAL_SECS),
            tolerance_ms: DEFAULT_URLTEST_TOLERANCE_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberState {
    pub tag: String,
    pub link: String,
    pub latency_ms: Option<u16>,
    pub error: Option<String>,
    pub last_checked_generation: u64,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct URLTestState {
    pub members: Vec<MemberState>,
    /// Effective active member tag.
    pub now: Option<String>,
    /// Explicit manual selection; preserved across automatic rounds.
    pub manual: Option<String>,
}

/// A URLTest failover group with manual pinning and tolerance-based switching.
pub struct URLTestGroup {
    pub params: URLTestParams,
    members: Vec<MemberState>,
    manual: Option<String>,
    now: Option<String>,
}

impl URLTestGroup {
    pub fn new(params: URLTestParams, links: Vec<(String, String)>) -> Self {
        let members = links
            .into_iter()
            .map(|(tag, link)| MemberState {
                tag,
                link,
                latency_ms: None,
                error: None,
                last_checked_generation: 0,
                stale: false,
            })
            .collect();
        Self {
            params,
            members,
            manual: None,
            now: None,
        }
    }

    pub fn state(&self) -> URLTestState {
        URLTestState {
            members: self.members.clone(),
            now: self.now.clone(),
            manual: self.manual.clone(),
        }
    }

    /// Manually pin a member. Preserved by later automatic updates.
    pub fn pin(&mut self, tag: &str) -> Result<(), String> {
        if !self.members.iter().any(|m| m.tag == tag) {
            return Err(format!("urltest: unknown member {tag}"));
        }
        self.manual = Some(tag.to_string());
        self.now = Some(tag.to_string());
        Ok(())
    }

    /// Return to automatic selection (manual pin cleared).
    pub fn clear_manual(&mut self) {
        self.manual = None;
    }

    pub fn manual(&self) -> Option<&str> {
        self.manual.as_deref()
    }

    pub fn current(&self) -> Option<&str> {
        self.now.as_deref()
    }

    /// Apply a probe result for a member. Results from an older network
    /// generation are ignored for selection and only marked stale.
    pub fn apply_result(&mut self, tag: &str, result: &ProbeResult) {
        let Some(member) = self.members.iter_mut().find(|m| m.tag == tag) else {
            return;
        };
        member.latency_ms = result.latency_ms;
        member.error = result.error.clone();
        member.last_checked_generation = result.generation;
        member.stale = result.stale || result.generation != network::network_generation();
        if member.stale {
            return;
        }
        let current_gen = result.generation;
        let manual = self.manual.clone();
        if manual.is_some() {
            self.now = manual;
            return;
        }
        // Automatic selection: only consider results from the current generation.
        let current_tag = self.now.clone();
        let mut current_latency: Option<u16> = None;
        let mut best_tag: Option<String> = current_tag.clone();
        let mut best_latency: Option<u16> = None;
        for m in &self.members {
            if m.last_checked_generation != current_gen || m.stale {
                continue;
            }
            if m.tag == current_tag.as_deref().unwrap_or("") {
                current_latency = m.latency_ms;
            }
            if let Some(lat) = m.latency_ms
                && best_latency.map(|b| lat < b).unwrap_or(true)
            {
                best_latency = Some(lat);
                best_tag = Some(m.tag.clone());
            }
        }
        match (
            current_tag.as_deref(),
            current_latency,
            best_latency,
            best_tag,
        ) {
            (_, Some(cur), Some(best), Some(best_tag)) => {
                if best_tag != current_tag.clone().unwrap_or_default()
                    && best.saturating_add(self.params.tolerance_ms) < cur
                {
                    self.now = Some(best_tag);
                }
            }
            (_, None, Some(_), Some(best_tag)) => {
                self.now = Some(best_tag);
            }
            (Some(tag), None, None, _) => {
                // All members failed: keep the last known tag (no direct fallback).
                self.now = Some(tag.to_string());
            }
            _ => {}
        }
    }

    /// Run one probe round for every member and update the state.
    pub async fn run_round(&mut self) -> URLTestState {
        let snapshot: Vec<(String, String)> = self
            .members
            .iter()
            .map(|m| (m.tag.clone(), m.link.clone()))
            .collect();
        let url = self.params.url.clone();
        let mut results = Vec::with_capacity(snapshot.len());
        for (tag, link) in snapshot {
            let r = probe_link(&link, &url, DEFAULT_PROBE_TIMEOUT).await;
            results.push((tag, r));
        }
        for (tag, r) in results {
            self.apply_result(&tag, &r);
        }
        self.state()
    }

    /// Spawn periodic URLTest rounds. Returns a watch receiver of state and the
    /// task handle. The task stops when the receiver is dropped.
    pub fn spawn(
        self,
        mut shutdown: watch::Receiver<bool>,
    ) -> (watch::Receiver<URLTestState>, tokio::task::JoinHandle<()>) {
        let initial = self.state();
        let (tx, rx) = watch::channel(initial);
        let group = Arc::new(tokio::sync::Mutex::new(self));
        let handle = tokio::spawn(async move {
            let interval = group
                .lock()
                .await
                .params
                .interval
                .max(Duration::from_secs(1));
            let mut ticker = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { break; }
                    }
                    _ = ticker.tick() => {
                        let state = group.lock().await.run_round().await;
                        let _ = tx.send(state);
                    }
                }
            }
        });
        (rx, handle)
    }
}
