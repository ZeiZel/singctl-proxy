use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::Value;
use url::Url;

pub const SUPPORTED_SCHEMES: &[&str] = &[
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub protocol: String,
    pub label: String,
    pub raw: String,
}

fn scheme_sort() -> Vec<&'static str> {
    let mut v = SUPPORTED_SCHEMES.to_vec();
    v.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    v
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Find every start index of `<scheme>://` with a Go-style leading `\b`
/// boundary, case-insensitive. The returned list is sorted by position.
fn link_starts(raw: &str) -> Vec<usize> {
    let bytes = raw.as_bytes();
    let schemes = scheme_sort();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if i > 0 && is_word_byte(bytes[i - 1]) {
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

/// Anchored splitting exactly like v1.17.0's protocol.Registry.splitLinks:
/// split at the next scheme start, not on whitespace (labels contain spaces).
pub fn split_links(raw: &str) -> Vec<String> {
    let idx = link_starts(raw);
    if idx.is_empty() {
        return vec![raw.to_string()];
    }
    let mut out = Vec::new();
    for (i, &start) in idx.iter().enumerate() {
        let end = if i + 1 < idx.len() {
            idx[i + 1]
        } else {
            raw.len()
        };
        let tok = raw[start..end].trim();
        let tok = tok.trim_end_matches(|c: char| matches!(c, ',' | ';' | '\r' | '\n' | '\t' | ' '));
        if !tok.is_empty() {
            out.push(tok.to_string());
        }
    }
    out
}

pub fn sniff_wireguard(raw: &str) -> bool {
    raw.lines()
        .any(|l| l.trim().eq_ignore_ascii_case("[interface]"))
}

fn starts_with_scheme(raw: &str) -> bool {
    let idx = match raw.find("://") {
        Some(i) => i,
        None => return false,
    };
    SUPPORTED_SCHEMES
        .iter()
        .any(|s| raw[..idx].eq_ignore_ascii_case(s))
}

/// Parse the contents of `profile.txt` (or a multi-value --key blob) where
/// single-line share links and multi-line WireGuard INI configs may coexist,
/// joined by newlines exactly as v1.17.0 saved them. A plain ParseAll of the
/// joined text would sniff the whole blob as a single WireGuard config and
/// lose the share links, so split entries line-wise first while preserving
/// order and duplicates.
pub fn parse_manual_blob(raw: &str) -> Result<Vec<Profile>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("no link provided".to_string());
    }
    let mut has_link_line = false;
    let mut has_iface = false;
    for line in raw.lines() {
        let t = line.trim();
        if starts_with_scheme(t) {
            has_link_line = true;
        }
        if t.eq_ignore_ascii_case("[interface]") {
            has_iface = true;
        }
    }
    if !(has_link_line && has_iface) {
        return parse_all(&[raw.to_string()]);
    }
    let mut entries: Vec<String> = Vec::new();
    let mut wg: Vec<String> = Vec::new();
    let mut in_wg = false;
    let mut pending: Vec<String> = Vec::new();
    let flush_wg = |wg: &mut Vec<String>, entries: &mut Vec<String>| {
        if !wg.is_empty() {
            let text = wg.join("\n");
            if !text.trim().is_empty() {
                entries.push(text);
            }
            wg.clear();
        }
    };
    for line in raw.lines() {
        let t = line.trim();
        if starts_with_scheme(t) {
            flush_wg(&mut wg, &mut entries);
            in_wg = false;
            pending.clear();
            for l in split_links(t) {
                entries.push(l);
            }
            continue;
        }
        if t.eq_ignore_ascii_case("[interface]") {
            flush_wg(&mut wg, &mut entries);
            wg.extend(pending.drain(..));
            in_wg = true;
            wg.push(line.trim_end().to_string());
            continue;
        }
        if in_wg {
            wg.push(line.trim_end().to_string());
        } else if t.starts_with('#') || t.starts_with(';') || t.is_empty() {
            pending.push(line.trim_end().to_string());
        } else {
            pending.clear();
            // Unknown non-empty line outside WireGuard: pass it through to
            // the parser so the caller gets a proper validation error.
            entries.push(t.to_string());
        }
    }
    flush_wg(&mut wg, &mut entries);
    let mut out = Vec::new();
    for entry in entries {
        if entry.trim().is_empty() {
            continue;
        }
        out.extend(parse_all(&[entry])?);
    }
    if out.is_empty() {
        return Err("no link provided".to_string());
    }
    Ok(out)
}

