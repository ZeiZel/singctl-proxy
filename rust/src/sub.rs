use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::util::{format_time, parse_rfc3339};

pub const ZERO_TIME: &str = "0001-01-01T00:00:00Z";
pub const DEFAULT_INTERVAL_NS: i64 = 12 * 3600 * 1_000_000_000;
pub const MAX_BODY_SIZE: usize = 4 << 20;
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);
const USER_AGENT: &str = "v2rayNG/1.9.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub update_interval: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub upload: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub download: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub total: i64,
    #[serde(default = "zero_time")]
    pub expire: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn zero_time() -> String {
    ZERO_TIME.to_string()
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            title: String::new(),
            update_interval: 0,
            upload: 0,
            download: 0,
            total: 0,
            expire: ZERO_TIME.to_string(),
            extra: Map::new(),
        }
    }
}

impl Meta {
    pub fn has_usage(&self) -> bool {
        self.total > 0 || self.upload > 0 || self.download > 0
    }
    pub fn used(&self) -> i64 {
        self.upload + self.download
    }
    pub fn expire_time(&self) -> Option<SystemTime> {
        if self.expire.is_empty() || self.expire == ZERO_TIME {
            None
        } else {
            parse_rfc3339(&self.expire)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default = "zero_time")]
    pub added_at: String,
    #[serde(default = "zero_time")]
    pub last_update: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    #[serde(default)]
    pub meta: Meta,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Subscription {
    pub fn interval_ns(&self) -> i64 {
        if self.meta.update_interval > 0 {
            self.meta.update_interval
        } else {
            DEFAULT_INTERVAL_NS
        }
    }

    pub fn due_at(&self) -> Option<SystemTime> {
        if self.last_update.is_empty() || self.last_update == ZERO_TIME {
            return None;
        }
        let t = parse_rfc3339(&self.last_update)?;
        Some(t + Duration::from_nanos(self.interval_ns() as u64))
    }

    pub fn label(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        if let Ok(u) = Url::parse(&self.url) {
            if let Some(host) = u.host_str() {
                return host.to_string();
            }
        }
        self.url.clone()
    }
}

#[derive(Debug, Clone)]
pub struct FetchResult {
    pub links: Vec<String>,
    pub meta: Meta,
}

pub type BoxFetchFuture =
    Pin<Box<dyn Future<Output = Result<FetchResult, String>> + Send + 'static>>;

pub trait SubscriptionFetcher: Send + Sync {
    fn fetch(&self, url: &str) -> BoxFetchFuture;
}

#[derive(Debug, Clone)]
pub struct HttpFetcher {
    proxy_addr: String,
    timeout: Duration,
}

impl HttpFetcher {
    pub fn new(proxy_addr: &str) -> Self {
        Self {
            proxy_addr: proxy_addr.trim().to_string(),
            timeout: ATTEMPT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn direct_client(&self) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .timeout(self.timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|e| format!("build http client: {e}"))
    }

    fn proxy_client(&self) -> Result<reqwest::Client, String> {
        let addr = if self.proxy_addr.contains("://") {
            self.proxy_addr.clone()
        } else {
            format!("http://{}", self.proxy_addr)
        };
        let proxy = reqwest::Proxy::all(&addr)
            .map_err(|e| format!("invalid proxy address {:?}: {e}", self.proxy_addr))?;
        reqwest::Client::builder()
            .timeout(self.timeout)
            .proxy(proxy)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|e| format!("build proxy http client: {e}"))
    }

