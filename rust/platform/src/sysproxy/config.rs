use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Exclude,
    Include,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Exclude => "exclude",
            Mode::Include => "include",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Mode::Off),
            "exclude" => Some(Mode::Exclude),
            "include" => Some(Mode::Include),
            _ => None,
        }
    }
}

pub const DEFAULT_SERVICE: &str = "Wi-Fi";
pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PROXY_PORT: u16 = 2080;
pub const LEGACY_PAC_PORT: u16 = 21080;

pub const DEFAULT_DIRECT_RULES: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "169.254.0.0/16",
    "127.0.0.0/8",
    "*.ru",
    "*.xn--p1ai",
    "*.local",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub mode: Mode,
    pub host: String,
    pub port: u16,
    pub service: String,
    pub pac_port: u16,
    pub bypass_plain_hostnames: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PROXY_PORT,
            service: DEFAULT_SERVICE.to_string(),
            pac_port: 0,
            bypass_plain_hostnames: true,
            proxy: Vec::new(),
            direct: DEFAULT_DIRECT_RULES.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl Config {
    pub fn proxy_directive(&self) -> String {
        format!("PROXY {}:{}", self.host, self.port)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.service.trim().is_empty() {
            return Err("sysproxy: service is required".to_string());
        }
        if self.mode == Mode::Off {
            return Ok(());
        }
        if self.host.trim().is_empty() {
            return Err("sysproxy: host is required".to_string());
        }
        if self.port == 0 {
            return Err("sysproxy: invalid port 0".to_string());
        }
        if self.pac_port != 0 && self.pac_port == self.port {
            return Err("sysproxy: pac_port must differ from the proxy port".to_string());
        }
        validate_rules(&self.proxy).map_err(|e| format!("sysproxy: [proxy] {e}"))?;
        validate_rules(&self.direct).map_err(|e| format!("sysproxy: [direct] {e}"))?;
        if self.mode == Mode::Include && normalize_domains(&self.proxy).is_empty() {
            return Err("sysproxy: include mode requires at least one [proxy] rule".to_string());
        }
        Ok(())
    }

    /// Render the stable INI wire format (SYSPROXY-CONFIG).
    pub fn ini(&self) -> String {
        let mut b = String::new();
        b.push_str("[settings]\n");
        let _ = writeln!(b, "mode = {}", self.mode.as_str());
        let _ = writeln!(b, "host = {}", self.host);
        let _ = writeln!(b, "port = {}", self.port);
        let _ = writeln!(b, "service = {}", self.service);
        let _ = writeln!(b, "pac_port = {}", self.pac_port);
        let _ = writeln!(
            b,
            "bypass_plain_hostnames = {}",
            self.bypass_plain_hostnames
        );
        if !self.proxy.is_empty() {
            b.push_str("\n[proxy]\n");
            for e in &self.proxy {
                let e = e.trim();
                if !e.is_empty() {
                    b.push_str(e);
                    b.push('\n');
                }
            }
        }
        if !self.direct.is_empty() {
            b.push_str("\n[direct]\n");
            for e in &self.direct {
                let e = e.trim();
                if !e.is_empty() {
                    b.push_str(e);
                    b.push('\n');
                }
            }
        }
        b
    }

    pub fn apply_import(&self, imported: &Config, full: bool) -> Config {
        if full {
            imported.clone()
        } else {
            let mut out = self.clone();
            out.proxy = imported.proxy.clone();
            out
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDecoded {
    pub cfg: Config,
    pub full: bool,
}

pub fn decode_import(data: &[u8]) -> Result<ImportDecoded, String> {
    let text = std::str::from_utf8(data)
        .map_err(|e| format!("sysproxy: import is not valid UTF-8: {e}"))?;
    if looks_like_ini(data) {
        return Ok(ImportDecoded {
            cfg: parse_ini(data)?,
            full: true,
        });
    }
    if yaml_has_mode(text) {
        let cfg = parse_config_yaml(data)?;
        return Ok(ImportDecoded { cfg, full: true });
    }
    let yaml_result = parse_config_yaml(data);
    let domains = parse_domain_list(data);
    if domains.is_empty() {
        if let Err(yerr) = yaml_result {
            return Err(format!(
                "sysproxy: not a valid YAML config ({yerr}) and no domains found as a plain list"
            ));
        }
        return Err("sysproxy: empty import".to_string());
    }
    Ok(ImportDecoded {
        cfg: Config {
            proxy: domains,
            ..Config::default()
        },
        full: false,
    })
}

fn yaml_has_mode(text: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim();
        l.starts_with("mode:") && !l[5..].trim().is_empty() && !l[5..].trim().starts_with('#')
    })
}

fn looks_like_ini(data: &[u8]) -> bool {
    let text = String::from_utf8_lossy(data);
    for raw in text.lines() {
        let line = strip_ini_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        return line.starts_with('[') && line.ends_with(']');
    }
    false
}

fn strip_ini_comment(line: &str) -> &str {
    match line.find(['#', ';']) {
        Some(i) => &line[..i],
        None => line,
    }
}

pub fn parse_ini(data: &[u8]) -> Result<Config, String> {
    let text =
        std::str::from_utf8(data).map_err(|e| format!("sysproxy: ini: invalid UTF-8: {e}"))?;
    let mut cfg = Config {
        mode: Mode::Off,
        host: String::new(),
        port: 0,
        service: String::new(),
        pac_port: 0,
        bypass_plain_hostnames: true,
        proxy: Vec::new(),
        direct: Vec::new(),
    };
    let mut have_mode = false;
    let mut have_bypass = false;
    let mut section = String::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_ini_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                return Err(ini_line_error(line_no, raw, "malformed section header"));
            }
            let name = line[1..line.len() - 1].trim().to_ascii_lowercase();
            if !matches!(name.as_str(), "settings" | "proxy" | "direct") {
                return Err(ini_line_error(
                    line_no,
                    raw,
                    &format!("unknown section {name:?}"),
                ));
            }
            section = name;
            continue;
        }
        match section.as_str() {
            "" => return Err(ini_line_error(line_no, raw, "entry outside any [section]")),
            "settings" => {
                let (key, val) = line
                    .split_once('=')
                    .ok_or_else(|| ini_line_error(line_no, raw, "expected key = value"))?;
                let key = key.trim().to_ascii_lowercase();
                let val = val.trim();
                match key.as_str() {
                    "mode" => {
                        cfg.mode = Mode::parse(&val.to_ascii_lowercase()).ok_or_else(|| {
                            ini_line_error(
                                line_no,
                                raw,
                                &format!("invalid mode {val:?} (want off, exclude or include)"),
                            )
                        })?;
                        have_mode = true;
                    }
                    "host" => cfg.host = val.to_string(),
                    "port" => {
                        cfg.port = val.parse::<u16>().map_err(|_| {
                            ini_line_error(line_no, raw, &format!("invalid port {val}"))
                        })?;
                    }
                    "service" => cfg.service = val.to_string(),
                    "pac_port" => {
                        cfg.pac_port = val.parse::<u16>().map_err(|_| {
                            ini_line_error(line_no, raw, &format!("invalid pac_port {val}"))
                        })?;
                    }
                    "bypass_plain_hostnames" => {
                        cfg.bypass_plain_hostnames = parse_go_bool(val).ok_or_else(|| {
                            ini_line_error(
                                line_no,
                                raw,
                                &format!("invalid bypass_plain_hostnames {val}"),
                            )
                        })?;
                        have_bypass = true;
                    }
                    _ => {
                        return Err(ini_line_error(
                            line_no,
                            raw,
                            &format!("unknown key {key:?} in [settings]"),
                        ));
                    }
                }
            }
            "proxy" | "direct" => {
                validate_rule_entry_syntax(line).map_err(|e| ini_line_error(line_no, raw, &e))?;
                if section == "proxy" {
                    cfg.proxy.push(line.to_string());
                } else {
                    cfg.direct.push(line.to_string());
                }
            }
            _ => unreachable!(),
        }
    }
    if !have_mode {
        return Err("sysproxy: ini: missing \"mode\" in [settings]".to_string());
    }
    if !have_bypass {
        cfg.bypass_plain_hostnames = true;
    }
    Ok(cfg)
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn ini_line_error(line_no: usize, raw: &str, msg: &str) -> String {
    format!("sysproxy: ini: line {line_no}: {msg}: {:?}", raw.trim())
}