pub fn parse_all(raws: &[String]) -> Result<Vec<Profile>, String> {
    let mut out = Vec::new();
    for raw in raws {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if sniff_wireguard(trimmed) {
            out.push(parse_wireguard(trimmed)?);
            continue;
        }
        for tok in split_links(trimmed) {
            out.push(parse_link(&tok)?);
        }
    }
    if out.is_empty() {
        return Err("no link provided".to_string());
    }
    Ok(out)
}

pub fn parse_link(raw: &str) -> Result<Profile, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(unsupported(""));
    }
    if let Some(idx) = trimmed.find("://") {
        let scheme = trimmed[..idx].to_ascii_lowercase();
        return match scheme.as_str() {
            "vless" => parse_vless(trimmed),
            "vmess" => parse_vmess(trimmed),
            "trojan" => parse_trojan(trimmed),
            "ss" => parse_ss(trimmed),
            "hysteria2" | "hy2" => parse_hysteria2(trimmed),
            "hysteria" | "hy" => parse_hysteria(trimmed),
            "tuic" => parse_tuic(trimmed),
            "anytls" => parse_anytls(trimmed),
            _ => Err(unsupported(&scheme)),
        };
    }
    if sniff_wireguard(trimmed) {
        return parse_wireguard(trimmed);
    }
    Err(unsupported(""))
}

fn unsupported(got: &str) -> String {
    let list: Vec<String> = {
        let mut s = SUPPORTED_SCHEMES
            .iter()
            .filter(|x| **x != "hy" && **x != "hy2")
            .map(|x| format!("{}://", x))
            .collect::<Vec<_>>();
        s.sort();
        s
    };
    if got.is_empty() {
        format!(
            "unsupported input: expected one of {} (or a WireGuard config)",
            list.join(", ")
        )
    } else {
        format!(
            "unsupported input {:?}: expected one of {}",
            got,
            list.join(", ")
        )
    }
}

fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8usize, 4, 4, 4, 12];
    parts
        .iter()
        .zip(lens.iter())
        .all(|(p, l)| p.len() == *l && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_url(raw: &str) -> Result<Url, String> {
    Url::parse(raw).map_err(|e| format!("malformed link: {e}"))
}

fn host_port(u: &Url, proto: &str) -> Result<(String, u16), String> {
    let host = u
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("{proto}: host: missing host"))?;
    let port = u
        .port()
        .ok_or_else(|| format!("{proto}: port: missing port"))?;
    if port == 0 {
        return Err(format!("{proto}: port: invalid port"));
    }
    Ok((host.to_string(), port))
}

fn fragment_of(u: &Url) -> String {
    match u.fragment() {
        Some(f) => percent_decode(f).unwrap_or_else(|| f.to_string()),
        None => String::new(),
    }
}

