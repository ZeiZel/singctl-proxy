use crate::osrun::CommandRunner;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ProxyState {
    #[serde(default)]
    pub auto_proxy_enabled: bool,
    #[serde(default)]
    pub auto_proxy_url: String,
    #[serde(default)]
    pub web_proxy_enabled: bool,
    #[serde(default)]
    pub secure_web_proxy_enabled: bool,
    #[serde(default)]
    pub bypass_domains: Vec<String>,
}

pub trait SystemProxyBackend: Send + Sync {
    fn platform(&self) -> &'static str;
    fn status(&self, service: &str) -> Result<ProxyState, String>;
    fn set_proxy_state(&self, service: &str, state: &ProxyState) -> Result<(), String>;
    fn services(&self) -> Result<Vec<String>, String>;
}

/// Explicit fail-closed backend for platforms without a supported native
/// system-proxy implementation.
pub struct UnsupportedBackend {
    reason: String,
}

impl UnsupportedBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl SystemProxyBackend for UnsupportedBackend {
    fn platform(&self) -> &'static str {
        "unsupported"
    }
    fn status(&self, _service: &str) -> Result<ProxyState, String> {
        Err(format!("sysproxy: {0}", self.reason))
    }
    fn set_proxy_state(&self, _service: &str, _state: &ProxyState) -> Result<(), String> {
        Err(format!("sysproxy: {0}", self.reason))
    }
    fn services(&self) -> Result<Vec<String>, String> {
        Err(format!("sysproxy: {0}", self.reason))
    }
}

fn run_checked(runner: &dyn CommandRunner, program: &str, args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = runner.run(program, &args, None)?;
    if !out.success() {
        let detail = out.stderr.trim();
        return Err(format!(
            "{program} {}: exit {}: {}",
            args.join(" "),
            out.status,
            detail
        ));
    }
    Ok(out.stdout)
}

/// macOS `networksetup` backend. Only the proxy fields are read/written;
/// DNS/routes are never applied wholesale through a service refresh.
pub struct NetworksetupBackend {
    runner: Arc<dyn CommandRunner>,
}

impl NetworksetupBackend {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        run_checked(self.runner.as_ref(), "networksetup", args)
    }
}

fn status_field(out: &str, key: &str) -> String {
    for line in out.lines() {
        if let Some((name, val)) = line.split_once(':')
            && name.trim() == key
        {
            return val.trim().to_string();
        }
    }
    String::new()
}

pub fn parse_bypass_domains(out: &str) -> Vec<String> {
    let mut domains = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.eq_ignore_ascii_case("Empty")
            || line.to_ascii_lowercase().contains("aren't any")
        {
            continue;
        }
        domains.push(line.to_string());
    }
    domains
}

impl SystemProxyBackend for NetworksetupBackend {
    fn platform(&self) -> &'static str {
        "macos"
    }

    fn set_proxy_state(&self, service: &str, state: &ProxyState) -> Result<(), String> {
        if service.contains('\0') {
            return Err("sysproxy: invalid service name".to_string());
        }
        if state.auto_proxy_enabled && state.auto_proxy_url.is_empty() {
            return Err(
                "sysproxy: refusing to enable automatic proxy with an empty PAC URL".to_string(),
            );
        }
        // Write the PAC URL before enabling it so a transient failure never
        // leaves the old URL enabled under a new toggle.
        if !state.auto_proxy_url.is_empty() {
            self.run(&["-setautoproxyurl", service, &state.auto_proxy_url])?;
        }
        self.run(&[
            "-setautoproxystate",
            service,
            if state.auto_proxy_enabled {
                "on"
            } else {
                "off"
            },
        ])?;
        self.run(&[
            "-setwebproxystate",
            service,
            if state.web_proxy_enabled { "on" } else { "off" },
        ])?;
        self.run(&[
            "-setsecurewebproxystate",
            service,
            if state.secure_web_proxy_enabled {
                "on"
            } else {
                "off"
            },
        ])?;
        let mut args: Vec<String> = vec!["-setproxybypassdomains".to_string(), service.to_string()];
        if state.bypass_domains.is_empty() {
            args.push("Empty".to_string());
        } else {
            args.extend(state.bypass_domains.iter().cloned());
        }
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        self.run(&arg_refs)?;
        Ok(())
    }

    fn status(&self, service: &str) -> Result<ProxyState, String> {
        let web = self.run(&["-getwebproxy", service])?;
        let secure = self.run(&["-getsecurewebproxy", service])?;
        let auto = self.run(&["-getautoproxyurl", service])?;
        let bypass = self.run(&["-getproxybypassdomains", service])?;
        let mut url = status_field(&auto, "URL");
        if url == "(null)" {
            url.clear();
        }
        Ok(ProxyState {
            auto_proxy_enabled: status_field(&auto, "Enabled").eq_ignore_ascii_case("Yes"),
            auto_proxy_url: url,
            web_proxy_enabled: status_field(&web, "Enabled").eq_ignore_ascii_case("Yes"),
            secure_web_proxy_enabled: status_field(&secure, "Enabled").eq_ignore_ascii_case("Yes"),
            bypass_domains: parse_bypass_domains(&bypass),
        })
    }

    fn services(&self) -> Result<Vec<String>, String> {
        let out = self.run(&["-listallnetworkservices"])?;
        let mut services = Vec::new();
        for (i, line) in out.lines().enumerate() {
            if i == 0 {
                continue; // explanatory header
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            services.push(line.trim_start_matches('*').to_string());
        }
        Ok(services)
    }
}