    async fn attempt(
        &self,
        url: &str,
        client: &reqwest::Client,
    ) -> Result<(Vec<u8>, Meta), String> {
        let mut resp = client
            .get(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let reason = status.canonical_reason().unwrap_or("");
            return Err(format!("unexpected status {} {}", status.as_u16(), reason)
                .trim()
                .to_string());
        }
        if let Some(len) = resp.content_length() {
            if len as usize > MAX_BODY_SIZE {
                return Err(format!(
                    "response body exceeds {} byte cap (wrong URL?)",
                    MAX_BODY_SIZE
                ));
            }
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read body: {e}"))? {
            if body.len() + chunk.len() > MAX_BODY_SIZE {
                return Err(format!(
                    "response body exceeds {} byte cap (wrong URL?)",
                    MAX_BODY_SIZE
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let meta = parse_meta_from_headers(resp.headers());
        Ok((body, meta))
    }

    pub async fn fetch_async(&self, url: &str) -> Result<FetchResult, String> {
        let client = self.direct_client()?;
        let direct = self.attempt(url, &client).await;
        let parsed = match direct {
            Ok((body, meta)) => return to_result(&body, meta),
            Err(e) => e,
        };
        if self.proxy_addr.is_empty() {
            return Err(format!("sub: fetch {}: {}", url, parsed));
        }
        let proxy_client = self
            .proxy_client()
            .map_err(|e| {
                format!(
                    "sub: fetch {}: direct attempt failed ({}), and the proxy client could not be built: {}",
                    url, parsed, e
                )
            })?;
        match self.attempt(url, &proxy_client).await {
            Ok((body, meta)) => to_result(&body, meta),
            Err(proxy_err) => Err(format!(
                "sub: fetch {}: tried direct and via proxy {}, both failed — direct: {}; proxy: {}",
                url, self.proxy_addr, parsed, proxy_err
            )),
        }
    }
}

impl SubscriptionFetcher for HttpFetcher {
    fn fetch(&self, url: &str) -> BoxFetchFuture {
        let this = self.clone();
        let url = url.to_string();
        Box::pin(async move { this.fetch_async(&url).await })
    }
}

fn to_result(body: &[u8], meta: Meta) -> Result<FetchResult, String> {
    let links = parse_body(body)?;
    Ok(FetchResult { links, meta })
}

fn header_to_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

pub fn parse_meta_from_headers(headers: &reqwest::header::HeaderMap) -> Meta {
    let mut m = Meta::default();
    if let Some(raw) = header_to_string(headers, "profile-title") {
        m.title = decode_title(&raw);
    }
    if let Some(raw) = header_to_string(headers, "profile-update-interval") {
        if let Ok(hours) = raw.trim().parse::<i64>() {
            if hours > 0 {
                m.update_interval = hours.saturating_mul(3600).saturating_mul(1_000_000_000);
            }
        }
    }
    if let Some(raw) = header_to_string(headers, "subscription-userinfo") {
        for field in raw.split(';') {
            let Some((key, value)) = field.trim().split_once('=') else {
                continue;
            };
            let Ok(n) = value.trim().parse::<i64>() else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "upload" => m.upload = n,
                "download" => m.download = n,
                "total" => m.total = n,
                "expire" if n > 0 => {
                    let t = UNIX_EPOCH + Duration::from_secs(n as u64);
                    m.expire = format_time(t);
                }
                _ => {}
            }
        }
    }
    m
}

fn decode_title(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(payload) = raw.strip_prefix("base64:") {
        let compact = payload.trim();
        for enc in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
            if let Ok(bytes) = enc.decode(compact) {
                if let Ok(s) = String::from_utf8(bytes) {
                    return s;
                }
            }
        }
    }
    raw.to_string()
}

fn is_known_link_start(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    for scheme in [
        "hysteria2",
        "hysteria",
        "anytls",
        "vless",
        "vmess",
        "trojan",
        "tuic",
        "ss",
        "hy2",
        "hy",
    ] {
        if lower.starts_with(&format!("{}://", scheme)) {
            return true;
        }
    }
    false
}

fn find_link_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut schemes: Vec<&str> = vec![
        "vless",
        "vmess",
        "trojan",
        "ss",
        "hysteria2",
        "hy2",
        "hysteria",
        "hy",
        "tuic",
        "anytls",
    ];
    schemes.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            i += 1;
            continue;
        }
        let mut matched = false;
        for s in &schemes {
            let n = s.len();
            if i + n + 3 <= bytes.len()
                && bytes[i..i + n].eq_ignore_ascii_case(s.as_bytes())
                && &bytes[i + n..i + n + 3] == b"://"
            {
                out.push(i);
                i += n + 3;
                matched = true;
                break;
            }
        }
        if !matched {
            i += 1;
        }
    }
    out
}