fn q<'a>(u: &'a Url, key: &str) -> Option<String> {
    u.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn first_non_empty(vals: &[Option<String>]) -> String {
    for v in vals {
        if let Some(s) = v {
            if !s.is_empty() {
                return s.clone();
            }
        }
    }
    String::new()
}

fn parse_vless(raw: &str) -> Result<Profile, String> {
    let u = parse_url(raw)?;
    let username = u.username();
    if username.is_empty() {
        return Err("vless: uuid: missing UUID".into());
    }
    if !is_uuid(username) {
        return Err("vless: uuid: invalid UUID".into());
    }
    let _ = host_port(&u, "vless")?;
    if let Some(enc) = q(&u, "encryption") {
        let e = enc.trim().to_ascii_lowercase();
        if !e.is_empty() && e != "none" {
            return Err(format!(
                "vless: encryption={:?}: unsupported encryption (only 'none' is supported)",
                enc
            ));
        }
    }
    let rc_version = q(&u, "realityClientVersion").unwrap_or_default();
    let security = q(&u, "security")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let security = if security.is_empty() {
        "none".to_string()
    } else {
        security
    };
    match security.as_str() {
        "none" | "tls" | "reality" => {}
        _ => {
            return Err(format!(
                "vless: security={:?}: unsupported security type",
                security
            ));
        }
    }
    if !rc_version.trim().is_empty() {
        if security != "reality" {
            return Err(
                "vless: realityClientVersion: realityClientVersion requires security=reality"
                    .into(),
            );
        }
        let parts: Vec<&str> = rc_version.trim().split('.').collect();
        if parts.len() != 3
            || !parts
                .iter()
                .all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
        {
            return Err(format!(
                "vless: realityClientVersion={:?}: invalid REALITY client version (want major.minor.patch)",
                rc_version
            ));
        }
    }
    let mut transport = q(&u, "type")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if transport.is_empty() {
        transport = "tcp".into();
    }
    if transport == "splithttp" {
        transport = "xhttp".into();
    }
    match transport.as_str() {
        "tcp" | "grpc" | "ws" | "http" | "xhttp" => {}
        _ => {
            return Err(format!(
                "vless: type={:?}: unsupported transport type",
                transport
            ));
        }
    }
    if security == "reality" && q(&u, "pbk").unwrap_or_default().is_empty() {
        return Err("vless: pbk: reality selected but public key (pbk) is missing".into());
    }
    if transport == "grpc" {
        let vals: Vec<String> = u
            .query_pairs()
            .filter(|(k, _)| k == "grpcMaxTransports")
            .map(|(_, v)| v.into_owned())
            .collect();
        if !vals.is_empty() {
            if vals.len() != 1 {
                return Err(format!(
                    "vless: grpcMaxTransports={:?}: expected a single gRPC transport limit from 1 to 4",
                    vals[0]
                ));
            }
            match vals[0].parse::<u8>() {
                Ok(n) if (1..=4).contains(&n) => {}
                _ => {
                    return Err(format!(
                        "vless: grpcMaxTransports={:?}: expected a single gRPC transport limit from 1 to 4",
                        vals[0]
                    ));
                }
            }
        }
    }
    if transport == "xhttp" {
        let mode = q(&u, "mode")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            mode.as_str(),
            "" | "auto" | "packet-up" | "stream-up" | "stream-one"
        ) {
            return Err(format!("vless: mode={:?}: unsupported xhttp mode", mode));
        }
        if let Some(extra) = q(&u, "extra") {
            if !extra.is_empty() {
                match serde_json::from_str::<Value>(&extra) {
                    Ok(_) => {}
                    Err(_) => {
                        return Err(format!(
                            "vless: extra={:?}: invalid xhttp extra (must be valid JSON)",
                            extra
                        ));
                    }
                }
            }
        }
    }
    Ok(Profile {
        protocol: "vless".into(),
        label: fragment_of(&u),
        raw: raw.to_string(),
    })
}

