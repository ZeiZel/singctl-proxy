use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const DEFAULT_CLASH_API: &str = "127.0.0.1:9090";
pub const DEFAULT_URLTEST_URL: &str = "https://www.gstatic.com/generate_204";
pub const DEFAULT_URLTEST_INTERVAL: &str = "3m";
pub const DEFAULT_URLTEST_TOLERANCE: i32 = 50;

/// Wire format of SETTINGS-GET / SETTINGS-SET. Field names deliberately match
/// v1.17.0's Go notify.Settings (capitalized Go field names, except
/// VPNFailClosed which carries an explicit json tag).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(rename = "SocksPort", default)]
    pub socks_port: i32,
    #[serde(rename = "ClashEnabled", default)]
    pub clash_enabled: bool,
    #[serde(rename = "ClashAddr", default)]
    pub clash_addr: String,
    #[serde(rename = "URLTestURL", default)]
    pub urltest_url: String,
    #[serde(rename = "URLTestInterval", default)]
    pub urltest_interval: String,
    #[serde(rename = "URLTestTolerance", default)]
    pub urltest_tolerance: i32,
    #[serde(rename = "SaveProfile", default)]
    pub save_profile: bool,
    #[serde(rename = "AutostartMode", default)]
    pub autostart_mode: String,
    #[serde(
        rename = "VPNFailClosed",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub vpn_fail_closed: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            socks_port: 0,
            clash_enabled: false,
            clash_addr: String::new(),
            urltest_url: String::new(),
            urltest_interval: String::new(),
            urltest_tolerance: 0,
            save_profile: false,
            autostart_mode: String::new(),
            vpn_fail_closed: None,
            extra: Map::new(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if self.socks_port != 0 && !(1..=65534).contains(&self.socks_port) {
            return Err(format!(
                "--port must be in range 1..65534, got {}",
                self.socks_port
            ));
        }
        if self.clash_enabled {
            let addr = self.clash_addr.trim();
            if addr.is_empty() {
                return Err("Clash API is enabled but clash address is empty".into());
            }
            validate_host_port(addr)
                .map_err(|e| format!("invalid Clash API address {:?}: {}", addr, e))?;
        }
        if !self.urltest_interval.trim().is_empty() {
            parse_go_duration(&self.urltest_interval).map_err(|e| {
                format!(
                    "invalid urltest interval {:?}: {}",
                    self.urltest_interval, e
                )
            })?;
        }
        if self.urltest_tolerance < 0 {
            return Err(format!(
                "urltest tolerance must not be negative, got {}",
                self.urltest_tolerance
            ));
        }
        match self.autostart_mode.as_str() {
            "" | "off" | "proxy" | "vpn" => {}
            other => {
                return Err(format!(
                    "unknown autostart mode {:?} (want off, proxy, or vpn)",
                    other
                ));
            }
        }
        if self.vpn_fail_closed == Some(true) && !cfg!(target_os = "macos") {
            return Err("VPN fail-closed protection is supported only on macOS".into());
        }
        Ok(())
    }
}

pub fn validate_host_port(addr: &str) -> Result<(String, u16), String> {
    let addr = addr.trim();
    if addr.is_empty() {
        return Err("missing host:port".into());
    }
    // Rust std SocketAddr parsing handles IPv4 and bracketed IPv6. Hostnames
    // in the Clash API address are accepted too because Go's net.Listen does
    // (resolve at bind time). Split off the port and check its range.
    let (host, port_s) = if let Some(rest) = addr.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| "missing closing bracket in IPv6 address".to_string())?;
        let host = &rest[..end];
        let port_s = rest[end + 1..]
            .strip_prefix(':')
            .ok_or_else(|| "missing port".to_string())?;
        (host.to_string(), port_s.to_string())
    } else {
        let idx = addr
            .rfind(':')
            .ok_or_else(|| "address must be host:port".to_string())?;
        (addr[..idx].to_string(), addr[idx + 1..].to_string())
    };
    if host.is_empty() {
        return Err("missing host".into());
    }
    let port: u16 = port_s
        .parse()
        .map_err(|_| format!("invalid port {:?}", port_s))?;
    if port == 0 {
        return Err("port must not be 0".into());
    }
    Ok((host, port))
}

/// Parse a Go time.Duration string (used by urltest-interval). Supports the
/// units ns, us/µs, ms, s, m, h and combinations such as "1m30s".
pub fn parse_go_duration(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if s == "0" {
        return Ok(std::time::Duration::ZERO);
    }
    let mut rest = s;
    let mut neg = false;
    if let Some(r) = rest.strip_prefix('-') {
        neg = true;
        rest = r;
    } else if let Some(r) = rest.strip_prefix('+') {
        rest = r;
    }
    if rest.is_empty() {
        return Err("missing duration value".into());
    }
    let mut total_ns: f64 = 0.0;
    let mut any = false;
    while !rest.is_empty() {
        let num_len = rest
            .bytes()
            .position(|b| !(b.is_ascii_digit() || b == b'.'))
            .unwrap_or(rest.len());
        if num_len == 0 {
            return Err(format!("invalid duration {:?}", s));
        }
        let num_str = &rest[..num_len];
        let num: f64 = num_str
            .parse()
            .map_err(|_| format!("invalid duration number {:?}", num_str))?;
        rest = &rest[num_len..];
        let unit_len = rest
            .bytes()
            .position(|b| b.is_ascii_digit() || b == b'.')
            .unwrap_or(rest.len());
        let unit = &rest[..unit_len];
        rest = &rest[unit_len..];
        let mult: f64 = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" => 1_000_000_000.0,
            "m" => 60.0 * 1_000_000_000.0,
            "h" => 3600.0 * 1_000_000_000.0,
            "" => return Err(format!("missing unit in duration {:?}", s)),
            _ => return Err(format!("unknown unit {:?} in duration", unit)),
        };
        total_ns += num * mult;
        any = true;
    }
    if !any || !total_ns.is_finite() || total_ns < 0.0 {
        return Err(format!("invalid duration {:?}", s));
    }
    let _ = neg;
    Ok(std::time::Duration::from_nanos(total_ns as u64))
}