pub fn split_links_text(text: &str) -> Vec<String> {
    let idx = find_link_starts(text);
    if idx.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, &start) in idx.iter().enumerate() {
        let end = if i + 1 < idx.len() {
            idx[i + 1]
        } else {
            text.len()
        };
        let tok = text[start..end].trim();
        let tok = tok.trim_end_matches(|c: char| matches!(c, ',' | ';' | '\r' | '\n' | '\t' | ' '));
        if !tok.is_empty() {
            out.push(tok.to_string());
        }
    }
    out
}

fn decode_b64_any(text: &str) -> Option<Vec<u8>> {
    let compact: String = text
        .chars()
        .filter(|c| !matches!(c, '\n' | '\r' | ' ' | '\t'))
        .collect();
    for enc in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(b) = enc.decode(&compact) {
            return Some(b);
        }
    }
    None
}

pub fn parse_body(body: &[u8]) -> Result<Vec<String>, String> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return Err("sub: empty response".into());
    }
    if let Some(res) = parse_structured(text) {
        return res;
    }
    let mut candidate = text.to_string();
    if let Some(decoded) = decode_b64_any(text) {
        if let Ok(s) = String::from_utf8(decoded) {
            if find_link_starts(&s).first().is_some() {
                candidate = s;
            }
        }
    }
    let links = split_links_text(&candidate);
    if links.is_empty() {
        return Err(format!(
            "sub: no share links in the response (got {} bytes; is this a subscription URL?)",
            body.len()
        ));
    }
    Ok(links)
}

/// Returns Some((Result, handled)) when the shape was recognised as
/// structured. Outer Option means "not structured"; inner Result carries the
/// parse outcome. This mirrors Go's parseStructured(text) (links, err, handled).
fn parse_structured(text: &str) -> Option<Result<Vec<String>, String>> {
    let first = text.as_bytes().first().copied();
    if matches!(first, Some(b'{') | Some(b'[')) {
        if let Ok(val) = serde_json::from_str::<Value>(text) {
            let res = match &val {
                Value::Array(_) => json_links_array(&val, ""),
                Value::Object(obj) => {
                    if let Some(outbounds) = obj.get("outbounds") {
                        singbox_outbounds(outbounds)
                    } else if let Some(links) = obj.get("links") {
                        json_links_array(links, "links")
                    } else if let Some(sub) = obj.get("subscription") {
                        json_links_array(sub, "subscription")
                    } else {
                        Err(
                            "sub: JSON object has none of outbounds, links, or subscription"
                                .to_string(),
                        )
                    }
                }
                _ => Err("sub: invalid JSON body".to_string()),
            };
            return Some(res);
        }
        // Invalid JSON beginning with { or [ is left to plain-text handling,
        // which then rejects it for having no links.
        return None;
    }
    if let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text) {
        if let Some(proxies) = doc.get("proxies").and_then(|v| v.as_sequence()) {
            if !proxies.is_empty() {
                return Some(clash_links(proxies));
            }
        }
    }
    None
}

fn json_links_array(raw: &Value, field: &str) -> Result<Vec<String>, String> {
    let arr = raw.as_array().ok_or_else(|| {
        if field.is_empty() {
            "sub: invalid JSON link array".to_string()
        } else {
            format!("sub: invalid JSON {:?} array", field)
        }
    })?;
    let mut links = Vec::new();
    for v in arr {
        if let Some(s) = v.as_str() {
            let t = s.trim();
            if is_known_link_start(t) {
                links.push(t.to_string());
            }
        }
    }
    if links.is_empty() {
        return Err("sub: JSON array contained no share links we recognise".into());
    }
    Ok(links)
}

// ---------------------------------------------------------------------------
// Link builders shared by the structured adapters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct LinkTls {
    enabled: bool,
    server_name: String,
    insecure: bool,
    alpn: Vec<String>,
    fingerprint: String,
    reality_pub: String,
    reality_short_id: String,
}