fn parse_vmess(raw: &str) -> Result<Profile, String> {
    let trimmed = raw.trim();
    if !trimmed.to_ascii_lowercase().starts_with("vmess://") {
        return Err("vmess: scheme: not a vmess:// link".into());
    }
    let payload = trimmed[8..].trim();
    let (decoded, _) = decode_b64_any(payload)
        .ok_or_else(|| "vmess: base64: invalid vmess base64 payload".to_string())?;
    let val: Value = serde_json::from_slice(&decoded)
        .map_err(|_| "vmess: json: invalid vmess JSON payload".to_string())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "vmess: json: invalid vmess JSON payload".to_string())?;
    let add = obj.get("add").and_then(|v| v.as_str()).unwrap_or("");
    if add.is_empty() {
        return Err("vmess: add: missing host".into());
    }
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
    if !is_uuid(id) {
        return Err("vmess: id: invalid UUID".into());
    }
    let port = num_or_str(obj.get("port")).unwrap_or_default();
    if port.is_empty() {
        return Err("vmess: port: missing port".into());
    }
    match port.parse::<u32>() {
        Ok(p) if p > 0 && p <= 65535 => {}
        _ => return Err(format!("vmess: port={:?}: invalid port", port)),
    }
    if let Some(aid) = num_or_str(obj.get("aid")) {
        if !aid.is_empty() && aid.parse::<i64>().is_err() {
            return Err("vmess: aid: invalid vmess alterId (aid)".into());
        }
    }
    let mut transport = obj
        .get("net")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if transport.is_empty() {
        transport = "tcp".into();
    }
    if transport == "h2" {
        transport = "http".into();
    }
    match transport.as_str() {
        "tcp" | "grpc" | "ws" | "http" => {}
        _ => {
            return Err(format!(
                "vmess: net={:?}: unsupported transport type",
                transport
            ));
        }
    }
    let label = obj
        .get("ps")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Profile {
        protocol: "vmess".into(),
        label,
        raw: raw.to_string(),
    })
}

fn num_or_str(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => Some(String::new()),
    }
}

fn parse_trojan(raw: &str) -> Result<Profile, String> {
    let u = parse_url(raw)?;
    if u.username().is_empty() {
        return Err("trojan: password: missing password".into());
    }
    let (_host, _port) = host_port(&u, "trojan")?;
    let security = q(&u, "security")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let security = if security.is_empty() {
        "tls".into()
    } else {
        security
    };
    match security.as_str() {
        "none" => {
            return Err(
                "trojan: security: trojan is TLS-only: security=none is not a valid trojan link"
                    .into(),
            );
        }
        "tls" | "reality" => {}
        _ => {
            return Err(format!(
                "trojan: security={:?}: unsupported security type",
                security
            ));
        }
    }
    let transport = q(&u, "type")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let transport = if transport.is_empty() {
        "tcp".into()
    } else {
        transport
    };
    match transport.as_str() {
        "tcp" | "grpc" | "ws" | "http" => {}
        _ => {
            return Err(format!(
                "trojan: type={:?}: unsupported transport type",
                transport
            ));
        }
    }
    if security == "reality" && q(&u, "pbk").unwrap_or_default().is_empty() {
        return Err("trojan: pbk: reality selected but public key (pbk) is missing".into());
    }
    Ok(Profile {
        protocol: "trojan".into(),
        label: fragment_of(&u),
        raw: raw.to_string(),
    })
}

fn decode_b64_any(text: &str) -> Option<(Vec<u8>, usize)> {
    let compact: String = text
        .chars()
        .filter(|c| !matches!(c, '\n' | '\r' | ' ' | '\t'))
        .collect();
    if compact.is_empty() {
        return None;
    }
    let attempts: [(&dyn Fn(&str) -> Result<Vec<u8>, base64::DecodeError>, usize); 4] = [
        (&|s| STANDARD.decode(s), 0),
        (&|s| STANDARD_NO_PAD.decode(s), 1),
        (&|s| URL_SAFE.decode(s), 2),
        (&|s| URL_SAFE_NO_PAD.decode(s), 3),
    ];
    for (f, idx) in attempts {
        if let Ok(bytes) = f(&compact) {
            return Some((bytes, idx));
        }
    }
    None
}