fn validate_rule_entry_syntax(entry: &str) -> Result<(), String> {
    if !entry.contains('/') {
        return Ok(());
    }
    parse_ipv4_cidr(entry)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn normalize_domains(rules: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for d in rules {
        let d = d.trim().to_ascii_lowercase();
        if d.is_empty() || !seen.insert(d.clone()) {
            continue;
        }
        out.push(d);
    }
    out
}

pub fn validate_rules(rules: &[String]) -> Result<(), String> {
    for raw in rules {
        let e = raw.trim();
        if e.is_empty() || !e.contains('/') {
            continue;
        }
        parse_ipv4_cidr(&e.to_ascii_lowercase()).map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Cidr {
    pub network: Ipv4Addr,
    pub prefix: u8,
}

impl Ipv4Cidr {
    pub fn mask(&self) -> Ipv4Addr {
        let bits = if self.prefix == 0 {
            0u32
        } else {
            u32::MAX << (32 - self.prefix as u32)
        };
        Ipv4Addr::from(bits)
    }

    pub fn contains(&self, addr: Ipv4Addr) -> bool {
        let mask = u32::from(self.mask());
        (u32::from(addr) & mask) == (u32::from(self.network) & mask)
    }
}

pub fn parse_ipv4_cidr(input: &str) -> Result<Ipv4Cidr, &'static str> {
    let (ip_s, prefix_s) = input.split_once('/').ok_or("invalid CIDR")?;
    if ip_s.contains(':') || prefix_s.contains(':') {
        return Err("unsupported (non-IPv4) CIDR");
    }
    let addr: Ipv4Addr = ip_s.parse().map_err(|_| "invalid CIDR")?;
    if prefix_s.is_empty() || prefix_s.len() > 2 || !prefix_s.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid CIDR");
    }
    let prefix: u8 = prefix_s.parse().map_err(|_| "invalid CIDR")?;
    if prefix > 32 {
        return Err("invalid CIDR");
    }
    let bits = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix as u32)
    };
    let network = Ipv4Addr::from(u32::from(addr) & bits);
    Ok(Ipv4Cidr { network, prefix })
}

