use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::engine_bridge::{BoxStream, Connector};
use crate::firewall::Rule;
use crate::protocol::label_of;
use crate::settings::{
    DEFAULT_URLTEST_INTERVAL, DEFAULT_URLTEST_TOLERANCE, DEFAULT_URLTEST_URL, parse_go_duration,
};
use crate::util::format_time;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyMember {
    pub tag: String,
    pub index: usize,
    pub name: String,
    pub delay: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyGroup {
    pub available: bool,
    pub auto: bool,
    pub selected: String,
    pub members: Vec<ProxyMember>,
}

#[derive(Debug, Clone, Default)]
pub struct ProbeResult {
    pub ok: bool,
    pub delay_ms: i32,
    pub delay_us: u64,
    pub error: String,
    pub at: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct SelectionState {
    pub auto: bool,
    pub selected: String, // configured selector: "auto" or "proxy-N"
    pub active_index: usize,
    pub probes: Vec<ProbeResult>,
}

pub struct RouteState {
    pub connector: Arc<dyn Connector>,
    links: RwLock<Vec<String>>,
    selection: RwLock<SelectionState>,
    firewall: RwLock<Vec<Rule>>,
    generation: AtomicU64,
    pub probe_url: RwLock<String>,
    pub probe_interval: RwLock<String>,
    pub probe_tolerance_ms: RwLock<i32>,
}

impl RouteState {
    pub fn new(connector: Arc<dyn Connector>) -> Self {
        Self {
            connector,
            links: RwLock::new(Vec::new()),
            selection: RwLock::new(SelectionState {
                auto: true,
                selected: "auto".into(),
                active_index: 0,
                probes: Vec::new(),
            }),
            firewall: RwLock::new(Vec::new()),
            generation: AtomicU64::new(1),
            probe_url: RwLock::new(String::new()),
            probe_interval: RwLock::new(String::new()),
            probe_tolerance_ms: RwLock::new(0),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn links(&self) -> Vec<String> {
        self.links.read().unwrap().clone()
    }

    pub fn set_links(&self, new_links: Vec<String>) {
        let mut links = self.links.write().unwrap();
        *links = new_links;
        let n = links.len();
        let mut sel = self.selection.write().unwrap();
        sel.probes = vec![ProbeResult::default(); n];
        if n < 2 {
            sel.auto = true;
            sel.selected = if n == 0 {
                String::new()
            } else {
                "proxy".into()
            };
            sel.active_index = 0;
        } else {
            // Preserve a manual selection only when its member still exists.
            if !sel.auto {
                if let Some(idx) = parse_tag_index(&sel.selected) {
                    if idx < n {
                        sel.active_index = idx;
                    } else {
                        sel.auto = true;
                        sel.selected = "auto".into();
                        sel.active_index = 0;
                    }
                } else {
                    sel.auto = true;
                    sel.selected = "auto".into();
                    sel.active_index = 0;
                }
            } else {
                sel.selected = "auto".into();
                if sel.active_index >= n {
                    sel.active_index = 0;
                }
            }
        }
        drop(sel);
        drop(links);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn restore_selected(&self, tag: &str) -> bool {
        let n = self.links.read().unwrap().len();
        if n < 2 {
            return false;
        }
        if tag == "auto" {
            let mut sel = self.selection.write().unwrap();
            sel.auto = true;
            sel.selected = "auto".into();
            return true;
        }
        if let Some(idx) = parse_tag_index(tag)
            && idx < n
        {
            let mut sel = self.selection.write().unwrap();
            sel.auto = false;
            sel.selected = tag.to_string();
            sel.active_index = idx;
            return true;
        }
        false
    }

    pub fn firewall_rules(&self) -> Vec<Rule> {
        self.firewall.read().unwrap().clone()
    }

    pub fn set_firewall_rules(&self, rules: Vec<Rule>) {
        *self.firewall.write().unwrap() = rules;
    }

    pub fn probe_settings(&self) -> (String, Duration, i32) {
        let url = {
            let s = self.probe_url.read().unwrap().trim().to_string();
            if s.is_empty() {
                DEFAULT_URLTEST_URL.to_string()
            } else {
                s
            }
        };
        let interval = {
            let s = self.probe_interval.read().unwrap().trim().to_string();
            if s.is_empty() {
                DEFAULT_URLTEST_INTERVAL.to_string()
            } else {
                s
            }
        };
        let interval = parse_go_duration(&interval).unwrap_or(Duration::from_secs(180));
        let tol = {
            let t = *self.probe_tolerance_ms.read().unwrap();
            if t == 0 { DEFAULT_URLTEST_TOLERANCE } else { t }
        };
        (url, interval, tol)
    }

    pub fn set_probe_settings(&self, url: &str, interval: &str, tolerance: i32) {
        *self.probe_url.write().unwrap() = url.to_string();
        *self.probe_interval.write().unwrap() = interval.to_string();
        *self.probe_tolerance_ms.write().unwrap() = tolerance;
    }

    pub fn reset_probes(&self) {
        let n = self.links.read().unwrap().len();
        self.selection.write().unwrap().probes = vec![ProbeResult::default(); n];
    }

    pub fn select(&self, tag: &str) -> Result<(), String> {
        let links = self.links.read().unwrap().clone();
        if links.len() < 2 {
            return Err("proxy selection needs more than one server loaded".into());
        }
        let tag = tag.trim();
        let mut valid = vec!["auto".to_string()];
        for i in 0..links.len() {
            valid.push(format!("proxy-{}", i));
        }
        if tag != "auto" {
            match parse_tag_index(tag) {
                Some(idx) if idx < links.len() => {}
                _ => {
                    return Err(format!(
                        "unknown proxy {:?}; valid members: {}",
                        tag,
                        valid.join(", ")
                    ));
                }
            }
        }
        let mut sel = self.selection.write().unwrap();
        if tag == "auto" {
            sel.auto = true;
            sel.selected = "auto".into();
        } else {
            sel.auto = false;
            sel.selected = tag.to_string();
            sel.active_index = parse_tag_index(tag).unwrap_or(0);
        }
        Ok(())
    }

    pub fn apply_probe(&self, idx: usize, result: ProbeResult, tol_ms: i32) {
        let n = self.links.read().unwrap().len();
        if idx >= n {
            return;
        }
        let mut sel = self.selection.write().unwrap();
        if sel.probes.len() != n {
            sel.probes.resize(n, ProbeResult::default());
        }
        sel.probes[idx] = result;
        if sel.auto && n >= 2 {
            let mut best: Option<(usize, u64)> = None;
            for (i, p) in sel.probes.iter().enumerate() {
                if p.ok {
                    let better = match best {
                        None => true,
                        Some((_, d)) => p.delay_us < d,
                    };
                    if better {
                        best = Some((i, p.delay_us));
                    }
                }
            }
            if let Some((best_idx, best_us)) = best {
                let cur_ok = sel
                    .probes
                    .get(sel.active_index)
                    .map(|p| p.ok)
                    .unwrap_or(false);
                if !cur_ok || sel.active_index >= n {
                    sel.active_index = best_idx;
                } else {
                    let cur_us = sel.probes[sel.active_index].delay_us;
                    let tol_us = (tol_ms.max(0) as u64) * 1000;
                    if best_us + tol_us < cur_us {
                        sel.active_index = best_idx;
                    }
                }
            } else if sel.active_index >= n {
                sel.active_index = 0;
            }
        }
    }

    /// Returns a snapshot for PROXY-GROUP (assumes API enabled check was done
    /// by the caller).
    pub fn group(&self) -> ProxyGroup {
        let links = self.links.read().unwrap().clone();
        if links.len() < 2 {
            return ProxyGroup {
                available: false,
                auto: false,
                selected: String::new(),
                members: Vec::new(),
            };
        }
        let sel = self.selection.read().unwrap().clone();
        let probs = if sel.probes.len() == links.len() {
            sel.probes.clone()
        } else {
            vec![ProbeResult::default(); links.len()]
        };
        let auto = sel.auto;
        let effective_idx = if auto {
            sel.active_index.min(links.len() - 1)
        } else {
            parse_tag_index(&sel.selected)
                .unwrap_or(sel.active_index)
                .min(links.len() - 1)
        };
        let selected = format!("proxy-{}", effective_idx);
        let mut members = Vec::with_capacity(links.len());
        for (i, link) in links.iter().enumerate() {
            let name = {
                let l = label_of(link);
                if l.is_empty() {
                    format!("proxy-{}", i)
                } else {
                    l
                }
            };
            let p = &probs[i];
            let (delay, error) = if p.ok {
                (p.delay_ms.max(1), String::new())
            } else if p.error.is_empty() {
                (0, String::new())
            } else {
                (0, p.error.clone())
            };
            members.push(ProxyMember {
                tag: format!("proxy-{}", i),
                index: i,
                name,
                delay,
                error,
            });
        }
        // If auto has never been probed, default active to 0.
        let selected = if auto && probs.iter().all(|p| !p.ok) {
            format!("proxy-{}", sel.active_index.min(links.len() - 1))
        } else {
            selected
        };
        ProxyGroup {
            available: true,
            auto,
            selected,
            members,
        }
    }

    pub fn effective_tag(&self) -> Option<String> {
        let links = self.links.read().unwrap();
        if links.is_empty() {
            return None;
        }
        if links.len() == 1 {
            return Some("proxy".into());
        }
        let sel = self.selection.read().unwrap();
        if sel.auto {
            Some(format!("proxy-{}", sel.active_index.min(links.len() - 1)))
        } else {
            Some(sel.selected.clone())
        }
    }

    /// Select and connect through the engine. Never falls back to direct
    /// egress: if there is no link, the selected/all members fail, the caller
    /// receives an error and the client connection is closed.
    pub async fn connect_through(
        &self,
        host: &str,
        port: u16,
    ) -> Result<(BoxStream, String), String> {
        let links = self.links.read().unwrap().clone();
        if links.is_empty() {
            return Err(
                "no key or subscription configured — refusing to connect (no direct fallback)"
                    .into(),
            );
        }
        let order: Vec<usize> = if links.len() == 1 {
            vec![0]
        } else {
            let sel = self.selection.read().unwrap().clone();
            if !sel.auto {
                match parse_tag_index(&sel.selected) {
                    Some(idx) if idx < links.len() => vec![idx],
                    _ => {
                        return Err(format!(
                            "selected proxy {:?} is not loaded — retry or switch to auto",
                            sel.selected
                        ));
                    }
                }
            } else {
                let mut idxs: Vec<usize> = (0..links.len()).collect();
                let probes = if sel.probes.len() == links.len() {
                    sel.probes.clone()
                } else {
                    vec![ProbeResult::default(); links.len()]
                };
                idxs.sort_by_key(|&i| {
                    let p = &probes[i];
                    if p.ok {
                        (0u8, p.delay_us)
                    } else if p.error.is_empty() {
                        (1u8, i as u64)
                    } else {
                        (2u8, i as u64)
                    }
                });
                idxs
            }
        };
        let mut last_err = String::new();
        for idx in order {
            let link = &links[idx];
            let tag = if links.len() == 1 {
                "proxy".to_string()
            } else {
                format!("proxy-{}", idx)
            };
            let fut = self.connector.connect(link.clone(), host.to_string(), port);
            match tokio::time::timeout(Duration::from_secs(12), fut).await {
                Ok(Ok(stream)) => {
                    if links.len() > 1 {
                        let mut sel = self.selection.write().unwrap();
                        if sel.auto {
                            sel.active_index = idx;
                        }
                    }
                    return Ok((stream, tag));
                }
                Ok(Err(e)) => {
                    last_err = format!("{}: {}", tag, e);
                }
                Err(_) => {
                    last_err = format!("{}: connect timed out", tag);
                }
            }
        }
        Err(format!(
            "all configured servers failed — refusing direct fallback ({})",
            last_err
        ))
    }

    /// Select and connect a UDP relay through the engine. Never falls back to
    /// direct egress: missing links, unsupported protocol UDP or exhausted
    /// failover members fail closed with an explicit error.
    pub async fn connect_udp_through(
        &self,
        host: &str,
        port: u16,
    ) -> Result<(Box<dyn crate::engine_bridge::UdpRelay>, String), String> {
        let links = self.links.read().unwrap().clone();
        if links.is_empty() {
            return Err("no key or subscription configured — refusing UDP direct fallback".into());
        }
        let order: Vec<usize> = if links.len() == 1 {
            vec![0]
        } else {
            let sel = self.selection.read().unwrap().clone();
            if !sel.auto {
                match parse_tag_index(&sel.selected) {
                    Some(idx) if idx < links.len() => vec![idx],
                    _ => {
                        return Err(format!(
                            "selected proxy {:?} is not loaded — retry or switch to auto",
                            sel.selected
                        ));
                    }
                }
            } else {
                let mut idxs: Vec<usize> = (0..links.len()).collect();
                let probes = if sel.probes.len() == links.len() {
                    sel.probes.clone()
                } else {
                    vec![ProbeResult::default(); links.len()]
                };
                idxs.sort_by_key(|&i| {
                    let p = &probes[i];
                    if p.ok {
                        (0u8, p.delay_us)
                    } else if p.error.is_empty() {
                        (1u8, i as u64)
                    } else {
                        (2u8, i as u64)
                    }
                });
                idxs
            }
        };
        let mut last_err = String::new();
        for idx in order {
            let link = &links[idx];
            let tag = if links.len() == 1 {
                "proxy".to_string()
            } else {
                format!("proxy-{}", idx)
            };
            let fut = self
                .connector
                .connect_udp(link.clone(), host.to_string(), port);
            match tokio::time::timeout(Duration::from_secs(12), fut).await {
                Ok(Ok(relay)) => {
                    if links.len() > 1 {
                        let mut sel = self.selection.write().unwrap();
                        if sel.auto {
                            sel.active_index = idx;
                        }
                    }
                    return Ok((relay, tag));
                }
                Ok(Err(e)) => {
                    last_err = format!("{}: {}", tag, e);
                }
                Err(_) => {
                    last_err = format!("{}: UDP connect timed out", tag);
                }
            }
        }
        Err(format!(
            "all configured servers failed UDP relay — refusing direct fallback ({})",
            last_err
        ))
    }
}

pub fn parse_tag_index(tag: &str) -> Option<usize> {
    let rest = tag.strip_prefix("proxy-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// One URLTest probe through one member link. Measures the time until the
/// first response bytes from an HTTP request through the tunnel. A sub-ms
/// success is recorded with delay_ms=1 and empty error; a timeout has
/// delay_ms=0 and error="timeout ...", so the two states never collide.
pub async fn probe_link(
    connector: Arc<dyn Connector>,
    link: &str,
    probe_url: &str,
    timeout: Duration,
) -> ProbeResult {
    let started = Instant::now();
    let u = match url::Url::parse(probe_url) {
        Ok(u) => u,
        Err(e) => {
            return ProbeResult {
                ok: false,
                delay_ms: 0,
                delay_us: 0,
                error: format!("invalid url: {}", e),
                at: Some(SystemTime::now()),
            };
        }
    };
    let host = match u.host_str() {
        Some(h) if !h.is_empty() => h.trim_matches(['[', ']']).to_string(),
        _ => {
            return ProbeResult {
                ok: false,
                delay_ms: 0,
                delay_us: 0,
                error: "probe url has no host".into(),
                at: Some(SystemTime::now()),
            };
        }
    };
    let port = u.port_or_known_default().unwrap_or(80);
    let mut path = u.path().to_string();
    if path.is_empty() {
        path = "/".into();
    }
    if let Some(q) = u.query() {
        path.push('?');
        path.push_str(q);
    }
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: singctl-urltest\r\nConnection: close\r\n\r\n",
        path, host
    );
    let work = async {
        let mut stream = connector
            .connect(link.to_string(), host.clone(), port)
            .await?;
        stream.write_all(req.as_bytes()).await?;
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty response",
            ));
        }
        Ok::<(), std::io::Error>(())
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(Ok(())) => {
            let us = started.elapsed().as_micros() as u64;
            let ms = us.div_ceil(1000).max(1) as i32;
            ProbeResult {
                ok: true,
                delay_ms: ms,
                delay_us: us.max(1),
                error: String::new(),
                at: Some(SystemTime::now()),
            }
        }
        Ok(Err(e)) => ProbeResult {
            ok: false,
            delay_ms: 0,
            delay_us: 0,
            error: e.to_string(),
            at: Some(SystemTime::now()),
        },
        Err(_) => ProbeResult {
            ok: false,
            delay_ms: 0,
            delay_us: 0,
            error: format!("timeout after {}ms", timeout.as_millis()),
            at: Some(SystemTime::now()),
        },
    }
}

pub fn probe_history_json(p: &ProbeResult) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    m.insert(
        "time".into(),
        serde_json::Value::String(
            p.at.map(format_time)
                .unwrap_or_else(crate::util::now_rfc3339),
        ),
    );
    m.insert(
        "delay".into(),
        serde_json::Value::Number((if p.ok { p.delay_ms.max(1) } else { 0 }).into()),
    );
    if !p.ok && !p.error.is_empty() {
        m.insert("error".into(), serde_json::Value::String(p.error.clone()));
    }
    serde_json::Value::Object(m)
}
