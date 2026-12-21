use crate::osrun::CommandRunner;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

pub const OUR_TUN_IPV4: &str = "198.18.0.1";
pub const OUR_TUN_IPV6: &str = "fdfe:dcba:9876::1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOs {
    MacOs,
    Linux,
}

impl TargetOs {
    pub fn current() -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(TargetOs::MacOs)
        }
        #[cfg(target_os = "linux")]
        {
            Ok(TargetOs::Linux)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Err(
                "platform: native network integration is supported only on macOS and Linux; \
                 this build has no supported OS backend"
                    .to_string(),
            )
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TargetOs::MacOs => "macos",
            TargetOs::Linux => "linux",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct IfaceInfo {
    pub name: String,
    pub up: bool,
    pub point_to_point: bool,
    pub no_arp: bool,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteRow {
    pub gateway: String,
    pub iface: String,
    pub is_ip_gateway: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunnelInfo {
    pub name: String,
    pub has_ipv4: bool,
    pub no_arp: bool,
    pub owns_default: bool,
    pub is_ours: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkSnapshot {
    pub default_iface: String,
    pub physical_iface: String,
    pub interfaces: Vec<IfaceInfo>,
    pub tunnels: Vec<TunnelInfo>,
    pub cisco_active: bool,
    pub cisco_owns_default: bool,
}

impl NetworkSnapshot {
    pub fn owned_tun_names(&self) -> Vec<String> {
        self.interfaces
            .iter()
            .filter(|i| i.name.starts_with("utun"))
            .filter(|i| {
                contains_canonical(&i.ipv4, OUR_TUN_IPV4)
                    && contains_canonical(&i.ipv6, OUR_TUN_IPV6)
            })
            .map(|i| i.name.clone())
            .collect()
    }
}

pub fn canonical_ip(s: &str) -> String {
    let s = s.trim();
    let s = s.split('/').next().unwrap_or(s);
    let s = s.split('%').next().unwrap_or(s);
    match s.parse::<IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => s.to_string(),
    }
}

pub fn contains_canonical(addrs: &[String], want: &str) -> bool {
    let want = canonical_ip(want);
    addrs.iter().any(|a| canonical_ip(a) == want)
}

fn contains(ss: &[&str], want: &str) -> bool {
    ss.contains(&want)
}

pub fn is_tunnel_name(name: &str) -> bool {
    ["utun", "ppp", "ipsec", "tun"]
        .iter()
        .any(|p| name.starts_with(p))
}

pub fn is_numeric_utun_name(name: &str) -> bool {
    match name.strip_prefix("utun") {
        Some(rest) => !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

pub fn is_owned_cleanup_name(os: TargetOs, name: &str) -> bool {
    match os {
        TargetOs::MacOs => is_numeric_utun_name(name),
        TargetOs::Linux => {
            let rest = name
                .strip_prefix("tun")
                .or_else(|| name.strip_prefix("singctl"));
            match rest {
                Some(r) => !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()),
                None => false,
            }
        }
    }
}

pub fn is_our_tunnel_addr(ip: &str) -> bool {
    canonical_ip(ip) == OUR_TUN_IPV4
}

/// Parse `ifconfig` output (macOS format) into interface records.
pub fn parse_ifconfig(out: &str) -> Vec<IfaceInfo> {
    let mut ifaces: Vec<IfaceInfo> = Vec::new();
    let mut cur: Option<IfaceInfo> = None;
    for line in out.lines() {
        if !line.starts_with(char::is_whitespace) && line.contains(':') {
            if let Some(c) = cur.take() {
                ifaces.push(c);
            }
            let Some((name, rest)) = line.split_once(':') else {
                continue;
            };
            if name.contains(' ') || name.is_empty() {
                continue;
            }
            let rest = rest.trim();
            let flags_part = rest
                .strip_prefix("flags=")
                .and_then(|r| r.split_once('<'))
                .and_then(|(_, f)| f.split_once('>'))
                .map(|(f, _)| f)
                .unwrap_or("");
            let flags: Vec<&str> = flags_part.split(',').collect();
            cur = Some(IfaceInfo {
                name: name.to_string(),
                up: contains(&flags, "UP"),
                point_to_point: contains(&flags, "POINTOPOINT"),
                no_arp: contains(&flags, "NOARP"),
                ipv4: Vec::new(),
                ipv6: Vec::new(),
            });
            continue;
        }
        let Some(info) = cur.as_mut() else { continue };
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("inet ") {
            if let Some(addr) = rest.split_whitespace().next()
                && addr.parse::<Ipv4Addr>().is_ok()
            {
                info.ipv4.push(addr.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("inet6 ")
            && let Some(addr) = rest.split_whitespace().next()
        {
            let without_scope = addr.split('%').next().unwrap_or(addr);
            if let Ok(ip) = without_scope.parse::<IpAddr>()
                && ip.is_ipv6()
            {
                info.ipv6.push(ip.to_string());
            }
        }
    }
    if let Some(c) = cur.take() {
        ifaces.push(c);
    }
    ifaces
}

pub fn parse_route_get_default(out: &str) -> String {
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("interface:") {
            return rest.trim().to_string();
        }
    }
    String::new()
}

pub fn parse_netstat_defaults(out: &str) -> Vec<RouteRow> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[0] != "default" {
            continue;
        }
        let gw = f[1].to_string();
        let is_ip = gw.parse::<IpAddr>().is_ok();
        rows.push(RouteRow {
            gateway: gw,
            iface: f[3].to_string(),
            is_ip_gateway: is_ip,
        });
    }
    rows
}

fn netstat_effective_default(out: &str, fallback: &str) -> String {
    use std::collections::HashMap;
    let mut halves: HashMap<String, u8> = HashMap::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[2].contains('I') || !f[2].contains('U') {
            continue;
        }
        match f[0] {
            "0/1" | "0.0.0.0/1" => *halves.entry(f[3].to_string()).or_insert(0) |= 1,
            "128.0/1" | "128.0.0.1/1" | "128.0.0.0/1" => {
                *halves.entry(f[3].to_string()).or_insert(0) |= 2
            }
            _ => {}
        }
    }
    let mut complete: Vec<String> = halves
        .into_iter()
        .filter(|(_, bits)| *bits == 3)
        .map(|(name, _)| name)
        .collect();
    complete.sort();
    complete
        .into_iter()
        .next()
        .unwrap_or_else(|| fallback.to_string())
}

fn pick_physical(rows: &[RouteRow]) -> String {
    // Never pick a tunnel device as the physical egress: binding the proxy to
    // our own TUN would loop egress back into the tunnel. Fail closed (empty)
    // if only a tunnel has an IP-gateway default.
    for r in rows {
        if r.is_ip_gateway && !is_tunnel_name(&r.iface) {
            return r.iface.clone();
        }
    }
    String::new()
}

pub fn classify_tunnels(ifaces: &[IfaceInfo], default_iface: &str) -> Vec<TunnelInfo> {
    let mut out = Vec::new();
    for i in ifaces {
        if !is_tunnel_name(&i.name) {
            continue;
        }
        out.push(TunnelInfo {
            name: i.name.clone(),
            has_ipv4: !i.ipv4.is_empty(),
            no_arp: i.no_arp,
            owns_default: i.name == default_iface,
            is_ours: i.ipv4.iter().any(|ip| is_our_tunnel_addr(ip)),
        });
    }
    out
}

pub fn build_snapshot(
    ifaces: Vec<IfaceInfo>,
    default_iface: String,
    defaults: &[RouteRow],
) -> NetworkSnapshot {
    let tunnels = classify_tunnels(&ifaces, &default_iface);
    let mut cisco_active = false;
    let mut cisco_owns_default = false;
    for t in &tunnels {
        if t.is_ours {
            continue;
        }
        if t.has_ipv4 && (t.no_arp || t.owns_default) {
            cisco_active = true;
        }
        if t.owns_default {
            cisco_owns_default = true;
        }
    }
    NetworkSnapshot {
        default_iface,
        physical_iface: pick_physical(defaults),
        interfaces: ifaces,
        tunnels,
        cisco_active,
        cisco_owns_default,
    }
}

/// Candidate commands to destroy an unambiguously app-owned leaked TUN.
/// Never emits route deletes or firewall commands; foreign/shared-prefix
/// tunnels, partial address matches, and multiple matches yield no commands.
pub fn cleanup_commands(interfaces: &[IfaceInfo], os: TargetOs) -> Vec<Vec<String>> {
    let mut matches = Vec::new();
    let mut conflict = false;
    for i in interfaces {
        let v4 = contains_canonical(&i.ipv4, OUR_TUN_IPV4);
        let v6 = contains_canonical(&i.ipv6, OUR_TUN_IPV6);
        if !v4 && !v6 {
            continue;
        }
        if !is_owned_cleanup_name(os, &i.name) || v4 != v6 {
            conflict = true;
            continue;
        }
        matches.push(i.name.clone());
    }
    if conflict || matches.len() != 1 {
        return Vec::new();
    }
    let dev = &matches[0];
    match os {
        TargetOs::MacOs => vec![vec![
            "/sbin/ifconfig".to_string(),
            dev.clone(),
            "destroy".to_string(),
        ]],
        TargetOs::Linux => vec![vec![
            "ip".to_string(),
            "link".to_string(),
            "del".to_string(),
            "dev".to_string(),
            dev.clone(),
        ]],
    }
}

pub trait NetworkSnapshotSource: Send + Sync {
    fn snapshot(&self) -> Result<NetworkSnapshot, String>;
}

pub struct CommandNetworkSource {
    runner: Arc<dyn CommandRunner>,
    os: TargetOs,
}

impl CommandNetworkSource {
    pub fn new(runner: Arc<dyn CommandRunner>, os: TargetOs) -> Self {
        Self { runner, os }
    }
}

impl NetworkSnapshotSource for CommandNetworkSource {
    fn snapshot(&self) -> Result<NetworkSnapshot, String> {
        match self.os {
            TargetOs::MacOs => self.snapshot_macos(),
            TargetOs::Linux => self.snapshot_linux(),
        }
    }
}

impl CommandNetworkSource {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = self.runner.run(program, &args, None)?;
        if !out.success() {
            return Err(format!(
                "{program} {}: exit {}: {}",
                args.join(" "),
                out.status,
                out.stderr.trim()
            ));
        }
        Ok(out.stdout)
    }

    fn snapshot_macos(&self) -> Result<NetworkSnapshot, String> {
        let ifout = self.run("ifconfig", &[])?;
        let nsout = self.run("netstat", &["-rn", "-f", "inet"])?;
        let rt = self
            .runner
            .run(
                "route",
                &["-n".to_string(), "get".to_string(), "default".to_string()],
                None,
            )
            .ok()
            .and_then(|o| if o.success() { Some(o.stdout) } else { None })
            .unwrap_or_default();
        let ifaces = parse_ifconfig(&ifout);
        let defaults = parse_netstat_defaults(&nsout);
        let fallback = parse_route_get_default(&rt);
        let def = netstat_effective_default(&nsout, &fallback);
        Ok(build_snapshot(ifaces, def, &defaults))
    }

    fn snapshot_linux(&self) -> Result<NetworkSnapshot, String> {
        let addr = self.run("ip", &["-o", "addr", "show"])?;
        let route = self.run("ip", &["route", "show", "default"])?;
        let ifaces = parse_ip_addr(&addr);
        let defaults = parse_ip_route_defaults(&route);
        let def = defaults
            .first()
            .map(|r| r.iface.clone())
            .unwrap_or_default();
        Ok(build_snapshot(ifaces, def, &defaults))
    }
}

/// Parse `ip -o addr show` (Linux). Only addresses present are recorded.
pub fn parse_ip_addr(out: &str) -> Vec<IfaceInfo> {
    let mut order: Vec<String> = Vec::new();
    let mut by_name: std::collections::HashMap<String, IfaceInfo> =
        std::collections::HashMap::new();
    for line in out.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        // Format: "2: eth0    inet 192.168.1.2/24 ..." (index ends with ':')
        let Some(name) = fields.get(1) else { continue };
        let name = name.trim_end_matches(':').to_string();
        let family = fields.get(2).copied().unwrap_or("");
        let addr = fields.get(3).copied().unwrap_or("");
        if family != "inet" && family != "inet6" {
            continue;
        }
        let ip_part = addr.split('/').next().unwrap_or("");
        let Ok(ip) = ip_part.parse::<IpAddr>() else {
            continue;
        };
        let entry = by_name.entry(name.clone()).or_insert_with(|| {
            order.push(name.clone());
            IfaceInfo {
                name: name.clone(),
                up: true,
                ..IfaceInfo::default()
            }
        });
        if ip.is_ipv4() {
            entry.ipv4.push(ip.to_string());
        } else {
            entry.ipv6.push(ip.to_string());
        }
    }
    order
        .into_iter()
        .filter_map(|n| by_name.remove(&n))
        .collect()
}

/// Parse `ip route show default` into default route rows.
pub fn parse_ip_route_defaults(out: &str) -> Vec<RouteRow> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.first().copied() != Some("default") {
            continue;
        }
        let mut gateway = String::new();
        let mut iface = String::new();
        let mut i = 1;
        while i + 1 < f.len() {
            match f[i] {
                "via" => gateway = f[i + 1].to_string(),
                "dev" => iface = f[i + 1].to_string(),
                _ => {}
            }
            i += 1;
        }
        if iface.is_empty() {
            continue;
        }
        let is_ip = gateway.parse::<IpAddr>().is_ok();
        rows.push(RouteRow {
            gateway,
            iface,
            is_ip_gateway: is_ip,
        });
    }
    rows
}

/// Sorted fingerprint of network-relevant state; any change triggers the
/// caller's reset plan (connections, DNS cache, PAC URL re-creation, pools).
pub fn fingerprint(snapshot: &NetworkSnapshot) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    out.insert(format!("default={}", snapshot.default_iface));
    out.insert(format!("physical={}", snapshot.physical_iface));
    let mut addrs = Vec::new();
    for i in &snapshot.interfaces {
        let mut v = Vec::new();
        v.extend(i.ipv4.iter().cloned());
        v.extend(i.ipv6.iter().cloned());
        v.sort();
        addrs.push(format!("{}:{}:{}", i.name, i.up, v.join(",")));
    }
    addrs.sort();
    for a in addrs {
        out.insert(a);
    }
    out
}