fn parse_ss(raw: &str) -> Result<Profile, String> {
    let trimmed = raw.trim();
    let idx = trimmed
        .find("://")
        .ok_or_else(|| "shadowsocks: malformed link".to_string())?;
    if !trimmed[..idx].eq_ignore_ascii_case("ss") {
        return Err("shadowsocks: malformed link".into());
    }
    let body = &trimmed[idx + 3..];
    let body_no_frag = body.split('#').next().unwrap_or("");
    let mut method = String::new();
    let mut password = String::new();
    let host;
    let port;
    let mut name = String::new();
    if body_no_frag.contains('@') {
        let u = parse_url(trimmed)?;
        if u.username().is_empty() && u.password().is_none() {
            return Err("shadowsocks: password: missing password".into());
        }
        if let Some(pw) = u.password() {
            method = percent_decode(u.username()).unwrap_or_else(|| u.username().to_string());
            password = percent_decode(pw).unwrap_or_else(|| pw.to_string());
        } else {
            let raw_user = u.username().to_string();
            let userinfo = percent_decode(&raw_user).unwrap_or(raw_user);
            if let Some((decoded, _)) = decode_b64_any(&userinfo) {
                if let Ok(s) = String::from_utf8(decoded) {
                    if let Some((m, p)) = cut_exactly_one_colon(&s) {
                        method = m;
                        password = p;
                    }
                }
            }
            if method.is_empty() && password.is_empty() {
                if let Some((m, p)) = cut_exactly_one_colon(&userinfo) {
                    method = m;
                    password = p;
                }
            }
        }
        host = match u.host() {
            Some(url::Host::Ipv6(ip)) => ip.to_string(),
            Some(url::Host::Ipv4(ip)) => ip.to_string(),
            Some(url::Host::Domain(d)) => d.to_string(),
            None => String::new(),
        };
        port = u.port().map(|p| p.to_string()).unwrap_or_default();
        name = fragment_of(&u);
    } else {
        let (b, frag) = match body.split_once('#') {
            Some((b, f)) => (b, Some(f)),
            None => (body, None),
        };
        if let Some(f) = frag {
            name = percent_decode(f).unwrap_or_else(|| f.to_string());
        }
        let (decoded, _) =
            decode_b64_any(b).ok_or_else(|| "shadowsocks: malformed link".to_string())?;
        let plain =
            String::from_utf8(decoded).map_err(|_| "shadowsocks: malformed link".to_string())?;
        let at = plain
            .rfind('@')
            .ok_or_else(|| "shadowsocks: malformed link".to_string())?;
        let mp = &plain[..at];
        let hp = &plain[at + 1..];
        let colon = mp
            .find(':')
            .ok_or_else(|| "shadowsocks: malformed link".to_string())?;
        method = mp[..colon].to_string();
        password = mp[colon + 1..].to_string();
        let (h, p) =
            split_host_port(hp).ok_or_else(|| format!("shadowsocks: {:?}: malformed link", hp))?;
        host = h;
        port = p.to_string();
    }
    if method.is_empty() {
        return Err("shadowsocks: method: missing encryption method".into());
    }
    if password.is_empty() {
        return Err("shadowsocks: password: missing password".into());
    }
    if host.is_empty() {
        return Err("shadowsocks: host: missing host".into());
    }
    if port.is_empty() {
        return Err("shadowsocks: port: missing port".into());
    }
    match port.parse::<u32>() {
        Ok(p) if p > 0 && p <= 65535 => {}
        _ => return Err(format!("shadowsocks: port={:?}: invalid port", port)),
    }
    Ok(Profile {
        protocol: "shadowsocks".into(),
        label: name,
        raw: raw.to_string(),
    })
}

fn cut_exactly_one_colon(s: &str) -> Option<(String, String)> {
    let mut it = s.splitn(3, ':');
    let a = it.next()?;
    let b = it.next()?;
    if it.next().is_some() || a.is_empty() || b.is_empty() {
        return None;
    }
    Some((a.to_string(), b.to_string()))
}

fn split_host_port(s: &str) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let port = rest[end + 1..].strip_prefix(':')?;
        return Some((host.to_string(), port.parse().ok()?));
    }
    let idx = s.rfind(':')?;
    Some((s[..idx].to_string(), s[idx + 1..].parse().ok()?))
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_mbps(s: &str) -> Result<i64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0);
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Err(format!("invalid bandwidth {:?}", s));
    }
    digits
        .parse::<i64>()
        .map_err(|_| format!("invalid bandwidth {:?}", s))
}