/// Linux GNOME/GTK desktop proxy backend via gsettings. It never claims
/// success without reading back the exact state it wrote.
pub struct GnomeBackend {
    runner: Arc<dyn CommandRunner>,
}

impl GnomeBackend {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    fn gget(&self, schema: &str, key: &str) -> Result<String, String> {
        let out = run_checked(self.runner.as_ref(), "gsettings", &["get", schema, key])?;
        Ok(out.trim().to_string())
    }

    fn gset(&self, schema: &str, key: &str, value: &str) -> Result<(), String> {
        let _ = run_checked(
            self.runner.as_ref(),
            "gsettings",
            &["set", schema, key, value],
        )?;
        Ok(())
    }

    fn current_mode(&self) -> Result<String, String> {
        let raw = self.gget("org.gnome.system.proxy", "mode")?;
        parse_gvariant_string(&raw)
            .ok_or_else(|| format!("sysproxy: unexpected gsettings proxy mode {raw:?}"))
    }
}

pub fn parse_gvariant_string(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('\'') => out.push('\''),
                    Some(other) => out.push(other),
                    None => return None,
                }
            } else {
                out.push(c);
            }
        }
        Some(out)
    } else if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        serde_json::from_str::<String>(s).ok()
    } else {
        None
    }
}

pub fn parse_gvariant_strv(raw: &str) -> Option<Vec<String>> {
    let s = raw.trim();
    if s == "[]" || s == "@as []" || s == "@as []" {
        return Some(Vec::new());
    }
    let start = s.find('[')?;
    let end = s.rfind(']')?;
    if end <= start {
        return None;
    }
    let inner = &s[start + 1..end];
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() || c == ',' {
            continue;
        }
        if c != '\'' && c != '"' {
            return None;
        }
        let quote = c;
        let mut val = String::new();
        loop {
            match chars.next() {
                Some('\\') => match chars.next() {
                    Some('n') => val.push('\n'),
                    Some('t') => val.push('\t'),
                    Some('\\') => val.push('\\'),
                    Some('\'') => val.push('\''),
                    Some('"') => val.push('"'),
                    Some(other) => val.push(other),
                    None => return None,
                },
                Some(ch) if ch == quote => break,
                Some(ch) => val.push(ch),
                None => return None,
            }
        }
        out.push(val);
    }
    Some(out)
}

fn gvariant_quote_string(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn gvariant_strv(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| gvariant_quote_string(s)).collect();
    format!("[{}]", inner.join(", "))
}