pub fn parse_domain_list(data: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(data);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let line = match raw.find('#') {
            Some(i) => &raw[..i],
            None => raw,
        };
        let cleaned: String = line
            .chars()
            .filter(|c| !matches!(c, ' ' | '\t' | '\r'))
            .collect::<String>()
            .to_ascii_lowercase();
        if cleaned.is_empty() || !seen.insert(cleaned.clone()) {
            continue;
        }
        out.push(cleaned);
    }
    out
}

#[derive(Deserialize)]
struct YamlConfig {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    pac_port: Option<u16>,
    #[serde(default)]
    bypass_plain_hostnames: Option<bool>,
    #[serde(default)]
    proxy: Option<Vec<String>>,
    #[serde(default)]
    direct: Option<Vec<String>>,
    #[serde(default)]
    domains: Option<Vec<String>>,
    #[serde(default)]
    ru_domains: Option<Vec<String>>,
}

pub fn parse_config_yaml(data: &[u8]) -> Result<Config, String> {
    let y: YamlConfig = serde_yaml::from_slice(data).map_err(|e| e.to_string())?;
    let mode = match y.mode.as_deref() {
        Some(s) => Mode::parse(&s.to_ascii_lowercase())
            .ok_or_else(|| format!("sysproxy: invalid mode {s:?}"))?,
        None => Mode::Off,
    };
    let proxy = match y.proxy {
        Some(v) if !v.is_empty() => v,
        _ => y.domains.unwrap_or_default(),
    };
    let direct = match y.direct {
        Some(v) if !v.is_empty() => v,
        _ => y.ru_domains.unwrap_or_default(),
    };
    Ok(Config {
        mode,
        host: y.host.unwrap_or_default(),
        port: y.port.unwrap_or(0),
        service: y.service.unwrap_or_default(),
        pac_port: y.pac_port.unwrap_or(0),
        bypass_plain_hostnames: y.bypass_plain_hostnames.unwrap_or(false),
        proxy,
        direct,
    })
}