fn parse_hysteria2(raw: &str) -> Result<Profile, String> {
    let u = parse_url(raw)?;
    let mut password = u.username().to_string();
    if password.is_empty() {
        return Err("hysteria2: password: missing password".into());
    }
    if let Some(p) = u.password() {
        password.push(':');
        password.push_str(p);
    }
    let _ = host_port(&u, "hysteria2")?;
    let obfs = q(&u, "obfs")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !obfs.is_empty() && obfs != "salamander" {
        return Err(format!(
            "hysteria2: obfs={:?}: unsupported obfs type (only 'salamander' is supported)",
            obfs
        ));
    }
    let up = first_non_empty(&[q(&u, "up"), q(&u, "upmbps")]);
    let down = first_non_empty(&[q(&u, "down"), q(&u, "downmbps")]);
    parse_mbps(&up)?;
    parse_mbps(&down)?;
    Ok(Profile {
        protocol: "hysteria2".into(),
        label: fragment_of(&u),
        raw: raw.to_string(),
    })
}

fn parse_hysteria(raw: &str) -> Result<Profile, String> {
    let u = parse_url(raw)?;
    let _ = host_port(&u, "hysteria")?;
    if q(&u, "auth").unwrap_or_default().is_empty() {
        return Err("hysteria: auth: missing auth".into());
    }
    let up = first_non_empty(&[q(&u, "upmbps"), q(&u, "up")]);
    let down = first_non_empty(&[q(&u, "downmbps"), q(&u, "down")]);
    let up_n = parse_mbps(&up)?;
    let down_n = parse_mbps(&down)?;
    if up_n == 0 || down_n == 0 {
        return Err("hysteria: upmbps/downmbps: hysteria v1 needs both upmbps and downmbps (its congestion control is rate-based, not loss-based)".into());
    }
    Ok(Profile {
        protocol: "hysteria".into(),
        label: fragment_of(&u),
        raw: raw.to_string(),
    })
}

fn parse_tuic(raw: &str) -> Result<Profile, String> {
    let u = parse_url(raw)?;
    let uuid = u.username();
    if uuid.is_empty() {
        return Err("tuic: uuid: missing UUID".into());
    }
    if !is_uuid(uuid) {
        return Err("tuic: uuid: invalid UUID".into());
    }
    let password = u
        .password()
        .ok_or_else(|| "tuic: password: missing password".to_string())?;
    if password.is_empty() {
        return Err("tuic: password: missing password".into());
    }
    let _ = host_port(&u, "tuic")?;
    let congestion = first_non_empty(&[q(&u, "congestion_control"), q(&u, "congestion")])
        .trim()
        .to_ascii_lowercase();
    match congestion.as_str() {
        "" | "cubic" | "new_reno" | "bbr" => {}
        _ => {
            return Err(format!(
                "tuic: congestion_control={:?}: unsupported congestion_control (valid: cubic, new_reno, bbr)",
                congestion
            ));
        }
    }
    let udp = q(&u, "udp_relay_mode")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match udp.as_str() {
        "" | "native" | "quic" => {}
        _ => {
            return Err(format!(
                "tuic: udp_relay_mode={:?}: unsupported udp_relay_mode (valid: native, quic)",
                udp
            ));
        }
    }
    Ok(Profile {
        protocol: "tuic".into(),
        label: fragment_of(&u),
        raw: raw.to_string(),
    })
}

fn parse_anytls(raw: &str) -> Result<Profile, String> {
    let u = parse_url(raw)?;
    if u.username().is_empty() {
        return Err("anytls: password: missing password".into());
    }
    let _ = host_port(&u, "anytls")?;
    Ok(Profile {
        protocol: "anytls".into(),
        label: fragment_of(&u),
        raw: raw.to_string(),
    })
}

