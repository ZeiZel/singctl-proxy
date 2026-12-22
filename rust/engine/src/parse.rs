//! Share-link and configuration parsing compatible with singctl 1.17.0.
//!
//! All nine protocols are parsed here: VLESS, VMess, Trojan, Shadowsocks
//! (SIP002, legacy, 2022), Hysteria, Hysteria2, TUIC, AnyTLS and WireGuard.
//! Parsing is pure and does not touch the network.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Vless,
    Vmess,
    Trojan,
    Shadowsocks,
    Hysteria,
    Hysteria2,
    Tuic,
    AnyTls,
    WireGuard,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Vless => "vless",
            Self::Vmess => "vmess",
            Self::Trojan => "trojan",
            Self::Shadowsocks => "shadowsocks",
            Self::Hysteria => "hysteria",
            Self::Hysteria2 => "hysteria2",
            Self::Tuic => "tuic",
            Self::AnyTls => "anytls",
            Self::WireGuard => "wireguard",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "vless" => Some(Self::Vless),
            "vmess" => Some(Self::Vmess),
            "trojan" => Some(Self::Trojan),
            "shadowsocks" => Some(Self::Shadowsocks),
            "hysteria" => Some(Self::Hysteria),
            "hysteria2" => Some(Self::Hysteria2),
            "tuic" => Some(Self::Tuic),
            "anytls" => Some(Self::AnyTls),
            "wireguard" => Some(Self::WireGuard),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseErrorKind {
    Unsupported,
    NoProfiles,
    InvalidLink,
    MissingField,
    InvalidField,
    UnsupportedField,
    CannotRelabel,
    WireGuardIni,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub protocol: Option<&'static str>,
    pub field: String,
    pub value: String,
    pub kind: ParseErrorKind,
    pub message: String,
}

impl ParseError {
    fn new(
        protocol: Option<&'static str>,
        field: impl Into<String>,
        value: impl Into<String>,
        kind: ParseErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            field: field.into(),
            value: value.into(),
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(p) = self.protocol {
            if self.value.is_empty() {
                write!(f, "{p}: {}: {}", self.field, self.message)
            } else {
                write!(
                    f,
                    "{p}: {}=\"{}\": {}",
                    self.field, self.value, self.message
                )
            }
        } else if self.value.is_empty() {
            write!(f, "{}: {}", self.field, self.message)
        } else {
            write!(f, "{}={:?}: {}", self.field, self.value, self.message)
        }
    }
}

impl std::error::Error for ParseError {}

type ParseResult<T> = Result<T, ParseError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    None,
    Tls,
    Reality,
}