impl SystemProxyBackend for GnomeBackend {
    fn platform(&self) -> &'static str {
        "linux-gnome"
    }

    fn set_proxy_state(&self, _service: &str, state: &ProxyState) -> Result<(), String> {
        if state.secure_web_proxy_enabled {
            return Err(
                "sysproxy: GNOME org.gnome.system.proxy has no independent HTTPS enable toggle; refusing to report secure proxy state as restored"
                    .to_string(),
            );
        }
        if state.auto_proxy_enabled && state.auto_proxy_url.is_empty() {
            return Err(
                "sysproxy: refusing to enable automatic proxy with an empty PAC URL".to_string(),
            );
        }
        let manual = state.web_proxy_enabled;
        let desired_mode = if state.auto_proxy_enabled {
            "auto"
        } else if manual {
            "manual"
        } else {
            "none"
        };
        let url_value = gvariant_quote_string(&state.auto_proxy_url);
        let bypass_value = gvariant_strv(&state.bypass_domains);
        let bool_str = |b: bool| if b { "true" } else { "false" };

        if state.auto_proxy_enabled {
            self.gset("org.gnome.system.proxy", "autoconfig-url", &url_value)?;
            self.gset("org.gnome.system.proxy", "ignore-hosts", &bypass_value)?;
            self.gset(
                "org.gnome.system.proxy.http",
                "enabled",
                bool_str(state.web_proxy_enabled),
            )?;
            self.gset(
                "org.gnome.system.proxy",
                "mode",
                &gvariant_quote_string("auto"),
            )?;
        } else {
            // Disabling first prevents clients from using a URL that is about
            // to be cleared.
            self.gset(
                "org.gnome.system.proxy",
                "mode",
                &gvariant_quote_string(desired_mode),
            )?;
            self.gset(
                "org.gnome.system.proxy.http",
                "enabled",
                bool_str(state.web_proxy_enabled),
            )?;
            self.gset("org.gnome.system.proxy", "ignore-hosts", &bypass_value)?;
            self.gset("org.gnome.system.proxy", "autoconfig-url", &url_value)?;
        }

        let observed = self.status("default")?;
        let expected = ProxyState {
            auto_proxy_enabled: state.auto_proxy_enabled,
            auto_proxy_url: state.auto_proxy_url.clone(),
            web_proxy_enabled: state.web_proxy_enabled,
            secure_web_proxy_enabled: false,
            bypass_domains: state.bypass_domains.clone(),
        };
        if observed != expected {
            return Err(format!(
                "sysproxy: gsettings readback mismatch: wrote {expected:?}, observed {observed:?}"
            ));
        }
        Ok(())
    }

    fn status(&self, _service: &str) -> Result<ProxyState, String> {
        let mode = self.current_mode()?;
        let mode = match mode.as_str() {
            "none" | "auto" | "manual" => mode,
            other => {
                return Err(format!(
                    "sysproxy: unsupported GNOME proxy mode {other:?} (want none, auto or manual)"
                ));
            }
        };
        let url_raw = self.gget("org.gnome.system.proxy", "autoconfig-url")?;
        let url = parse_gvariant_string(&url_raw).unwrap_or_default();
        let bypass_raw = self.gget("org.gnome.system.proxy", "ignore-hosts")?;
        let bypass = parse_gvariant_strv(&bypass_raw)
            .ok_or_else(|| format!("sysproxy: unexpected gsettings ignore-hosts {bypass_raw:?}"))?;
        let http_raw = self.gget("org.gnome.system.proxy.http", "enabled")?;
        let http_enabled = match http_raw.as_str() {
            "true" => true,
            "false" => false,
            other => {
                return Err(format!(
                    "sysproxy: unexpected gsettings http enabled value {other:?}"
                ));
            }
        };
        Ok(ProxyState {
            auto_proxy_enabled: mode == "auto",
            auto_proxy_url: url,
            web_proxy_enabled: mode == "manual" && http_enabled,
            secure_web_proxy_enabled: false,
            bypass_domains: bypass,
        })
    }

    fn services(&self) -> Result<Vec<String>, String> {
        // GNOME has one global desktop proxy configuration.
        Ok(vec!["default".to_string()])
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PortHolder {
    pub pid: i32,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyAgentInfo {
    pub present: bool,
    pub owned: bool,
    pub path: String,
}

pub trait PortDiagnostics: Send + Sync {
    fn holder_of(&self, port: u16) -> Result<Option<PortHolder>, String>;
    fn legacy_pac_agent(&self) -> Result<LegacyAgentInfo, String>;
    fn remove_legacy_pac_agent(&self) -> Result<(), String>;
}

pub struct UnsupportedPortDiagnostics {
    reason: String,
}

impl UnsupportedPortDiagnostics {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl PortDiagnostics for UnsupportedPortDiagnostics {
    fn holder_of(&self, _port: u16) -> Result<Option<PortHolder>, String> {
        Err(format!("sysproxy: {}", self.reason))
    }
    fn legacy_pac_agent(&self) -> Result<LegacyAgentInfo, String> {
        Err(format!("sysproxy: {}", self.reason))
    }
    fn remove_legacy_pac_agent(&self) -> Result<(), String> {
        Err(format!("sysproxy: {}", self.reason))
    }
}

pub const LEGACY_PAC_AGENT_LABEL: &str = "com.singctl.pacserver";

pub fn is_legacy_pac_agent_plist(data: &[u8]) -> bool {
    let s = String::from_utf8_lossy(data);
    s.contains("http.server") && s.contains(".config/singctl")
}

pub struct MacPortDiagnostics {
    runner: Arc<dyn CommandRunner>,
    home: PathBuf,
}

impl MacPortDiagnostics {
    pub fn new(runner: Arc<dyn CommandRunner>, home: impl Into<PathBuf>) -> Self {
        Self {
            runner,
            home: home.into(),
        }
    }

    fn plist_path(&self) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LEGACY_PAC_AGENT_LABEL}.plist"))
    }
}

impl PortDiagnostics for MacPortDiagnostics {
    fn holder_of(&self, port: u16) -> Result<Option<PortHolder>, String> {
        let spec = format!("-iTCP:{port}");
        let args = vec![
            "-nP".to_string(),
            spec,
            "-sTCP:LISTEN".to_string(),
            "-t".to_string(),
        ];
        let out = self.runner.run("lsof", &args, None)?;
        let text = out.stdout.trim().to_string();
        if !out.success() && text.is_empty() {
            return Ok(None);
        }
        let Some(first) = text.split_whitespace().next() else {
            return Ok(None);
        };
        let pid: i32 = first
            .parse()
            .map_err(|_| format!("sysproxy: lsof returned unexpected pid {first:?}"))?;
        let ps_args = vec![
            "-o".to_string(),
            "comm=".to_string(),
            "-p".to_string(),
            pid.to_string(),
        ];
        let path = match self.runner.run("ps", &ps_args, None) {
            Ok(o) if o.success() && !o.stdout.trim().is_empty() => o.stdout.trim().to_string(),
            _ => "(unknown)".to_string(),
        };
        Ok(Some(PortHolder { pid, path }))
    }

    fn legacy_pac_agent(&self) -> Result<LegacyAgentInfo, String> {
        let path = self.plist_path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "sysproxy: legacy PAC agent path {} is a symlink — refusing to inspect",
                        path.display()
                    ));
                }
                let data = std::fs::read(&path)
                    .map_err(|e| format!("sysproxy: read {}: {e}", path.display()))?;
                Ok(LegacyAgentInfo {
                    present: true,
                    owned: is_legacy_pac_agent_plist(&data),
                    path: path.display().to_string(),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LegacyAgentInfo {
                present: false,
                owned: false,
                path: path.display().to_string(),
            }),
            Err(e) => Err(format!("sysproxy: stat {}: {e}", path.display())),
        }
    }

    fn remove_legacy_pac_agent(&self) -> Result<(), String> {
        let info = self.legacy_pac_agent()?;
        if !info.present {
            return Err("sysproxy: reclaim port: no legacy PAC LaunchAgent found".to_string());
        }
        if !info.owned {
            return Err(format!(
                "sysproxy: reclaim port: {} does not match singctl's own legacy PAC agent shape — refusing to touch a LaunchAgent that isn't verifiably ours",
                info.path
            ));
        }
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}/{LEGACY_PAC_AGENT_LABEL}");
        let args = vec!["bootout".to_string(), domain];
        let _ = self.runner.run("launchctl", &args, None);
        let path = Path::new(&info.path);
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "sysproxy: reclaim port: remove {}: {e}",
                path.display()
            )),
        }
    }
}