fn parse_wireguard(raw: &str) -> Result<Profile, String> {
    let mut section = String::new();
    let mut have_interface = false;
    let mut private_key = String::new();
    let mut address = Vec::new();
    let mut peers: Vec<(String, Option<String>)> = Vec::new();
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim().to_ascii_lowercase();
            match sec.as_str() {
                "interface" => {
                    if have_interface {
                        return Err(
                            "wireguard: config has more than one [Interface] section".into()
                        );
                    }
                    have_interface = true;
                    section = "interface".into();
                }
                "peer" => {
                    section = "peer".into();
                    peers.push((String::new(), None));
                }
                _ => section.clear(),
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match section.as_str() {
            "interface" => match key.as_str() {
                "privatekey" => private_key = value.to_string(),
                "address" => address = split_csv(value),
                "mtu" | "listenport" => {
                    value
                        .parse::<i64>()
                        .map_err(|e| format!("wireguard: [Interface]: {}: {}", key, e))?;
                }
                "dns" => {}
                _ => {}
            },
            "peer" => {
                let peer = peers.last_mut().unwrap();
                match key.as_str() {
                    "publickey" => peer.0 = value.to_string(),
                    "endpoint" => {
                        let (host, _port) = split_host_port(value).ok_or_else(|| {
                            format!(
                                "wireguard: [Peer]: Endpoint: {:?}: missing port in address",
                                value
                            )
                        })?;
                        peer.1 = Some(host);
                    }
                    "persistentkeepalive" => {
                        value.parse::<i64>().map_err(|e| {
                            format!("wireguard: [Peer]: PersistentKeepalive: {}", e)
                        })?;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if !have_interface {
        return Err("wireguard: config has no [Interface] section".into());
    }
    if private_key.is_empty() {
        return Err("wireguard: [Interface]: PrivateKey is required".into());
    }
    if address.is_empty() {
        return Err("wireguard: [Interface]: Address is required".into());
    }
    if peers.is_empty() {
        return Err("wireguard: config has no [Peer] section".into());
    }
    for (i, (pk, _)) in peers.iter().enumerate() {
        if pk.is_empty() {
            return Err(format!(
                "wireguard: [Peer] #{}: PublicKey is required",
                i + 1
            ));
        }
    }
    let label = peers.first().and_then(|p| p.1.clone()).unwrap_or_default();
    Ok(Profile {
        protocol: "wireguard".into(),
        label,
        raw: raw.to_string(),
    })
}

pub fn label_of(raw: &str) -> String {
    parse_link(raw).map(|p| p.label).unwrap_or_default()
}

/// Relabel a key exactly like v1.17.0's protocol modules: URL fragment for
/// link schemes (preserving everything else), "ps" for vmess (preserving
/// unknown fields and base64 flavour), refused for WireGuard configs.
pub fn set_label(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let label = label.trim();
    let p = parse_link(trimmed)?;
    if p.protocol == "vmess" {
        let prefix_len = 8; // "vmess://" case-insensitively has same byte len
        let payload = trimmed[prefix_len..].trim();
        let (decoded, flavor) = decode_b64_any(payload)
            .ok_or_else(|| "vmess: base64: invalid vmess base64 payload".to_string())?;
        let mut val: Value = serde_json::from_slice(&decoded)
            .map_err(|_| "vmess: json: invalid vmess JSON payload".to_string())?;
        let obj = val
            .as_object_mut()
            .ok_or_else(|| "vmess: json: invalid vmess JSON payload".to_string())?;
        obj.insert("ps".into(), Value::String(label.to_string()));
        let bytes = serde_json::to_vec(&val).map_err(|e| e.to_string())?;
        let encoded = match flavor {
            0 => STANDARD.encode(bytes),
            1 => STANDARD_NO_PAD.encode(bytes),
            2 => URL_SAFE.encode(bytes),
            _ => URL_SAFE_NO_PAD.encode(bytes),
        };
        return Ok(format!("vmess://{}", encoded));
    }
    if p.protocol == "wireguard" {
        return Err("this protocol's keys cannot be renamed: WireGuard".into());
    }
    // For ss legacy links url.Parse still works because the fragment sits at
    // the end. Use url crate to replace fragment while preserving query,
    // userinfo and host.
    let mut u = parse_url(trimmed)?;
    u.set_fragment(Some(label));
    Ok(u.to_string())
}

pub fn scheme_of(raw: &str) -> String {
    raw.trim()
        .split_once("://")
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default()
}
