//! Wire types shared with the 1.17 control socket and the update command.
//!
//! Field names mirror the Go JSON contracts exactly. Most control replies use
//! `omitempty`, so every optional field has a permissive default.

use serde::{Deserialize, Serialize};

fn null_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub cisco_active: bool,
    #[serde(default)]
    pub proxy_bypass: bool,
    #[serde(default)]
    pub phys_iface: String,
    #[serde(default)]
    pub netext_supported: bool,
    #[serde(default)]
    pub netext_available: bool,
    #[serde(default)]
    pub warning: String,
    #[serde(default)]
    pub protection_active: bool,
    #[serde(default)]
    pub vpn_fail_closed: bool,
}

impl DaemonStatus {
    pub fn is_running(&self) -> bool {
        self.pid > 0
    }

    pub fn is_routing(&self) -> bool {
        matches!(self.mode.as_str(), "proxy" | "vpn")
    }

    pub fn is_transitional(&self) -> bool {
        matches!(self.mode.as_str(), "stopping" | "protecting" | "vpn-lost")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Traffic {
    #[serde(default)]
    pub up: i64,
    #[serde(default)]
    pub down: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyMember {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub index: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub delay: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyGroup {
    #[serde(default)]
    pub available: bool,
    #[serde(default = "default_true")]
    pub auto: bool,
    #[serde(default)]
    pub selected: String,
    #[serde(default, deserialize_with = "null_vec")]
    pub members: Vec<ProxyMember>,
}

fn default_true() -> bool {
    true
}

fn default_autostart_mode() -> String {
    "off".into()
}

impl Default for ProxyGroup {
    fn default() -> Self {
        Self {
            available: false,
            auto: true,
            selected: String::new(),
            members: Vec::new(),
        }
    }
}

/// SETTINGS-GET/SET payload. Field names are PascalCase on the wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(rename = "SocksPort", default)]
    pub socks_port: u16,
    #[serde(rename = "ClashEnabled", default)]
    pub clash_enabled: bool,
    #[serde(rename = "ClashAddr", default)]
    pub clash_addr: String,
    #[serde(rename = "URLTestURL", default)]
    pub url_test_url: String,
    #[serde(rename = "URLTestInterval", default)]
    pub url_test_interval: String,
    #[serde(rename = "URLTestTolerance", default)]
    pub url_test_tolerance: u32,
    #[serde(rename = "SaveProfile", default)]
    pub save_profile: bool,
    #[serde(rename = "AutostartMode", default = "default_autostart_mode")]
    pub autostart_mode: String,
    #[serde(
        rename = "VPNFailClosed",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub vpn_fail_closed: Option<bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            socks_port: 1080,
            clash_enabled: false,
            clash_addr: String::new(),
            url_test_url: String::new(),
            url_test_interval: String::new(),
            url_test_tolerance: 0,
            save_profile: false,
            autostart_mode: "off".into(),
            vpn_fail_closed: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SysProxyStatus {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub saved_mode: String,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub pac_url: String,
    #[serde(default)]
    pub pac_server_up: bool,
    #[serde(default)]
    pub domain_count: u32,
}

impl Default for SysProxyStatus {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            saved_mode: String::new(),
            service: String::new(),
            pac_url: String::new(),
            pac_server_up: false,
            domain_count: 0,
        }
    }
}

impl SysProxyStatus {
    pub fn desired_mode(&self) -> &str {
        if self.saved_mode.is_empty() {
            &self.mode
        } else {
            &self.saved_mode
        }
    }

    pub fn is_deferred_activation(&self) -> bool {
        self.mode == "off" && self.desired_mode() != "off"
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SysProxySetRequest {
    pub mode: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcInfo {
    #[serde(rename = "PID", default)]
    pub pid: i32,
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "Ports", default)]
    pub ports: String,
    #[serde(rename = "Children", default)]
    pub children: i32,
}

impl ProcInfo {
    pub fn label(&self) -> String {
        if self.children > 0 {
            format!("{} (+{})", self.name, self.children)
        } else {
            self.name.clone()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Application {
    #[serde(default)]
    pub name: String,
    #[serde(rename = "bundleID", default)]
    pub bundle_id: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default, deserialize_with = "null_vec")]
    pub pids: Vec<i32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxiedApp {
    #[serde(rename = "bundleID", default)]
    pub bundle_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub running: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleLine {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub stream: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRow {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub network: String,
    #[serde(default)]
    pub rule: String,
    #[serde(default, deserialize_with = "null_vec")]
    pub chain: Vec<String>,
    #[serde(default)]
    pub upload: i64,
    #[serde(default)]
    pub download: i64,
    #[serde(default)]
    pub start: String,
}

impl ConnectionRow {
    pub fn destination(&self) -> String {
        if self.port.is_empty() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn app_or_process(&self) -> String {
        if !self.app.is_empty() {
            self.app.clone()
        } else if !self.process.is_empty() {
            self.process.clone()
        } else {
            "—".into()
        }
    }

    pub fn chain_text(&self) -> String {
        if self.chain.is_empty() {
            "—".into()
        } else {
            self.chain.join(" → ")
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionAppTotal {
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub upload: i64,
    #[serde(default)]
    pub download: i64,
    #[serde(default)]
    pub count: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionDestTotal {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub upload: i64,
    #[serde(default)]
    pub download: i64,
    #[serde(default)]
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionsPayload {
    #[serde(default = "default_connections_state")]
    pub state: String,
    #[serde(default, deserialize_with = "null_vec")]
    pub rows: Vec<ConnectionRow>,
    #[serde(default, deserialize_with = "null_vec")]
    pub apps: Vec<ConnectionAppTotal>,
    #[serde(default, deserialize_with = "null_vec")]
    pub dests: Vec<ConnectionDestTotal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn default_connections_state() -> String {
    "no_mode".into()
}

impl Default for ConnectionsPayload {
    fn default() -> Self {
        Self {
            state: "no_mode".into(),
            rows: Vec::new(),
            apps: Vec::new(),
            dests: Vec::new(),
            detail: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallRule {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
}

impl FirewallRule {
    pub fn match_kind(&self) -> &'static str {
        if self.domain.as_deref().is_some_and(|v| !v.is_empty()) {
            "domain"
        } else if self.cidr.as_deref().is_some_and(|v| !v.is_empty()) {
            "cidr"
        } else if self.process.as_deref().is_some_and(|v| !v.is_empty()) {
            "process"
        } else {
            ""
        }
    }

    pub fn match_value(&self) -> &str {
        self.domain
            .as_deref()
            .filter(|v| !v.is_empty())
            .or_else(|| self.cidr.as_deref().filter(|v| !v.is_empty()))
            .or_else(|| self.process.as_deref().filter(|v| !v.is_empty()))
            .unwrap_or("—")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionMeta {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub update_interval: i64,
    #[serde(default)]
    pub upload: i64,
    #[serde(default)]
    pub download: i64,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub expire: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub added_at: String,
    #[serde(default)]
    pub last_update: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default, deserialize_with = "null_vec")]
    pub links: Vec<String>,
    #[serde(default)]
    pub meta: SubscriptionMeta,
}

impl Subscription {
    pub fn label(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        if let Some((_, rest)) = self.url.split_once("://") {
            return rest.split('/').next().unwrap_or(rest).to_string();
        }
        self.url.clone()
    }

    pub fn is_never_updated(&self) -> bool {
        self.last_update.is_empty() || self.last_update.starts_with("0001-01-01")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateCheck {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub current: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub stage: String,
    #[serde(default)]
    pub progress: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateActionReply {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub message: String,
    /// Internal-only: true only after this UI process captured the installed
    /// target before replacement, verified it after install and successfully
    /// spawned the new GUI. Never parsed from CLI JSON.
    #[serde(skip)]
    pub relaunch_started: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_status_decodes_with_defaults() {
        let s: DaemonStatus = serde_json::from_str(r#"{"pid":42,"mode":"vpn"}"#).unwrap();
        assert!(s.is_running());
        assert!(s.is_routing());
        assert!(!s.netext_supported);
    }

    #[test]
    fn proxy_group_accepts_null_members() {
        let g: ProxyGroup =
            serde_json::from_str(r#"{"available":false,"auto":true,"selected":"","members":null}"#)
                .unwrap();
        assert!(g.members.is_empty());
    }

    #[test]
    fn settings_use_pascal_case_and_keep_fail_closed_optional() {
        let s = Settings {
            socks_port: 1081,
            clash_enabled: true,
            clash_addr: "127.0.0.1:9090".into(),
            url_test_url: "https://example.test".into(),
            url_test_interval: "5m".into(),
            url_test_tolerance: 50,
            save_profile: true,
            autostart_mode: "proxy".into(),
            vpn_fail_closed: Some(true),
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["SocksPort"], 1081);
        assert_eq!(v["VPNFailClosed"], true);
        let older: Settings = serde_json::from_str(
            r#"{"SocksPort":1080,"ClashEnabled":false,"ClashAddr":"","URLTestURL":"","URLTestInterval":"","URLTestTolerance":0,"SaveProfile":false}"#,
        )
        .unwrap();
        assert_eq!(older.autostart_mode, "off");
        assert_eq!(older.vpn_fail_closed, None);
        assert!(
            serde_json::to_value(&older)
                .unwrap()
                .get("VPNFailClosed")
                .is_none()
        );
    }

    #[test]
    fn sysproxy_desired_mode_falls_back_to_mode() {
        let s: SysProxyStatus = serde_json::from_str(r#"{"mode":"include"}"#).unwrap();
        assert_eq!(s.desired_mode(), "include");
        assert!(!s.is_deferred_activation());
        let s: SysProxyStatus =
            serde_json::from_str(r#"{"mode":"off","saved_mode":"exclude"}"#).unwrap();
        assert_eq!(s.desired_mode(), "exclude");
        assert!(s.is_deferred_activation());
    }

    #[test]
    fn connections_null_lists_are_empty() {
        let p: ConnectionsPayload =
            serde_json::from_str(r#"{"state":"idle","rows":null,"apps":null,"dests":null}"#)
                .unwrap();
        assert!(p.rows.is_empty());
        assert!(p.apps.is_empty());
        assert!(p.dests.is_empty());
    }

    #[test]
    fn update_check_parses_contract_fields() {
        let u: UpdateCheck = serde_json::from_str(
            r#"{"status":"available","version":"1.19.0","current":"1.18.0","size":12345,"notes":"N","url":"https://github.com/x/y/releases/tag/v1.19.0","token":"abc123","message":""}"#,
        )
        .unwrap();
        assert_eq!(u.status, "available");
        assert_eq!(u.size, 12345);
        assert_eq!(u.token, "abc123");
    }
}