impl Security {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Tls => "tls",
            Self::Reality => "reality",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportType {
    Tcp,
    Ws,
    Grpc,
    Http,
    Xhttp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsParams {
    pub server_name: String,
    pub fingerprint: String,
    pub alpn: Vec<String>,
    pub insecure: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealityParams {
    pub enabled: bool,
    pub public_key: String,
    pub short_id: String,
    pub client_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportParams {
    pub kind: TransportType,
    pub service_name: String,
    pub max_transports: u8,
    pub path: String,
    pub host: Vec<String>,
    pub header_type: String,
    pub mode: String,
    pub extra: String,
}

impl Default for TransportParams {
    fn default() -> Self {
        Self {
            kind: TransportType::Tcp,
            service_name: String::new(),
            max_transports: 0,
            path: String::new(),
            host: Vec::new(),
            header_type: String::new(),
            mode: String::new(),
            extra: String::new(),
        }
    }
}

impl TransportParams {
    /// VLESS gRPC default from 1.17.0: two isolated transports.
    pub fn effective_max_transports(&self) -> u8 {
        if self.max_transports == 0 {
            2
        } else {
            self.max_transports
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VlessParams {
    pub uuid: String,
    pub host: String,
    pub port: u16,
    pub flow: String,
    pub security: Security,
    pub tls: TlsParams,
    pub reality: RealityParams,
    pub transport: TransportParams,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmessParams {
    pub uuid: String,
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub tls: TlsParams,
    pub transport: TransportParams,
    pub alter_id: i32,
    pub encryption: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrojanParams {
    pub password: String,
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub tls: TlsParams,
    pub reality: RealityParams,
    pub transport: TransportParams,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowsocksParams {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub method: String,
    pub plugin: String,
    pub plugin_options: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HysteriaParams {
    pub host: String,
    pub port: u16,
    pub tls: TlsParams,
    pub up_mbps: i32,
    pub down_mbps: i32,
    pub obfs: String,
    pub auth_str: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hysteria2Params {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub tls: TlsParams,
    pub up_mbps: i32,
    pub down_mbps: i32,
    pub obfs_type: String,
    pub obfs_password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuicParams {
    pub host: String,
    pub port: u16,
    pub uuid: String,
    pub password: String,
    pub tls: TlsParams,
    pub congestion_control: String,
    pub udp_relay_mode: String,
    pub zero_rtt_handshake: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnyTlsParams {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub tls: TlsParams,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGuardPeer {
    pub public_key: String,
    pub preshared_key: String,
    pub endpoint_host: String,
    pub endpoint_port: i32,
    pub allowed_ips: Vec<String>,
    pub persistent_keepalive: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGuardParams {
    pub private_key: String,
    pub address: Vec<String>,
    pub mtu: i32,
    pub listen_port: i32,
    pub dns: Vec<String>,
    pub peers: Vec<WireGuardPeer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", content = "params")]
pub enum Params {
    Vless(VlessParams),
    Vmess(VmessParams),
    Trojan(TrojanParams),
    Shadowsocks(ShadowsocksParams),
    Hysteria(HysteriaParams),
    Hysteria2(Hysteria2Params),
    Tuic(TuicParams),
    AnyTls(AnyTlsParams),
    WireGuard(WireGuardParams),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub protocol: Protocol,
    pub label: String,
    pub raw: String,
    pub params: Params,
}

impl Profile {
    /// Server endpoint (host, port) for this profile.
    pub fn server_endpoint(&self) -> (&str, u16) {
        match &self.params {
            Params::Vless(p) => (&p.host, p.port),
            Params::Vmess(p) => (&p.host, p.port),
            Params::Trojan(p) => (&p.host, p.port),
            Params::Shadowsocks(p) => (&p.host, p.port),
            Params::Hysteria(p) => (&p.host, p.port),
            Params::Hysteria2(p) => (&p.host, p.port),
            Params::Tuic(p) => (&p.host, p.port),
            Params::AnyTls(p) => (&p.host, p.port),
            Params::WireGuard(p) => p
                .peers
                .first()
                .map(|peer| {
                    (
                        peer.endpoint_host.as_str(),
                        peer.endpoint_port.max(0) as u16,
                    )
                })
                .unwrap_or(("", 0)),
        }
    }
}

const SCHEMES: &[&str] = &[
    "anytls",
    "hysteria",
    "hysteria2",
    "hy",
    "hy2",
    "ss",
    "trojan",
    "tuic",
    "vless",
    "vmess",
];

/// Every share-link scheme accepted by the registry, sorted.
pub fn schemes() -> Vec<&'static str> {
    SCHEMES.to_vec()
}

fn pe(
    protocol: &'static str,
    field: &str,
    value: &str,
    kind: ParseErrorKind,
    msg: &str,
) -> ParseError {
    ParseError::new(Some(protocol), field, value, kind, msg)
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8usize, 4, 4, 4, 12];
    parts
        .iter()
        .zip(lens)
        .all(|(p, len)| p.len() == len && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_port(protocol: &'static str, port_str: Option<&str>) -> ParseResult<u16> {
    match port_str {
        None | Some("") => Err(pe(
            protocol,
            "port",
            "",
            ParseErrorKind::MissingField,
            "missing port",
        )),
        Some(s) => match s.parse::<u16>() {
            Ok(p) if p > 0 => Ok(p),
            _ => Err(pe(
                protocol,
                "port",
                s,
                ParseErrorKind::InvalidField,
                "invalid port",
            )),
        },
    }
}

fn parse_host(protocol: &'static str, u: &url::Url) -> ParseResult<String> {
    match u.host_str() {
        Some(h) if !h.is_empty() => Ok(h.trim_matches(['[', ']']).to_string()),
        _ => Err(pe(
            protocol,
            "host",
            "",
            ParseErrorKind::MissingField,
            "missing host",
        )),
    }
}

fn parse_query(u: &url::Url) -> Vec<(String, String)> {
    u.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn q_get<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn first_non_empty<'a>(vals: &[&'a str]) -> &'a str {
    vals.iter().copied().find(|v| !v.is_empty()).unwrap_or("")
}

fn split_csv(s: &str) -> Vec<String> {
    if s.trim().is_empty() {
        return Vec::new();
    }
    s.split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn bool_flag(s: &str) -> bool {
    s == "1" || s.eq_ignore_ascii_case("true")
}

fn decode_label(u: &url::Url) -> String {
    percent_decode_str(u.fragment().unwrap_or(""))
        .decode_utf8_lossy()
        .into_owned()
}

fn valid_reality_client_version(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    parts.iter().all(|p| {
        !p.is_empty()
            && !p.starts_with('+')
            && !p.starts_with('-')
            && p.parse::<u16>().map(|n| n <= 255).unwrap_or(false)
    })
}

fn parse_transport(
    protocol: &'static str,
    pairs: &[(String, String)],
    allow_xhttp: bool,
) -> ParseResult<TransportParams> {
    let mut kind_s = q_get(pairs, "type").trim().to_ascii_lowercase();
    if kind_s.is_empty() {
        kind_s = "tcp".into();
    }
    if kind_s == "splithttp" {
        kind_s = "xhttp".into();
    }
    let kind = match kind_s.as_str() {
        "tcp" => TransportType::Tcp,
        "ws" => TransportType::Ws,
        "grpc" => TransportType::Grpc,
        "http" => TransportType::Http,
        "xhttp" if allow_xhttp => TransportType::Xhttp,
        _ => {
            return Err(pe(
                protocol,
                "type",
                &kind_s,
                ParseErrorKind::UnsupportedField,
                "unsupported transport type",
            ));
        }
    };
    let mut tp = TransportParams {
        kind,
        service_name: first_non_empty(&[q_get(pairs, "serviceName"), q_get(pairs, "servicename")])
            .to_string(),
        path: q_get(pairs, "path").to_string(),
        host: split_csv(q_get(pairs, "host")),
        header_type: q_get(pairs, "headerType").to_string(),
        ..Default::default()
    };
    if kind == TransportType::Grpc {
        let values: Vec<&str> = pairs
            .iter()
            .filter(|(k, _)| k == "grpcMaxTransports")
            .map(|(_, v)| v.as_str())
            .collect();
        if !values.is_empty() {
            let parsed = if values.len() == 1 {
                values[0].parse::<u8>().ok()
            } else {
                None
            };
            match parsed {
                Some(1..=4) => tp.max_transports = parsed.unwrap(),
                _ => {
                    return Err(pe(
                        protocol,
                        "grpcMaxTransports",
                        values[0],
                        ParseErrorKind::InvalidField,
                        "expected a single gRPC transport limit from 1 to 4",
                    ));
                }
            }
        }
    }
    if kind == TransportType::Xhttp {
        let mode = q_get(pairs, "mode").trim().to_ascii_lowercase();
        match mode.as_str() {
            "" | "auto" | "packet-up" | "stream-up" | "stream-one" => tp.mode = mode,
            _ => {
                return Err(pe(
                    protocol,
                    "mode",
                    &mode,
                    ParseErrorKind::UnsupportedField,
                    "unsupported xhttp mode",
                ));
            }
        }
        let extra = q_get(pairs, "extra");
        if !extra.is_empty() {
            let parsed: serde_json::Value = serde_json::from_str(extra).map_err(|_| {
                pe(
                    protocol,
                    "extra",
                    extra,
                    ParseErrorKind::InvalidField,
                    "invalid xhttp extra (must be valid JSON)",
                )
            })?;
            // serde_json with preserve_order keeps key order; to_string compacts.
            let compact = serde_json::to_string(&parsed).map_err(|_| {
                pe(
                    protocol,
                    "extra",
                    extra,
                    ParseErrorKind::InvalidField,
                    "invalid xhttp extra (must be valid JSON)",
                )
            })?;
            tp.extra = compact;
        }
    }
    Ok(tp)
}

fn parse_security(
    protocol: &'static str,
    pairs: &[(String, String)],
    default: Security,
    allow_none: bool,
) -> ParseResult<Security> {
    let s = q_get(pairs, "security").trim().to_ascii_lowercase();
    if s.is_empty() {
        return Ok(default);
    }
    match s.as_str() {
        "none" => {
            if allow_none {
                Ok(Security::None)
            } else {
                Err(pe(
                    protocol,
                    "security",
                    &s,
                    ParseErrorKind::UnsupportedField,
                    "trojan is TLS-only: security=none is not a valid trojan link",
                ))
            }
        }
        "tls" => Ok(Security::Tls),
        "reality" => Ok(Security::Reality),
        _ => Err(pe(
            protocol,
            "security",
            &s,
            ParseErrorKind::UnsupportedField,
            "unsupported security type",
        )),
    }
}

fn parse_tls(pairs: &[(String, String)]) -> TlsParams {
    TlsParams {
        server_name: q_get(pairs, "sni").to_string(),
        fingerprint: q_get(pairs, "fp").to_string(),
        alpn: split_csv(q_get(pairs, "alpn")),
        insecure: bool_flag(q_get(pairs, "allowInsecure")),
    }
}

fn parse_reality(
    protocol: &'static str,
    pairs: &[(String, String)],
    security: Security,
) -> ParseResult<RealityParams> {
    if security != Security::Reality {
        return Ok(RealityParams::default());
    }
    let pbk = q_get(pairs, "pbk");
    if pbk.is_empty() {
        return Err(pe(
            protocol,
            "pbk",
            "",
            ParseErrorKind::MissingField,
            "reality selected but public key (pbk) is missing",
        ));
    }
    Ok(RealityParams {
        enabled: true,
        public_key: pbk.to_string(),
        short_id: q_get(pairs, "sid").to_string(),
        client_version: String::new(),
    })
}

pub fn parse_link(raw: &str) -> ParseResult<Profile> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(unsupported(""));
    }
    let Some((scheme, _)) = trimmed.split_once("://") else {
        if sniff_wireguard(trimmed) {
            return parse_wireguard(trimmed);
        }
        return Err(unsupported(""));
    };
    match scheme.to_ascii_lowercase().as_str() {
        "vless" => parse_vless(trimmed),
        "vmess" => parse_vmess(trimmed),
        "trojan" => parse_trojan(trimmed),
        "ss" => parse_shadowsocks(trimmed),
        "hysteria" | "hy" => parse_hysteria(trimmed),
        "hysteria2" | "hy2" => parse_hysteria2(trimmed),
        "tuic" => parse_tuic(trimmed),
        "anytls" => parse_anytls(trimmed),
        _ => Err(unsupported(scheme)),
    }
}

fn unsupported(got: &str) -> ParseError {
    let list = schemes()
        .iter()
        .map(|s| format!("{s}://"))
        .collect::<Vec<_>>()
        .join(", ");
    if got.is_empty() {
        ParseError::new(
            None,
            "input",
            "",
            ParseErrorKind::Unsupported,
            format!("unsupported input: expected one of {list} (or a WireGuard config)"),
        )
    } else {
        ParseError::new(
            None,
            "input",
            got,
            ParseErrorKind::Unsupported,
            format!("unsupported input \"{got}\": expected one of {list}"),
        )
    }
}

fn parse_vless(raw: &str) -> ParseResult<Profile> {
    const P: &str = "vless";
    let u = url::Url::parse(raw).map_err(|_| {
        pe(
            P,
            "link",
            raw,
            ParseErrorKind::InvalidLink,
            "not a vless:// link",
        )
    })?;
    if !u.scheme().eq_ignore_ascii_case("vless") {
        return Err(pe(
            P,
            "scheme",
            u.scheme(),
            ParseErrorKind::InvalidLink,
            "not a vless:// link",
        ));
    }
    let username = u.username();
    let uuid = percent_decode_str(username)
        .decode_utf8_lossy()
        .into_owned();
    if uuid.is_empty() {
        return Err(pe(
            P,
            "uuid",
            "",
            ParseErrorKind::MissingField,
            "missing UUID",
        ));
    }
    if !is_uuid(&uuid) {
        return Err(pe(
            P,
            "uuid",
            &uuid,
            ParseErrorKind::InvalidField,
            "invalid UUID",
        ));
    }
    let host = parse_host(P, &u)?;
    let port = parse_port(P, u.port().map(|p| p.to_string()).as_deref())?;
    let pairs = parse_query(&u);

    let rcv = q_get(&pairs, "realityClientVersion").trim().to_string();
    let security = parse_security(P, &pairs, Security::None, true)?;
    if !rcv.is_empty() && security != Security::Reality {
        return Err(pe(
            P,
            "realityClientVersion",
            &rcv,
            ParseErrorKind::InvalidField,
            "realityClientVersion requires security=reality",
        ));
    }
    if !rcv.is_empty() && !valid_reality_client_version(&rcv) {
        return Err(pe(
            P,
            "realityClientVersion",
            &rcv,
            ParseErrorKind::InvalidField,
            "invalid REALITY client version (want major.minor.patch)",
        ));
    }

    let transport = parse_transport(P, &pairs, true)?;

    let enc = q_get(&pairs, "encryption").trim().to_ascii_lowercase();
    if !enc.is_empty() && enc != "none" {
        return Err(pe(
            P,
            "encryption",
            &enc,
            ParseErrorKind::UnsupportedField,
            "unsupported encryption (only 'none' is supported)",
        ));
    }

    let mut reality = parse_reality(P, &pairs, security)?;
    reality.client_version = rcv;

    Ok(Profile {
        protocol: Protocol::Vless,
        label: decode_label(&u),
        raw: raw.to_string(),
        params: Params::Vless(VlessParams {
            uuid,
            host,
            port,
            flow: q_get(&pairs, "flow").trim().to_string(),
            security,
            tls: parse_tls(&pairs),
            reality,
            transport,
        }),
    })
}

#[derive(Debug, Deserialize, Serialize, Default)]
struct VmessJson {
    #[serde(default)]
    v: String,
    #[serde(default)]
    ps: String,
    #[serde(default)]
    add: String,
    #[serde(default)]
    port: serde_json::Value,
    #[serde(default)]
    id: String,
    #[serde(default)]
    aid: serde_json::Value,
    #[serde(default)]
    scy: String,
    #[serde(default)]
    net: String,
    #[serde(rename = "type", default)]
    ty: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    tls: String,
    #[serde(default)]
    sni: String,
    #[serde(default)]
    alpn: String,
    #[serde(default)]
    fp: String,
}

fn vmess_num_or_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn decode_vmess_base64(s: &str) -> Result<(Vec<u8>, u8), ParseError> {
    let s = s.trim();
    let engines: [(u8, &base64::engine::general_purpose::GeneralPurpose); 4] = [
        (0, &STANDARD),
        (1, &STANDARD_NO_PAD),
        (2, &URL_SAFE),
        (3, &URL_SAFE_NO_PAD),
    ];
    for (id, enc) in engines {
        if let Ok(b) = enc.decode(s) {
            return Ok((b, id));
        }
    }
    Err(pe(
        "vmess",
        "base64",
        s,
        ParseErrorKind::InvalidField,
        "invalid vmess base64 payload",
    ))
}

fn encode_vmess_base64(bytes: &[u8], flavour: u8) -> String {
    match flavour {
        0 => STANDARD.encode(bytes),
        1 => STANDARD_NO_PAD.encode(bytes),
        2 => URL_SAFE.encode(bytes),
        _ => URL_SAFE_NO_PAD.encode(bytes),
    }
}

fn parse_vmess(raw: &str) -> ParseResult<Profile> {
    const P: &str = "vmess";
    let trimmed = raw.trim();
    if !trimmed.to_ascii_lowercase().starts_with("vmess://") {
        return Err(pe(
            P,
            "scheme",
            trimmed,
            ParseErrorKind::InvalidLink,
            "not a vmess:// link",
        ));
    }
    let payload = &trimmed[8..];
    let (decoded, _) = decode_vmess_base64(payload)?;
    let vj: VmessJson = serde_json::from_slice(&decoded).map_err(|_| {
        pe(
            P,
            "json",
            String::from_utf8_lossy(&decoded).as_ref(),
            ParseErrorKind::InvalidField,
            "invalid vmess JSON payload",
        )
    })?;
    if vj.add.is_empty() {
        return Err(pe(
            P,
            "add",
            "",
            ParseErrorKind::MissingField,
            "missing host",
        ));
    }
    if !is_uuid(&vj.id) {
        return Err(pe(
            P,
            "id",
            &vj.id,
            ParseErrorKind::InvalidField,
            "invalid UUID",
        ));
    }
    let port_s = match vmess_num_or_string(&vj.port) {
        Some(s) if !s.is_empty() => s,
        _ => {
            return Err(pe(
                P,
                "port",
                &vj.port.to_string(),
                ParseErrorKind::MissingField,
                "missing port",
            ));
        }
    };
    let port: u16 = match port_s.parse::<u16>() {
        Ok(p) if p > 0 => p,
        _ => {
            return Err(pe(
                P,
                "port",
                &port_s,
                ParseErrorKind::InvalidField,
                "invalid port",
            ));
        }
    };
    let mut alter_id = 0i32;
    if let Some(aid) = vmess_num_or_string(&vj.aid)
        && !aid.is_empty()
    {
        alter_id = aid.parse::<i32>().map_err(|_| {
            pe(
                P,
                "aid",
                &aid,
                ParseErrorKind::InvalidField,
                "invalid vmess alterId (aid)",
            )
        })?;
    }
    let encryption = {
        let s = vj.scy.trim().to_ascii_lowercase();
        if s.is_empty() { "auto".to_string() } else { s }
    };
    let mut net_s = vj.net.trim().to_ascii_lowercase();
    if net_s.is_empty() {
        net_s = "tcp".into();
    }
    let kind = match net_s.as_str() {
        "tcp" => TransportType::Tcp,
        "grpc" => TransportType::Grpc,
        "ws" => TransportType::Ws,
        "h2" | "http" => TransportType::Http,
        _ => {
            return Err(pe(
                P,
                "net",
                &net_s,
                ParseErrorKind::UnsupportedField,
                "unsupported transport type",
            ));
        }
    };
    let mut tp = TransportParams {
        kind,
        host: split_csv(&vj.host),
        header_type: vj.ty.clone(),
        ..Default::default()
    };
    if kind == TransportType::Grpc {
        tp.service_name = vj.path.clone();
    } else {
        tp.path = vj.path.clone();
    }
    let security = if vj.tls.trim().eq_ignore_ascii_case("tls") {
        Security::Tls
    } else {
        Security::None
    };
    Ok(Profile {
        protocol: Protocol::Vmess,
        label: vj.ps.clone(),
        raw: raw.to_string(),
        params: Params::Vmess(VmessParams {
            uuid: vj.id,
            host: vj.add,
            port,
            security,
            tls: TlsParams {
                server_name: vj.sni,
                fingerprint: vj.fp,
                alpn: split_csv(&vj.alpn),
                insecure: false,
            },
            transport: tp,
            alter_id,
            encryption,
        }),
    })
}

fn parse_trojan(raw: &str) -> ParseResult<Profile> {
    const P: &str = "trojan";
    let trimmed = raw.trim();
    let u = url::Url::parse(trimmed).map_err(|_| {
        pe(
            P,
            "link",
            trimmed,
            ParseErrorKind::InvalidLink,
            "not a trojan:// link",
        )
    })?;
    if !u.scheme().eq_ignore_ascii_case("trojan") {
        return Err(pe(
            P,
            "scheme",
            u.scheme(),
            ParseErrorKind::InvalidLink,
            "not a trojan:// link",
        ));
    }
    let password = percent_decode_str(u.username())
        .decode_utf8_lossy()
        .into_owned();
    if password.is_empty() {
        return Err(pe(
            P,
            "password",
            "",
            ParseErrorKind::MissingField,
            "missing password",
        ));
    }
    let host = parse_host(P, &u)?;
    let port = parse_port(P, u.port().map(|p| p.to_string()).as_deref())?;
    let pairs = parse_query(&u);
    let security = parse_security(P, &pairs, Security::Tls, false)?;
    let transport = parse_transport(P, &pairs, false)?;
    let reality = parse_reality(P, &pairs, security)?;
    Ok(Profile {
        protocol: Protocol::Trojan,
        label: decode_label(&u),
        raw: trimmed.to_string(),
        params: Params::Trojan(TrojanParams {
            password,
            host,
            port,
            security,
            tls: parse_tls(&pairs),
            reality,
            transport,
        }),
    })
}

fn decode_ss_base64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    for enc in [&URL_SAFE, &URL_SAFE_NO_PAD, &STANDARD, &STANDARD_NO_PAD] {
        if let Ok(b) = enc.decode(s) {
            return Some(b);
        }
    }
    None
}

fn cut_exactly_one_colon(s: &str) -> Option<(&str, &str)> {
    let (m, p) = s.split_once(':')?;

    if p.contains(':') {
        return None;
    }
    Some((m, p))
}

fn split_host_port(s: &str) -> Option<(String, String)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = after.strip_prefix(':')?;
        return Some((host.to_string(), port.to_string()));
    }
    let idx = s.rfind(':')?;
    Some((s[..idx].to_string(), s[idx + 1..].to_string()))
}

fn parse_shadowsocks(raw: &str) -> ParseResult<Profile> {
    const P: &str = "shadowsocks";
    let trimmed = raw.trim();
    let Some(idx) = trimmed.find("://") else {
        return Err(pe(
            P,
            "link",
            raw,
            ParseErrorKind::InvalidLink,
            "malformed link",
        ));
    };
    if !trimmed[..idx].eq_ignore_ascii_case("ss") {
        return Err(pe(
            P,
            "scheme",
            &trimmed[..idx],
            ParseErrorKind::InvalidLink,
            "malformed link",
        ));
    }
    let body = &trimmed[idx + 3..];
    let (body_no_frag, fragment) = match body.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (body, None),
    };
    let mut method = String::new();
    let mut password = String::new();
    let host: String;
    let port_str: String;
    let mut name = String::new();
    let mut plugin_name = String::new();
    let mut plugin_opts = String::new();

    if body_no_frag.contains('@') {
        let u = url::Url::parse(trimmed).map_err(|_| {
            pe(
                P,
                "link",
                raw,
                ParseErrorKind::InvalidLink,
                "malformed link",
            )
        })?;
        if u.username().is_empty() && u.password().is_none() {
            return Err(pe(
                P,
                "password",
                "",
                ParseErrorKind::MissingField,
                "missing password",
            ));
        }
        let raw_username = percent_decode_str(u.username())
            .decode_utf8_lossy()
            .into_owned();
        if let Some(pw) = u.password() {
            // An unescaped ':' was present in the raw userinfo: the URL parser
            // split it for us (and password() returns percent-encoded text).
            method = raw_username;
            password = percent_decode_str(pw).decode_utf8_lossy().into_owned();
        } else {
            let mut decoded_pair = None;
            if let Some(decoded) = decode_ss_base64(&raw_username)
                && let Ok(plain) = String::from_utf8(decoded)
                && let Some((m, p)) = cut_exactly_one_colon(&plain)
            {
                decoded_pair = Some((m.to_string(), p.to_string()));
            }
            if let Some((m, p)) = decoded_pair {
                method = m;
                password = p;
            } else if let Some((m, p)) = cut_exactly_one_colon(&raw_username) {
                method = m.to_string();
                password = p.to_string();
            }
        }
        host = parse_host(P, &u)?;
        port_str = u.port().map(|p| p.to_string()).unwrap_or_default();
        name = decode_label(&u);
        let plugin = u
            .query_pairs()
            .find(|(k, _)| k == "plugin")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        if !plugin.is_empty() {
            if let Some((n, o)) = plugin.split_once(';') {
                plugin_name = n.to_string();
                plugin_opts = o.to_string();
            } else {
                plugin_name = plugin;
            }
        }
    } else {
        if let Some(frag) = fragment {
            match percent_decode_str(frag).decode_utf8() {
                Ok(s) => name = s.into_owned(),
                Err(_) => name = frag.to_string(),
            }
        }
        let decoded = decode_ss_base64(body_no_frag).ok_or_else(|| {
            pe(
                P,
                "link",
                raw,
                ParseErrorKind::InvalidLink,
                "malformed link",
            )
        })?;
        let plain = String::from_utf8_lossy(&decoded).into_owned();
        let at = plain.rfind('@').ok_or_else(|| {
            pe(
                P,
                "link",
                raw,
                ParseErrorKind::InvalidLink,
                "malformed link",
            )
        })?;
        let (method_password, host_port) = (&plain[..at], &plain[at + 1..]);
        let (m, p) = method_password.split_once(':').ok_or_else(|| {
            pe(
                P,
                "link",
                raw,
                ParseErrorKind::InvalidLink,
                "malformed link",
            )
        })?;
        method = m.to_string();
        password = p.to_string();
        let (h, p) = split_host_port(host_port).ok_or_else(|| {
            pe(
                P,
                "link",
                host_port,
                ParseErrorKind::InvalidLink,
                "malformed link",
            )
        })?;
        host = h;
        port_str = p;
    }

    if method.is_empty() {
        return Err(pe(
            P,
            "method",
            "",
            ParseErrorKind::MissingField,
            "missing encryption method",
        ));
    }
    if password.is_empty() {
        return Err(pe(
            P,
            "password",
            "",
            ParseErrorKind::MissingField,
            "missing password",
        ));
    }
    if host.is_empty() {
        return Err(pe(
            P,
            "host",
            "",
            ParseErrorKind::MissingField,
            "missing host",
        ));
    }
    let port = parse_port(P, Some(port_str.as_str()))?;
    Ok(Profile {
        protocol: Protocol::Shadowsocks,
        label: name,
        raw: raw.to_string(),
        params: Params::Shadowsocks(ShadowsocksParams {
            host,
            port,
            password,
            method,
            plugin: plugin_name,
            plugin_options: plugin_opts,
        }),
    })
}

fn parse_mbps(s: &str) -> Result<i32, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Err(());
    }
    digits.parse::<i32>().map_err(|_| ())
}

fn parse_hysteria(raw: &str) -> ParseResult<Profile> {
    const P: &str = "hysteria";
    let trimmed = raw.trim();
    let u = url::Url::parse(trimmed).map_err(|_| {
        pe(
            P,
            "link",
            trimmed,
            ParseErrorKind::InvalidLink,
            "not a hysteria:// link",
        )
    })?;
    if !u.scheme().eq_ignore_ascii_case("hysteria") && !u.scheme().eq_ignore_ascii_case("hy") {
        return Err(pe(
            P,
            "scheme",
            u.scheme(),
            ParseErrorKind::InvalidLink,
            "not a hysteria:// link",
        ));
    }
    let host = parse_host(P, &u)?;
    let port = parse_port(P, u.port().map(|p| p.to_string()).as_deref())?;
    let pairs = parse_query(&u);
    let auth = q_get(&pairs, "auth");
    if auth.is_empty() {
        return Err(pe(
            P,
            "auth",
            "",
            ParseErrorKind::MissingField,
            "missing auth",
        ));
    }
    let up_raw = first_non_empty(&[q_get(&pairs, "upmbps"), q_get(&pairs, "up")]);
    let down_raw = first_non_empty(&[q_get(&pairs, "downmbps"), q_get(&pairs, "down")]);
    let up_mbps = parse_mbps(up_raw).map_err(|_| {
        pe(
            P,
            "upmbps",
            q_get(&pairs, "upmbps"),
            ParseErrorKind::InvalidField,
            "invalid syntax",
        )
    })?;
    let down_mbps = parse_mbps(down_raw).map_err(|_| {
        pe(
            P,
            "downmbps",
            q_get(&pairs, "downmbps"),
            ParseErrorKind::InvalidField,
            "invalid syntax",
        )
    })?;
    if up_mbps == 0 || down_mbps == 0 {
        return Err(pe(
            P,
            "upmbps/downmbps",
            "",
            ParseErrorKind::MissingField,
            "hysteria v1 needs both upmbps and downmbps (its congestion control is rate-based, not loss-based)",
        ));
    }
    let sni = first_non_empty(&[q_get(&pairs, "peer"), q_get(&pairs, "sni")]);
    Ok(Profile {
        protocol: Protocol::Hysteria,
        label: decode_label(&u),
        raw: trimmed.to_string(),
        params: Params::Hysteria(HysteriaParams {
            host,
            port,
            tls: TlsParams {
                server_name: sni.to_string(),
                fingerprint: String::new(),
                alpn: split_csv(q_get(&pairs, "alpn")),
                insecure: bool_flag(q_get(&pairs, "insecure")),
            },
            up_mbps,
            down_mbps,
            obfs: q_get(&pairs, "obfs").to_string(),
            auth_str: auth.to_string(),
        }),
    })
}

fn parse_hysteria2(raw: &str) -> ParseResult<Profile> {
    const P: &str = "hysteria2";
    let trimmed = raw.trim();
    let u = url::Url::parse(trimmed).map_err(|_| {
        pe(
            P,
            "link",
            trimmed,
            ParseErrorKind::InvalidLink,
            "not a hysteria2:// link",
        )
    })?;
    if !u.scheme().eq_ignore_ascii_case("hysteria2") && !u.scheme().eq_ignore_ascii_case("hy2") {
        return Err(pe(
            P,
            "scheme",
            u.scheme(),
            ParseErrorKind::InvalidLink,
            "not a hysteria2:// link",
        ));
    }
    let username = percent_decode_str(u.username())
        .decode_utf8_lossy()
        .into_owned();
    if username.is_empty() {
        return Err(pe(
            P,
            "password",
            "",
            ParseErrorKind::MissingField,
            "missing password",
        ));
    }
    let password = if let Some(pw) = u.password() {
        format!("{username}:{}", percent_decode_str(pw).decode_utf8_lossy())
    } else {
        username
    };
    let host = parse_host(P, &u)?;
    let port = parse_port(P, u.port().map(|p| p.to_string()).as_deref())?;
    let pairs = parse_query(&u);
    let obfs_type = q_get(&pairs, "obfs").trim().to_ascii_lowercase();
    if !obfs_type.is_empty() && obfs_type != "salamander" {
        return Err(pe(
            P,
            "obfs",
            &obfs_type,
            ParseErrorKind::UnsupportedField,
            "unsupported obfs type (only 'salamander' is supported)",
        ));
    }
    let up_mbps = parse_mbps(first_non_empty(&[
        q_get(&pairs, "up"),
        q_get(&pairs, "upmbps"),
    ]))
    .map_err(|_| {
        pe(
            P,
            "up",
            q_get(&pairs, "up"),
            ParseErrorKind::InvalidField,
            "invalid syntax",
        )
    })?;
    let down_mbps = parse_mbps(first_non_empty(&[
        q_get(&pairs, "down"),
        q_get(&pairs, "downmbps"),
    ]))
    .map_err(|_| {
        pe(
            P,
            "down",
            q_get(&pairs, "down"),
            ParseErrorKind::InvalidField,
            "invalid syntax",
        )
    })?;
    let sni = first_non_empty(&[q_get(&pairs, "sni"), q_get(&pairs, "peer")]);
    let insecure =
        bool_flag(q_get(&pairs, "insecure")) || bool_flag(q_get(&pairs, "allowInsecure"));
    Ok(Profile {
        protocol: Protocol::Hysteria2,
        label: decode_label(&u),
        raw: trimmed.to_string(),
        params: Params::Hysteria2(Hysteria2Params {
            host,
            port,
            password,
            tls: TlsParams {
                server_name: sni.to_string(),
                fingerprint: String::new(),
                alpn: split_csv(q_get(&pairs, "alpn")),
                insecure,
            },
            up_mbps,
            down_mbps,
            obfs_type,
            obfs_password: q_get(&pairs, "obfs-password").to_string(),
        }),
    })
}

fn parse_tuic(raw: &str) -> ParseResult<Profile> {
    const P: &str = "tuic";
    let trimmed = raw.trim();
    let u = url::Url::parse(trimmed).map_err(|_| {
        pe(
            P,
            "link",
            trimmed,
            ParseErrorKind::InvalidLink,
            "not a tuic:// link",
        )
    })?;
    if !u.scheme().eq_ignore_ascii_case("tuic") {
        return Err(pe(
            P,
            "scheme",
            u.scheme(),
            ParseErrorKind::InvalidLink,
            "not a tuic:// link",
        ));
    }
    let uuid = percent_decode_str(u.username())
        .decode_utf8_lossy()
        .into_owned();
    if uuid.is_empty() {
        return Err(pe(
            P,
            "uuid",
            "",
            ParseErrorKind::MissingField,
            "missing UUID",
        ));
    }
    if !is_uuid(&uuid) {
        return Err(pe(
            P,
            "uuid",
            &uuid,
            ParseErrorKind::InvalidField,
            "invalid UUID",
        ));
    }
    let Some(pw) = u.password() else {
        return Err(pe(
            P,
            "password",
            "",
            ParseErrorKind::MissingField,
            "missing password",
        ));
    };
    let password = percent_decode_str(pw).decode_utf8_lossy().into_owned();
    if password.is_empty() {
        return Err(pe(
            P,
            "password",
            "",
            ParseErrorKind::MissingField,
            "missing password",
        ));
    }
    let host = parse_host(P, &u)?;
    let port = parse_port(P, u.port().map(|p| p.to_string()).as_deref())?;
    let pairs = parse_query(&u);
    let congestion = first_non_empty(&[
        q_get(&pairs, "congestion_control"),
        q_get(&pairs, "congestion"),
    ])
    .trim()
    .to_ascii_lowercase();
    match congestion.as_str() {
        "" | "cubic" | "new_reno" | "bbr" => {}
        _ => {
            return Err(pe(
                P,
                "congestion_control",
                &congestion,
                ParseErrorKind::UnsupportedField,
                "unsupported congestion_control (valid: cubic, new_reno, bbr)",
            ));
        }
    }
    let udp_relay_mode = q_get(&pairs, "udp_relay_mode").trim().to_ascii_lowercase();
    match udp_relay_mode.as_str() {
        "" | "native" | "quic" => {}
        _ => {
            return Err(pe(
                P,
                "udp_relay_mode",
                &udp_relay_mode,
                ParseErrorKind::UnsupportedField,
                "unsupported udp_relay_mode (valid: native, quic)",
            ));
        }
    }
    let zero_rtt = first_non_empty(&[
        q_get(&pairs, "zero_rtt_handshake"),
        q_get(&pairs, "reduce_rtt"),
    ]);
    let insecure = first_non_empty(&[
        q_get(&pairs, "allow_insecure"),
        q_get(&pairs, "insecure"),
        q_get(&pairs, "allowInsecure"),
    ]);
    Ok(Profile {
        protocol: Protocol::Tuic,
        label: decode_label(&u),
        raw: trimmed.to_string(),
        params: Params::Tuic(TuicParams {
            host,
            port,
            uuid,
            password,
            tls: TlsParams {
                server_name: q_get(&pairs, "sni").to_string(),
                fingerprint: String::new(),
                alpn: split_csv(q_get(&pairs, "alpn")),
                insecure: bool_flag(insecure),
            },
            congestion_control: congestion,
            udp_relay_mode,
            zero_rtt_handshake: bool_flag(zero_rtt),
        }),
    })
}

fn parse_anytls(raw: &str) -> ParseResult<Profile> {
    const P: &str = "anytls";
    let trimmed = raw.trim();
    let u = url::Url::parse(trimmed).map_err(|_| {
        pe(
            P,
            "link",
            trimmed,
            ParseErrorKind::InvalidLink,
            "not an anytls:// link",
        )
    })?;
    if !u.scheme().eq_ignore_ascii_case("anytls") {
        return Err(pe(
            P,
            "scheme",
            u.scheme(),
            ParseErrorKind::InvalidLink,
            "not an anytls:// link",
        ));
    }
    let password = percent_decode_str(u.username())
        .decode_utf8_lossy()
        .into_owned();
    if password.is_empty() {
        return Err(pe(
            P,
            "password",
            "",
            ParseErrorKind::MissingField,
            "missing password",
        ));
    }
    let host = parse_host(P, &u)?;
    let port = parse_port(P, u.port().map(|p| p.to_string()).as_deref())?;
    let pairs = parse_query(&u);
    let insecure =
        bool_flag(q_get(&pairs, "insecure")) || bool_flag(q_get(&pairs, "allowInsecure"));
    Ok(Profile {
        protocol: Protocol::AnyTls,
        label: decode_label(&u),
        raw: trimmed.to_string(),
        params: Params::AnyTls(AnyTlsParams {
            host,
            port,
            password,
            tls: TlsParams {
                server_name: q_get(&pairs, "sni").to_string(),
                fingerprint: q_get(&pairs, "fp").to_string(),
                alpn: split_csv(q_get(&pairs, "alpn")),
                insecure,
            },
        }),
    })
}

/// Conservative WireGuard config sniffer: a bare `[Interface]` header line.
pub fn sniff_wireguard(raw: &str) -> bool {
    raw.lines()
        .any(|line| line.trim().eq_ignore_ascii_case("[interface]"))
}

fn split_endpoint(v: &str) -> Result<(String, i32), ParseError> {
    let (host, port_s) = split_host_port(v).ok_or_else(|| {
        pe(
            "wireguard",
            "Endpoint",
            v,
            ParseErrorKind::WireGuardIni,
            "endpoint must be host:port",
        )
    })?;
    let port = port_s.parse::<i32>().map_err(|_| {
        pe(
            "wireguard",
            "Endpoint",
            v,
            ParseErrorKind::WireGuardIni,
            &format!("invalid port \"{port_s}\""),
        )
    })?;
    Ok((host, port))
}

fn parse_wireguard(raw: &str) -> ParseResult<Profile> {
    const P: &str = "wireguard";
    let mut params = WireGuardParams::default();
    let mut have_interface = false;
    let mut section = "";
    let mut cur_peer: Option<usize> = None;

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim().to_ascii_lowercase();
            match name.as_str() {
                "interface" => {
                    if have_interface {
                        return Err(pe(
                            P,
                            "Interface",
                            "",
                            ParseErrorKind::WireGuardIni,
                            "config has more than one [Interface] section",
                        ));
                    }
                    have_interface = true;
                    section = "interface";
                    cur_peer = None;
                }
                "peer" => {
                    section = "peer";
                    params.peers.push(WireGuardPeer::default());
                    cur_peer = Some(params.peers.len() - 1);
                }
                _ => {
                    section = "";
                    cur_peer = None;
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match section {
            "interface" => match key.as_str() {
                "privatekey" => params.private_key = value.to_string(),
                "address" => params.address = split_csv(value),
                "mtu" => {
                    params.mtu = value.parse::<i32>().map_err(|e| {
                        pe(
                            P,
                            "MTU",
                            value,
                            ParseErrorKind::WireGuardIni,
                            &e.to_string(),
                        )
                    })?
                }
                "listenport" => {
                    params.listen_port = value.parse::<i32>().map_err(|e| {
                        pe(
                            P,
                            "ListenPort",
                            value,
                            ParseErrorKind::WireGuardIni,
                            &e.to_string(),
                        )
                    })?
                }
                "dns" => params.dns = split_csv(value),
                _ => {}
            },
            "peer" => {
                let Some(idx) = cur_peer else { continue };
                let peer = &mut params.peers[idx];
                match key.as_str() {
                    "publickey" => peer.public_key = value.to_string(),
                    "presharedkey" => peer.preshared_key = value.to_string(),
                    "endpoint" => {
                        let (h, p) = split_endpoint(value)?;
                        peer.endpoint_host = h;
                        peer.endpoint_port = p;
                    }
                    "allowedips" => peer.allowed_ips = split_csv(value),
                    "persistentkeepalive" => {
                        peer.persistent_keepalive = value.parse::<i32>().map_err(|e| {
                            pe(
                                P,
                                "PersistentKeepalive",
                                value,
                                ParseErrorKind::WireGuardIni,
                                &e.to_string(),
                            )
                        })?
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if !have_interface {
        return Err(pe(
            P,
            "Interface",
            "",
            ParseErrorKind::WireGuardIni,
            "config has no [Interface] section",
        ));
    }
    if params.private_key.is_empty() {
        return Err(pe(
            P,
            "PrivateKey",
            "",
            ParseErrorKind::WireGuardIni,
            "[Interface]: PrivateKey is required",
        ));
    }
    if params.address.is_empty() {
        return Err(pe(
            P,
            "Address",
            "",
            ParseErrorKind::WireGuardIni,
            "[Interface]: Address is required",
        ));
    }
    if params.peers.is_empty() {
        return Err(pe(
            P,
            "Peer",
            "",
            ParseErrorKind::WireGuardIni,
            "config has no [Peer] section",
        ));
    }
    for (i, peer) in params.peers.iter().enumerate() {
        if peer.public_key.is_empty() {
            return Err(pe(
                P,
                "PublicKey",
                "",
                ParseErrorKind::WireGuardIni,
                &format!("[Peer] #{}: PublicKey is required", i + 1),
            ));
        }
    }
    let label = params
        .peers
        .first()
        .map(|p| p.endpoint_host.clone())
        .unwrap_or_default();
    Ok(Profile {
        protocol: Protocol::WireGuard,
        label,
        raw: raw.to_string(),
        params: Params::WireGuard(params),
    })
}

fn split_links(raw: &str) -> Vec<String> {
    // Find scheme starts anchored on a word boundary, case-insensitively.
    let bytes = raw.as_bytes();
    let mut starts = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !raw.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary {
            let rest = &raw[i..];
            let mut found = None;
            for scheme in SCHEMES {
                let needle = format!("{scheme}://");
                if rest
                    .as_bytes()
                    .get(..needle.len())
                    .map(|b| b.eq_ignore_ascii_case(needle.as_bytes()))
                    .unwrap_or(false)
                {
                    found = Some(needle.len());
                    break;
                }
            }
            if let Some(len) = found {
                starts.push(i);
                i += len;
                continue;
            }
        }
        i += 1;
    }
    if starts.is_empty() {
        return vec![raw.to_string()];
    }
    let mut out = Vec::new();
    for (idx, start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(raw.len());
        let tok = raw[*start..end]
            .trim()
            .trim_end_matches([',', ';', '\r', '\n', '\t', ' ']);
        if !tok.is_empty() {
            out.push(tok.to_string());
        }
    }
    out
}

/// Parse a batch of raw inputs preserving order.
pub fn parse_all(raws: &[String]) -> ParseResult<Vec<Profile>> {
    let mut out = Vec::new();
    for raw in raws {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if sniff_wireguard(trimmed) {
            out.push(parse_link(trimmed)?);
            continue;
        }
        for tok in split_links(trimmed) {
            out.push(parse_link(&tok)?);
        }
    }
    if out.is_empty() {
        return Err(ParseError::new(
            None,
            "input",
            "",
            ParseErrorKind::NoProfiles,
            "no link provided",
        ));
    }
    Ok(out)
}

fn replace_fragment_link(raw: &str, label: &str) -> ParseResult<String> {
    let trimmed = raw.trim();
    let mut u = url::Url::parse(trimmed).map_err(|_| {
        ParseError::new(
            None,
            "link",
            trimmed,
            ParseErrorKind::InvalidLink,
            "malformed link",
        )
    })?;
    u.set_fragment(Some(label.trim()));
    Ok(u.into())
}

/// Rename a parsed share link while preserving everything else.
pub fn set_label(raw: &str, label: &str) -> ParseResult<String> {
    let trimmed = raw.trim();
    let label = label.trim();
    let profile = parse_link(trimmed)?;
    match profile.protocol {
        Protocol::Vmess => {
            let payload = &trimmed[8..];
            let (decoded, flavour) = decode_vmess_base64(payload)?;
            let mut fields: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&decoded).map_err(|_| {
                    pe(
                        "vmess",
                        "json",
                        String::from_utf8_lossy(&decoded).as_ref(),
                        ParseErrorKind::InvalidField,
                        "invalid vmess JSON payload",
                    )
                })?;
            fields.insert("ps".into(), serde_json::Value::String(label.to_string()));
            let new_json =
                serde_json::to_vec(&serde_json::Value::Object(fields)).map_err(|_| {
                    pe(
                        "vmess",
                        "json",
                        "",
                        ParseErrorKind::InvalidField,
                        "invalid vmess JSON payload",
                    )
                })?;
            Ok(format!(
                "vmess://{}",
                encode_vmess_base64(&new_json, flavour)
            ))
        }
        Protocol::WireGuard => Err(pe(
            "wireguard",
            "label",
            "",
            ParseErrorKind::CannotRelabel,
            "this protocol's keys cannot be renamed",
        )),
        _ => replace_fragment_link(trimmed, label),
    }
}

/// Helper used by URLTest and egress code: parse host/port from a probe URL.
pub fn parse_url_host_port(raw: &str) -> Result<(String, u16, bool), String> {
    let u = url::Url::parse(raw).map_err(|e| e.to_string())?;
    let host = u
        .host_str()
        .ok_or_else(|| "url has no host".to_string())?
        .to_string();
    let port = u.port_or_known_default().unwrap_or(80);
    let tls = u.scheme().eq_ignore_ascii_case("https");
    Ok((host, port, tls))
}

/// Format a host:port for display, bracketing IPv6 literals.
pub fn format_host_port(host: &str, port: u16) -> String {
    if host
        .parse::<IpAddr>()
        .map(|ip| ip.is_ipv6())
        .unwrap_or(false)
    {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}