impl LinkTls {
    fn reality(&self) -> bool {
        !self.reality_pub.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
struct LinkTransport {
    kind: String,
    service_name: String,
    path: String,
    host: Vec<String>,
    mode: String,
    extra: String,
}

fn url_encode_query(pairs: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = pairs.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in sorted {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn set_security_tls(pairs: &mut Vec<(String, String)>, tls: &LinkTls) {
    if tls.reality() {
        pairs.push(("security".into(), "reality".into()));
    } else if tls.enabled {
        pairs.push(("security".into(), "tls".into()));
    }
    if !tls.server_name.is_empty() {
        pairs.push(("sni".into(), tls.server_name.clone()));
    }
    if !tls.fingerprint.is_empty() {
        pairs.push(("fp".into(), tls.fingerprint.clone()));
    }
    if !tls.alpn.is_empty() {
        pairs.push(("alpn".into(), tls.alpn.join(",")));
    }
    if tls.insecure {
        pairs.push(("allowInsecure".into(), "1".into()));
    }
    if tls.reality() {
        pairs.push(("pbk".into(), tls.reality_pub.clone()));
        if !tls.reality_short_id.is_empty() {
            pairs.push(("sid".into(), tls.reality_short_id.clone()));
        }
    }
}

fn set_transport(pairs: &mut Vec<(String, String)>, tr: &LinkTransport) {
    if !tr.kind.is_empty() && tr.kind != "tcp" {
        pairs.push(("type".into(), tr.kind.clone()));
    }
    match tr.kind.as_str() {
        "grpc" => {
            if !tr.service_name.is_empty() {
                pairs.push(("serviceName".into(), tr.service_name.clone()));
            }
        }
        "ws" | "http" | "xhttp" => {
            if !tr.path.is_empty() {
                pairs.push(("path".into(), tr.path.clone()));
            }
            if !tr.host.is_empty() {
                pairs.push(("host".into(), tr.host.join(",")));
            }
        }
        _ => {}
    }
    if tr.kind == "xhttp" {
        if !tr.mode.is_empty() {
            pairs.push(("mode".into(), tr.mode.clone()));
        }
        if !tr.extra.is_empty() {
            pairs.push(("extra".into(), tr.extra.clone()));
        }
    }
}

fn encode_userinfo(raw: &str) -> String {
    // Go's url.User / UserPassword escapes userinfo with encodeUserPassword:
    // unreserved + sub-delims that are allowed in userinfo. We approximate
    // with form encoding minus '+' for spaces, which matches for UUIDs,
    // passwords and base64url tokens used by the fixtures.
    let mut out = String::new();
    for b in raw.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric()
            || matches!(
                c,
                '-' | '_'
                    | '.'
                    | '~'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | ':'
            )
        {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn encode_fragment(raw: &str) -> String {
    let mut out = String::new();
    for b in raw.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric()
            || matches!(
                c,
                '-' | '_'
                    | '.'
                    | '~'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | ':'
                    | '@'
                    | '/'
                    | '?'
            )
        {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn join_host_port(host: &str, port: i64) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

fn assemble(
    scheme: &str,
    userinfo: &str,
    host: &str,
    port: i64,
    query: &[(String, String)],
    label: &str,
) -> String {
    let mut s = format!("{}://", scheme);
    if !userinfo.is_empty() {
        s.push_str(&encode_userinfo(userinfo));
        s.push('@');
    }
    s.push_str(&join_host_port(host, port));
    if !query.is_empty() {
        s.push('?');
        s.push_str(&url_encode_query(query));
    }
    if !label.is_empty() {
        s.push('#');
        s.push_str(&encode_fragment(label));
    }
    s
}

fn build_vless(
    label: &str,
    uuid: &str,
    host: &str,
    port: i64,
    flow: &str,
    tls: &LinkTls,
    tr: &LinkTransport,
) -> String {
    let mut q = Vec::new();
    set_security_tls(&mut q, tls);
    set_transport(&mut q, tr);
    if !flow.is_empty() {
        q.push(("flow".into(), flow.into()));
    }
    assemble("vless", uuid, host, port, &q, label)
}

fn build_trojan(
    label: &str,
    password: &str,
    host: &str,
    port: i64,
    tls: &LinkTls,
    tr: &LinkTransport,
) -> String {
    let mut q = Vec::new();
    set_security_tls(&mut q, tls);
    set_transport(&mut q, tr);
    assemble("trojan", password, host, port, &q, label)
}

fn build_ss(
    label: &str,
    method: &str,
    password: &str,
    host: &str,
    port: i64,
    plugin: &str,
    plugin_opts: &str,
) -> String {
    let userinfo = URL_SAFE.encode(format!("{}:{}", method, password));
    let mut q = Vec::new();
    if !plugin.is_empty() {
        let v = if plugin_opts.is_empty() {
            plugin.to_string()
        } else {
            format!("{};{}", plugin, plugin_opts)
        };
        q.push(("plugin".into(), v));
    }
    assemble("ss", &userinfo, host, port, &q, label)
}

fn build_hysteria2(
    label: &str,
    password: &str,
    host: &str,
    port: i64,
    up: i64,
    down: i64,
    obfs_type: &str,
    obfs_password: &str,
    tls: &LinkTls,
) -> String {
    let mut q = Vec::new();
    if !tls.server_name.is_empty() {
        q.push(("sni".into(), tls.server_name.clone()));
    }
    if !tls.alpn.is_empty() {
        q.push(("alpn".into(), tls.alpn.join(",")));
    }
    if tls.insecure {
        q.push(("insecure".into(), "1".into()));
    }
    if !obfs_type.is_empty() {
        q.push(("obfs".into(), obfs_type.into()));
        if !obfs_password.is_empty() {
            q.push(("obfs-password".into(), obfs_password.into()));
        }
    }
    if up > 0 {
        q.push(("up".into(), up.to_string()));
    }
    if down > 0 {
        q.push(("down".into(), down.to_string()));
    }
    assemble("hysteria2", password, host, port, &q, label)
}

fn build_tuic(
    label: &str,
    uuid: &str,
    password: &str,
    host: &str,
    port: i64,
    congestion: &str,
    udp_mode: &str,
    zero_rtt: bool,
    tls: &LinkTls,
) -> String {
    let mut q = Vec::new();
    if !tls.server_name.is_empty() {
        q.push(("sni".into(), tls.server_name.clone()));
    }
    if !tls.alpn.is_empty() {
        q.push(("alpn".into(), tls.alpn.join(",")));
    }
    if tls.insecure {
        q.push(("allow_insecure".into(), "1".into()));
    }
    if !congestion.is_empty() {
        q.push(("congestion_control".into(), congestion.into()));
    }
    if !udp_mode.is_empty() {
        q.push(("udp_relay_mode".into(), udp_mode.into()));
    }
    if zero_rtt {
        q.push(("zero_rtt_handshake".into(), "1".into()));
    }
    assemble(
        "tuic",
        &format!("{}:{}", uuid, password),
        host,
        port,
        &q,
        label,
    )
}

fn build_vmess(
    label: &str,
    uuid: &str,
    host: &str,
    port: i64,
    alter_id: i64,
    tls: &LinkTls,
    tr: &LinkTransport,
) -> Option<String> {
    let network = match tr.kind.as_str() {
        "" | "tcp" => "tcp",
        "ws" => "ws",
        "grpc" => "grpc",
        "http" => "h2",
        _ => return None,
    };
    let mut obj = serde_json::Map::new();
    obj.insert("v".into(), Value::String("2".into()));
    obj.insert("ps".into(), Value::String(label.into()));
    obj.insert("add".into(), Value::String(host.into()));
    obj.insert("port".into(), Value::Number(port.into()));
    obj.insert("id".into(), Value::String(uuid.into()));
    obj.insert("aid".into(), Value::Number(alter_id.into()));
    obj.insert("scy".into(), Value::String("auto".into()));
    obj.insert("net".into(), Value::String(network.into()));
    if network == "grpc" {
        obj.insert("path".into(), Value::String(tr.service_name.clone()));
    } else {
        obj.insert("path".into(), Value::String(tr.path.clone()));
    }
    if !tr.host.is_empty() {
        obj.insert("host".into(), Value::String(tr.host[0].clone()));
    }
    if tls.enabled {
        obj.insert("tls".into(), Value::String("tls".into()));
        obj.insert("sni".into(), Value::String(tls.server_name.clone()));
        if !tls.fingerprint.is_empty() {
            obj.insert("fp".into(), Value::String(tls.fingerprint.clone()));
        }
        if !tls.alpn.is_empty() {
            obj.insert("alpn".into(), Value::String(tls.alpn.join(",")));
        }
    }
    let bytes = serde_json::to_vec(&Value::Object(obj)).ok()?;
    Some(format!("vmess://{}", STANDARD.encode(bytes)))
}

fn value_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn value_i64(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn value_bool(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

fn value_string_vec(v: &Value, key: &str) -> Vec<String> {
    match v.get(key) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn sb_tls(v: &Value) -> LinkTls {
    let Some(t) = v.get("tls") else {
        return LinkTls::default();
    };
    if !t.is_object() {
        return LinkTls::default();
    }
    let mut lt = LinkTls {
        enabled: value_bool(t, "enabled"),
        server_name: value_str(t, "server_name"),
        insecure: value_bool(t, "insecure"),
        alpn: value_string_vec(t, "alpn"),
        fingerprint: t
            .get("utls")
            .map(|u| value_str(u, "fingerprint"))
            .unwrap_or_default(),
        reality_pub: String::new(),
        reality_short_id: String::new(),
    };
    if let Some(r) = t.get("reality") {
        if value_bool(r, "enabled") {
            lt.reality_pub = value_str(r, "public_key");
            lt.reality_short_id = value_str(r, "short_id");
        }
    }
    lt
}

fn sb_transport(v: &Value) -> LinkTransport {
    let Some(t) = v.get("transport") else {
        return LinkTransport::default();
    };
    if !t.is_object() {
        return LinkTransport::default();
    }
    let mut lt = LinkTransport {
        kind: value_str(t, "type"),
        service_name: value_str(t, "service_name"),
        path: value_str(t, "path"),
        host: value_string_vec(t, "host"),
        mode: value_str(t, "mode"),
        extra: String::new(),
    };
    if let Some(extra) = t.get("extra") {
        if !extra.is_null() {
            lt.extra = serde_json::to_string(extra).unwrap_or_default();
        }
    }
    lt
}

fn singbox_outbounds(raw: &Value) -> Result<Vec<String>, String> {
    let arr = raw
        .as_array()
        .ok_or_else(|| "sub: invalid sing-box outbounds array".to_string())?;
    let mut links = Vec::new();
    for entry in arr {
        let ty = value_str(entry, "type");
        match ty.as_str() {
            "vless" => {
                let server = value_str(entry, "server");
                let uuid = value_str(entry, "uuid");
                if !server.is_empty() && !uuid.is_empty() {
                    let port = value_i64(entry, "server_port");
                    links.push(build_vless(
                        &value_str(entry, "tag"),
                        &uuid,
                        &server,
                        port,
                        &value_str(entry, "flow"),
                        &sb_tls(entry),
                        &sb_transport(entry),
                    ));
                }
            }
            "vmess" => {
                let server = value_str(entry, "server");
                let uuid = value_str(entry, "uuid");
                if !server.is_empty() && !uuid.is_empty() {
                    let port = value_i64(entry, "server_port");
                    if let Some(link) = build_vmess(
                        &value_str(entry, "tag"),
                        &uuid,
                        &server,
                        port,
                        value_i64(entry, "alter_id"),
                        &sb_tls(entry),
                        &sb_transport(entry),
                    ) {
                        links.push(link);
                    }
                }
            }
            "trojan" => {
                let server = value_str(entry, "server");
                let password = value_str(entry, "password");
                if !server.is_empty() && !password.is_empty() {
                    let port = value_i64(entry, "server_port");
                    links.push(build_trojan(
                        &value_str(entry, "tag"),
                        &password,
                        &server,
                        port,
                        &sb_tls(entry),
                        &sb_transport(entry),
                    ));
                }
            }
            "shadowsocks" => {
                let server = value_str(entry, "server");
                let method = value_str(entry, "method");
                if !server.is_empty() && !method.is_empty() {
                    let port = value_i64(entry, "server_port");
                    links.push(build_ss(
                        &value_str(entry, "tag"),
                        &method,
                        &value_str(entry, "password"),
                        &server,
                        port,
                        &value_str(entry, "plugin"),
                        &value_str(entry, "plugin_opts"),
                    ));
                }
            }
            "hysteria2" => {
                let server = value_str(entry, "server");
                if !server.is_empty() {
                    let port = value_i64(entry, "server_port");
                    let (obfs_type, obfs_pw) = entry
                        .get("obfs")
                        .map(|o| (value_str(o, "type"), value_str(o, "password")))
                        .unwrap_or_default();
                    links.push(build_hysteria2(
                        &value_str(entry, "tag"),
                        &value_str(entry, "password"),
                        &server,
                        port,
                        value_i64(entry, "up_mbps"),
                        value_i64(entry, "down_mbps"),
                        &obfs_type,
                        &obfs_pw,
                        &sb_tls(entry),
                    ));
                }
            }
            "tuic" => {
                let server = value_str(entry, "server");
                let uuid = value_str(entry, "uuid");
                if !server.is_empty() && !uuid.is_empty() {
                    let port = value_i64(entry, "server_port");
                    links.push(build_tuic(
                        &value_str(entry, "tag"),
                        &uuid,
                        &value_str(entry, "password"),
                        &server,
                        port,
                        &value_str(entry, "congestion_control"),
                        &value_str(entry, "udp_relay_mode"),
                        value_bool(entry, "zero_rtt_handshake"),
                        &sb_tls(entry),
                    ));
                }
            }
            _ => {}
        }
    }
    if links.is_empty() {
        return Err("sub: sing-box config has no outbound protocol we support".into());
    }
    Ok(links)
}

// Clash YAML adapter

fn clash_tls(p: &serde_yaml::Value) -> LinkTls {
    let mut lt = LinkTls {
        enabled: yaml_bool(p, "tls"),
        server_name: {
            let s = yaml_str(p, "servername");
            if s.is_empty() { yaml_str(p, "sni") } else { s }
        },
        insecure: yaml_bool(p, "skip-cert-verify"),
        alpn: yaml_string_vec(p, "alpn"),
        fingerprint: yaml_str(p, "client-fingerprint"),
        reality_pub: String::new(),
        reality_short_id: String::new(),
    };
    if let Some(r) = p.get("reality-opts") {
        let pk = yaml_str(r, "public-key");
        if !pk.is_empty() {
            lt.enabled = true;
            lt.reality_pub = pk;
            lt.reality_short_id = yaml_str(r, "short-id");
        }
    }
    lt
}

fn clash_transport(p: &serde_yaml::Value) -> LinkTransport {
    let kind = yaml_str(p, "network");
    let mut lt = LinkTransport {
        kind: kind.clone(),
        ..Default::default()
    };
    match kind.as_str() {
        "ws" => {
            if let Some(w) = p.get("ws-opts") {
                lt.path = yaml_str(w, "path");
                if let Some(headers) = w.get("headers") {
                    let h = yaml_str(headers, "Host");
                    let h = if h.is_empty() {
                        yaml_str(headers, "host")
                    } else {
                        h
                    };
                    if !h.is_empty() {
                        lt.host = vec![h];
                    }
                }
            }
        }
        "grpc" => {
            if let Some(g) = p.get("grpc-opts") {
                lt.service_name = yaml_str(g, "grpc-service-name");
            }
        }
        "xhttp" => {
            if let Some(x) = p.get("xhttp-opts") {
                lt.path = yaml_str(x, "path");
                let host = yaml_str(x, "host");
                if !host.is_empty() {
                    lt.host = vec![host];
                }
                lt.mode = yaml_str(x, "mode");
                if let Some(extra) = x.get("extra") {
                    if let Ok(v) = serde_json::to_value(extra) {
                        if !v.is_null() {
                            lt.extra = serde_json::to_string(&v).unwrap_or_default();
                        }
                    }
                }
            }
        }
        _ => {}
    }
    lt
}

fn yaml_str(v: &serde_yaml::Value, key: &str) -> String {
    match v.get(key) {
        Some(serde_yaml::Value::String(s)) => s.clone(),
        Some(serde_yaml::Value::Number(n)) => n.to_string(),
        Some(serde_yaml::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn yaml_bool(v: &serde_yaml::Value, key: &str) -> bool {
    match v.get(key) {
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(serde_yaml::Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

fn yaml_i64(v: &serde_yaml::Value, key: &str) -> i64 {
    match v.get(key) {
        Some(serde_yaml::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_yaml::Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn yaml_string_vec(v: &serde_yaml::Value, key: &str) -> Vec<String> {
    match v.get(key) {
        Some(serde_yaml::Value::Sequence(arr)) => arr
            .iter()
            .filter_map(|x| match x {
                serde_yaml::Value::String(s) => Some(s.clone()),
                serde_yaml::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Some(serde_yaml::Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn clash_links(proxies: &[serde_yaml::Value]) -> Result<Vec<String>, String> {
    let mut links = Vec::new();
    for p in proxies {
        let ty = yaml_str(p, "type");
        let server = yaml_str(p, "server");
        let port = yaml_i64(p, "port");
        let name = yaml_str(p, "name");
        match ty.as_str() {
            "vless" => {
                let uuid = yaml_str(p, "uuid");
                if !server.is_empty() && !uuid.is_empty() {
                    links.push(build_vless(
                        &name,
                        &uuid,
                        &server,
                        port,
                        &yaml_str(p, "flow"),
                        &clash_tls(p),
                        &clash_transport(p),
                    ));
                }
            }
            "vmess" => {
                let uuid = yaml_str(p, "uuid");
                if !server.is_empty() && !uuid.is_empty() {
                    if let Some(link) = build_vmess(
                        &name,
                        &uuid,
                        &server,
                        port,
                        yaml_i64(p, "alterId"),
                        &clash_tls(p),
                        &clash_transport(p),
                    ) {
                        links.push(link);
                    }
                }
            }
            "trojan" => {
                let password = yaml_str(p, "password");
                if !server.is_empty() && !password.is_empty() {
                    links.push(build_trojan(
                        &name,
                        &password,
                        &server,
                        port,
                        &clash_tls(p),
                        &clash_transport(p),
                    ));
                }
            }
            "ss" => {
                let cipher = yaml_str(p, "cipher");
                if !server.is_empty() && !cipher.is_empty() {
                    links.push(build_ss(
                        &name,
                        &cipher,
                        &yaml_str(p, "password"),
                        &server,
                        port,
                        &yaml_str(p, "plugin"),
                        "",
                    ));
                }
            }
            "hysteria2" => {
                if !server.is_empty() {
                    links.push(build_hysteria2(
                        &name,
                        &yaml_str(p, "password"),
                        &server,
                        port,
                        yaml_i64(p, "up"),
                        yaml_i64(p, "down"),
                        &yaml_str(p, "obfs"),
                        &yaml_str(p, "obfs-password"),
                        &clash_tls(p),
                    ));
                }
            }
            "tuic" => {
                let uuid = yaml_str(p, "uuid");
                if !server.is_empty() && !uuid.is_empty() {
                    links.push(build_tuic(
                        &name,
                        &uuid,
                        &yaml_str(p, "password"),
                        &server,
                        port,
                        &yaml_str(p, "congestion-controller"),
                        &yaml_str(p, "udp-relay-mode"),
                        yaml_bool(p, "reduce-rtt"),
                        &clash_tls(p),
                    ));
                }
            }
            _ => {}
        }
    }
    if links.is_empty() {
        return Err("sub: Clash config has no proxy type we support".into());
    }
    Ok(links)
}

/// Test/helper: parse meta from a plain string map (used by unit tests).
pub fn parse_meta_pairs(pairs: &BTreeMap<String, String>) -> Meta {
    let mut headers = reqwest::header::HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            headers.insert(name, val);
        }
    }
    parse_meta_from_headers(&headers)
}
