//! Pure, testable core for the optional Rust macOS Network Extension:
//! target matching, provider runtime state, typed provider IPC, SOCKS5 framing,
//! and the explicit activation/approval state machine. The Objective-C/Network
//! Extension adapter lives in `macos_native` (compiled only on macOS).

use crate::neetext::{EXTENSION_ID, ExtensionConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

pub const PROVIDER_PRINCIPAL_CLASS: &str = "SingctlTransparentProxyProvider";
pub const PROVIDER_IPC_VERSION: u32 = 1;
pub const MAX_IPC_BYTES: usize = 64 * 1024;

/// Validated bundle signing-identifier target set. Matching is exact against
/// `NEFlowMetaData.sourceAppSigningIdentifier` (Electron/Chromium helpers share
/// the parent signing identifier, so they are captured by the same target).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TargetSet {
    targets: BTreeSet<String>,
}

impl TargetSet {
    pub fn new<I, S>(targets: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = BTreeSet::new();
        for raw in targets {
            let t = raw.into();
            validate_bundle_id(&t)?;
            set.insert(t);
        }
        Ok(Self { targets: set })
    }

    pub fn contains(&self, signing_identifier: &str) -> bool {
        !signing_identifier.is_empty() && self.targets.contains(signing_identifier)
    }

    pub fn len(&self) -> usize {
        self.targets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn sorted(&self) -> Vec<String> {
        self.targets.iter().cloned().collect()
    }
}

pub fn validate_bundle_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("netext: empty bundle identifier in capture target list".to_string());
    }
    if id.len() > 255 {
        return Err(format!(
            "netext: bundle identifier exceeds 255 bytes ({} bytes)",
            id.len()
        ));
    }
    if id
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\0' | '/' | '\\'))
    {
        return Err(format!(
            "netext: invalid character in bundle identifier {id:?}"
        ));
    }
    Ok(())
}

/// Runtime state of the provider, independent of Objective-C. The native
/// provider calls `observe_flow` for every delivered flow so the captured and
/// declined counters reflect real decisions, never optimistic estimates.
#[derive(Clone, Debug)]
pub struct ProviderRuntime {
    pub config: ExtensionConfig,
    pub target_set: TargetSet,
    pub generation: u64,
    pub active: bool,
    pub captured_flows: u64,
    pub declined_flows: u64,
    pub config_path: Option<String>,
    pub last_error: Option<String>,
}

impl ProviderRuntime {
    pub fn new(config: ExtensionConfig) -> Result<Self, String> {
        let (config, target_set) = validated_config(config)?;
        Ok(Self {
            config,
            target_set,
            generation: 1,
            active: false,
            captured_flows: 0,
            declined_flows: 0,
            config_path: None,
            last_error: None,
        })
    }

    pub fn apply_config(&mut self, config: ExtensionConfig) -> Result<(), String> {
        let (config, target_set) = validated_config(config)?;
        self.config = config;
        self.target_set = target_set;
        self.generation = self.generation.saturating_add(1);
        self.last_error = None;
        Ok(())
    }

    pub fn observe_flow(&mut self, source_app_signing_identifier: &str) -> bool {
        let capture = self.active && self.target_set.contains(source_app_signing_identifier);
        if capture {
            self.captured_flows = self.captured_flows.saturating_add(1);
        } else {
            self.declined_flows = self.declined_flows.saturating_add(1);
        }
        capture
    }

    pub fn snapshot(&self) -> ProviderStatus {
        ProviderStatus {
            extension_id: EXTENSION_ID.to_string(),
            active: self.active,
            generation: self.generation,
            captured_flows: self.captured_flows,
            declined_flows: self.declined_flows,
            target_count: self.target_set.len(),
            targets: self.target_set.sorted(),
            socks_host: self.config.socks_host.clone(),
            socks_port: self.config.socks_port,
            last_error: self.last_error.clone(),
        }
    }
}

pub fn validated_config(config: ExtensionConfig) -> Result<(ExtensionConfig, TargetSet), String> {
    let set = TargetSet::new(config.targets.iter().cloned())?;
    let host = config.socks_host.trim();
    if host.is_empty()
        || host.len() > 255
        || host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\0')
    {
        return Err(format!(
            "netext: invalid SOCKS host {:?} in provider config",
            config.socks_host
        ));
    }
    if config.socks_port == 0 {
        return Err("netext: invalid SOCKS port 0 in provider config".to_string());
    }
    let normalized = ExtensionConfig {
        targets: set.sorted(),
        socks_host: host.to_string(),
        socks_port: config.socks_port,
    };
    Ok((normalized, set))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub extension_id: String,
    pub active: bool,
    pub generation: u64,
    pub captured_flows: u64,
    pub declined_flows: u64,
    pub target_count: usize,
    pub targets: Vec<String>,
    pub socks_host: String,
    pub socks_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ProviderIpcRequest {
    Ping { v: u32, nonce: u64 },
    Status { v: u32 },
    GetConfig { v: u32 },
    ReloadConfig { v: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderIpcResponse {
    pub v: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonce: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ProviderStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<ExtensionConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderIpcResponse {
    fn error(message: impl Into<String>) -> Self {
        Self {
            v: PROVIDER_IPC_VERSION,
            nonce: None,
            status: None,
            config: None,
            error: Some(message.into()),
        }
    }

    pub fn to_json_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_else(|_| {
            b"{\"v\":1,\"error\":\"provider IPC response encoding failed\"}".to_vec()
        })
    }
}

pub fn decode_provider_ipc(data: &[u8]) -> Result<ProviderIpcRequest, String> {
    if data.is_empty() {
        return Err("provider IPC message is empty".to_string());
    }
    if data.len() > MAX_IPC_BYTES {
        return Err(format!(
            "provider IPC message exceeds {MAX_IPC_BYTES} bytes"
        ));
    }
    serde_json::from_slice::<ProviderIpcRequest>(data)
        .map_err(|e| format!("invalid provider IPC message: {e}"))
}

/// Handle one typed application-message request from the container app.
/// `reload` reads the current configuration from the App Group file; it is a
/// callback so tests exercise it without touching real container paths.
pub fn handle_provider_ipc(
    data: &[u8],
    runtime: &Arc<Mutex<ProviderRuntime>>,
    reload: Option<&dyn Fn() -> Result<ExtensionConfig, String>>,
) -> Vec<u8> {
    let req = match decode_provider_ipc(data) {
        Ok(r) => r,
        Err(e) => return ProviderIpcResponse::error(e).to_json_bytes(),
    };
    let version = match &req {
        ProviderIpcRequest::Ping { v, .. }
        | ProviderIpcRequest::Status { v }
        | ProviderIpcRequest::GetConfig { v }
        | ProviderIpcRequest::ReloadConfig { v } => *v,
    };
    if version != PROVIDER_IPC_VERSION {
        return ProviderIpcResponse::error(format!(
            "unsupported provider IPC version {version}; expected {PROVIDER_IPC_VERSION}"
        ))
        .to_json_bytes();
    }
    match req {
        ProviderIpcRequest::Ping { nonce, .. } => ProviderIpcResponse {
            v: PROVIDER_IPC_VERSION,
            nonce: Some(nonce),
            status: None,
            config: None,
            error: None,
        }
        .to_json_bytes(),
        ProviderIpcRequest::Status { .. } => {
            let st = runtime.lock().unwrap().snapshot();
            ProviderIpcResponse {
                v: PROVIDER_IPC_VERSION,
                nonce: None,
                status: Some(st),
                config: None,
                error: None,
            }
            .to_json_bytes()
        }
        ProviderIpcRequest::GetConfig { .. } => {
            let cfg = runtime.lock().unwrap().config.clone();
            ProviderIpcResponse {
                v: PROVIDER_IPC_VERSION,
                nonce: None,
                status: None,
                config: Some(cfg),
                error: None,
            }
            .to_json_bytes()
        }
        ProviderIpcRequest::ReloadConfig { .. } => {
            let Some(loader) = reload else {
                return ProviderIpcResponse::error(
                    "provider config reload is not available in this context",
                )
                .to_json_bytes();
            };
            match loader() {
                Ok(cfg) => {
                    let mut rt = runtime.lock().unwrap();
                    match rt.apply_config(cfg.clone()) {
                        Ok(()) => ProviderIpcResponse {
                            v: PROVIDER_IPC_VERSION,
                            nonce: None,
                            status: Some(rt.snapshot()),
                            config: Some(cfg),
                            error: None,
                        }
                        .to_json_bytes(),
                        Err(e) => {
                            rt.last_error = Some(e.clone());
                            ProviderIpcResponse::error(e).to_json_bytes()
                        }
                    }
                }
                Err(e) => {
                    let mut rt = runtime.lock().unwrap();
                    rt.last_error = Some(e.clone());
                    ProviderIpcResponse::error(e).to_json_bytes()
                }
            }
        }
    }
}

/// Explicit activation/approval state machine mirroring the legacy Swift
/// `SystemExtensionActivator`. A request is only reported `Activated` after
/// the OS delegate returns `completed`; reboot-pending is never collapsed into
/// active state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivationPhase {
    Idle,
    Requesting,
    NeedsUserApproval,
    Activated,
    ActivatedPendingReboot,
    Failed(String),
}

impl ActivationPhase {
    pub fn code(&self) -> &'static str {
        match self {
            ActivationPhase::Idle => "idle",
            ActivationPhase::Requesting => "requesting",
            ActivationPhase::NeedsUserApproval => "needs-user-approval",
            ActivationPhase::Activated => "activated",
            ActivationPhase::ActivatedPendingReboot => "activated-pending-reboot",
            ActivationPhase::Failed(_) => "failed",
        }
    }

    pub fn label(&self) -> String {
        match self {
            ActivationPhase::Idle => "Not requested".to_string(),
            ActivationPhase::Requesting => "Requesting…".to_string(),
            ActivationPhase::NeedsUserApproval => "Approval required".to_string(),
            ActivationPhase::Activated => "Activated in macOS".to_string(),
            ActivationPhase::ActivatedPendingReboot => "Activated — reboot required".to_string(),
            ActivationPhase::Failed(msg) => msg.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationResult {
    Completed,
    WillCompleteAfterReboot,
    Unknown(i64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionActivation {
    pub phase: ActivationPhase,
    request_count: u64,
}

impl Default for ExtensionActivation {
    fn default() -> Self {
        Self {
            phase: ActivationPhase::Idle,
            request_count: 0,
        }
    }
}

impl ExtensionActivation {
    /// Returns false when a request is already in flight (legacy behavior:
    /// second activate is ignored, not duplicated).
    pub fn begin(&mut self) -> bool {
        if self.phase == ActivationPhase::Requesting {
            return false;
        }
        self.phase = ActivationPhase::Requesting;
        self.request_count = self.request_count.saturating_add(1);
        true
    }

    pub fn needs_user_approval(&mut self) {
        if self.phase == ActivationPhase::Requesting {
            self.phase = ActivationPhase::NeedsUserApproval;
        }
    }

    pub fn finish(&mut self, result: ActivationResult) {
        self.phase = match result {
            ActivationResult::Completed => ActivationPhase::Activated,
            ActivationResult::WillCompleteAfterReboot => ActivationPhase::ActivatedPendingReboot,
            ActivationResult::Unknown(code) => {
                ActivationPhase::Failed(format!("Unknown activation result ({code})"))
            }
        };
    }

    pub fn fail(&mut self, detail: impl Into<String>) {
        self.phase = ActivationPhase::Failed(detail.into());
    }

    pub fn status(&self) -> ExtensionActivationStatus {
        ExtensionActivationStatus {
            extension_id: EXTENSION_ID.to_string(),
            phase: self.phase.code().to_string(),
            label: self.phase.label(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionActivationStatus {
    pub extension_id: String,
    pub phase: String,
    pub label: String,
}

/// Pure SOCKS5 (RFC 1928) framing helpers matching the legacy Swift
/// `Socks5.swift` implementation. No sockets here.
pub mod socks5 {
    use super::*;

    pub const GREETING: [u8; 3] = [0x05, 0x01, 0x00];

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ConnectReplyNext {
        Failed,
        Fixed(usize),
        DomainLengthByte,
    }

    pub fn parse_method_choice(data: &[u8]) -> bool {
        data.len() == 2 && data[0] == 0x05 && data[1] == 0x00
    }

    /// CONNECT with ATYP=DOMAINNAME (remote DNS / socks5h semantics).
    pub fn connect_request(host: &str, port: u16) -> Option<Vec<u8>> {
        let bytes = host.as_bytes();
        if bytes.len() > 255 {
            return None;
        }
        let mut out = Vec::with_capacity(5 + bytes.len() + 2);
        out.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, bytes.len() as u8]);
        out.extend_from_slice(bytes);
        out.extend_from_slice(&port.to_be_bytes());
        Some(out)
    }

    pub fn connect_reply_extra_length(header: &[u8]) -> ConnectReplyNext {
        if header.len() != 4 {
            return ConnectReplyNext::Failed;
        }
        if header[1] != 0x00 {
            return ConnectReplyNext::Failed;
        }
        match header[3] {
            0x01 => ConnectReplyNext::Fixed(4 + 2),
            0x04 => ConnectReplyNext::Fixed(16 + 2),
            0x03 => ConnectReplyNext::DomainLengthByte,
            _ => ConnectReplyNext::Failed,
        }
    }

    pub fn associate_request() -> [u8; 10] {
        [0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0]
    }

    pub fn udp_header(host: &str, port: u16) -> Option<Vec<u8>> {
        let mut out = vec![0x00, 0x00, 0x00];
        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            out.push(0x01);
            out.extend_from_slice(&ip.octets());
        } else if let Ok(ip) = host.parse::<Ipv6Addr>() {
            out.push(0x04);
            out.extend_from_slice(&ip.octets());
        } else {
            let name = host.as_bytes();
            if name.len() > 255 {
                return None;
            }
            out.push(0x03);
            out.push(name.len() as u8);
            out.extend_from_slice(name);
        }
        out.extend_from_slice(&port.to_be_bytes());
        Some(out)
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct UdpDatagram {
        pub host: String,
        pub port: u16,
        pub payload: Vec<u8>,
    }

    pub fn parse_udp_datagram(data: &[u8]) -> Option<UdpDatagram> {
        if data.len() < 4 || data[0] != 0x00 || data[1] != 0x00 || data[2] != 0x00 {
            return None;
        }
        let mut idx = 4usize;
        let host = match data[3] {
            0x01 => {
                if data.len() < idx + 4 + 2 {
                    return None;
                }
                let ip = Ipv4Addr::new(data[idx], data[idx + 1], data[idx + 2], data[idx + 3]);
                idx += 4;
                ip.to_string()
            }
            0x04 => {
                if data.len() < idx + 16 + 2 {
                    return None;
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&data[idx..idx + 16]);
                idx += 16;
                Ipv6Addr::from(octets).to_string()
            }
            0x03 => {
                let n = *data.get(idx)? as usize;
                idx += 1;
                if data.len() < idx + n + 2 {
                    return None;
                }
                let host = std::str::from_utf8(&data[idx..idx + n]).ok()?.to_string();
                idx += n;
                host
            }
            _ => return None,
        };
        if data.len() < idx + 2 {
            return None;
        }
        let port = u16::from_be_bytes([data[idx], data[idx + 1]]);
        idx += 2;
        Some(UdpDatagram {
            host,
            port,
            payload: data[idx..].to_vec(),
        })
    }

    pub fn parse_bound_address(
        atyp: u8,
        rest: &[u8],
        domain_length: Option<usize>,
    ) -> Option<(String, u16)> {
        let (host, port_off) = match atyp {
            0x01 => {
                if rest.len() != 6 {
                    return None;
                }
                let ip = Ipv4Addr::new(rest[0], rest[1], rest[2], rest[3]);
                (ip.to_string(), 4)
            }
            0x04 => {
                if rest.len() != 18 {
                    return None;
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&rest[..16]);
                (Ipv6Addr::from(octets).to_string(), 16)
            }
            0x03 => {
                let n = domain_length?;
                if rest.len() != n + 2 {
                    return None;
                }
                let host = std::str::from_utf8(&rest[..n]).ok()?.to_string();
                (host, n)
            }
            _ => return None,
        };
        let port = u16::from_be_bytes([rest[port_off], rest[port_off + 1]]);
        Some((host, port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neetext::{EXTENSION_ID, ExtensionConfig};
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn cfg(targets: &[&str]) -> ExtensionConfig {
        ExtensionConfig {
            targets: targets.iter().map(|s| s.to_string()).collect(),
            socks_host: "127.0.0.1".into(),
            socks_port: 1080,
        }
    }

    #[test]
    fn synthetic_control_app_rules_and_flow_counters() {
        let mut rt = ProviderRuntime::new(cfg(&[
            "com.example.Editor",
            "com.example.Browser",
            "com.example.Editor",
        ]))
        .unwrap();
        assert_eq!(
            rt.config.targets,
            vec!["com.example.Browser", "com.example.Editor"]
        );
        assert_eq!(rt.generation, 1);
        // Inactive provider declines everything.
        assert!(!rt.observe_flow("com.example.Editor"));
        rt.active = true;
        assert!(rt.observe_flow("com.example.Editor"));
        // Electron helpers share signing identifier -> same exact target.
        assert!(rt.observe_flow("com.example.Editor"));
        assert!(!rt.observe_flow("com.example.Editor.helper"));
        assert!(!rt.observe_flow("com.example.Other"));
        assert!(!rt.observe_flow(""));
        assert_eq!(rt.captured_flows, 2);
        assert_eq!(rt.declined_flows, 4);
        let snap = rt.snapshot();
        assert_eq!(snap.extension_id, EXTENSION_ID);
        assert_eq!(snap.target_count, 2);
        assert_eq!(snap.captured_flows, 2);
        // Updating rules bumps generation and changes decisions.
        rt.apply_config(cfg(&["com.example.Other"])).unwrap();
        assert_eq!(rt.generation, 2);
        assert!(rt.observe_flow("com.example.Other"));
        assert!(!rt.observe_flow("com.example.Editor"));
        // Invalid configs fail before changing current state.
        let before = rt.config.clone();
        assert!(
            rt.apply_config(ExtensionConfig {
                targets: vec!["bad id".into()],
                socks_host: "127.0.0.1".into(),
                socks_port: 1080
            })
            .is_err()
        );
        assert!(
            rt.apply_config(ExtensionConfig {
                targets: vec!["com.ok".into()],
                socks_host: "bad host".into(),
                socks_port: 1080
            })
            .is_err()
        );
        assert!(
            rt.apply_config(ExtensionConfig {
                targets: vec!["com.ok".into()],
                socks_host: "127.0.0.1".into(),
                socks_port: 0
            })
            .is_err()
        );
        assert_eq!(rt.config, before);
        assert_eq!(rt.generation, 2);
    }

    #[test]
    fn typed_provider_ipc_ping_status_config_reload_and_errors() {
        let rt = Arc::new(Mutex::new(
            ProviderRuntime::new(cfg(&["com.example.Editor"])).unwrap(),
        ));
        rt.lock().unwrap().active = true;
        let ping = handle_provider_ipc(br#"{"type":"ping","v":1,"nonce":4242}"#, &rt, None);
        let resp: ProviderIpcResponse = serde_json::from_slice(&ping).unwrap();
        assert_eq!(resp.v, 1);
        assert_eq!(resp.nonce, Some(4242));
        assert!(resp.error.is_none());
        let status = handle_provider_ipc(br#"{"type":"status","v":1}"#, &rt, None);
        let resp: ProviderIpcResponse = serde_json::from_slice(&status).unwrap();
        assert!(resp.status.unwrap().active);
        let config = handle_provider_ipc(br#"{"type":"getConfig","v":1}"#, &rt, None);
        let resp: ProviderIpcResponse = serde_json::from_slice(&config).unwrap();
        assert_eq!(resp.config.unwrap().targets, vec!["com.example.Editor"]);

        let tmp = std::env::temp_dir().join(format!(
            "singctl-ipc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp = std::fs::canonicalize(&tmp).unwrap();
        let path: PathBuf = tmp.join("config.json");
        std::fs::write(
            &path,
            r#"{"targets":["com.reloaded.App"],"socksHost":"127.0.0.1","socksPort":2081}"#,
        )
        .unwrap();
        let loader = || -> Result<ExtensionConfig, String> {
            let data = std::fs::read(&path).map_err(|e| e.to_string())?;
            serde_json::from_slice(&data).map_err(|e| e.to_string())
        };
        let reloaded = handle_provider_ipc(br#"{"type":"reloadConfig","v":1}"#, &rt, Some(&loader));
        let resp: ProviderIpcResponse = serde_json::from_slice(&reloaded).unwrap();
        assert!(resp.error.is_none());
        assert_eq!(
            resp.config.as_ref().unwrap().targets,
            vec!["com.reloaded.App"]
        );
        assert_eq!(resp.status.as_ref().unwrap().generation, 2);
        assert_eq!(resp.status.as_ref().unwrap().socks_port, 2081);
        // Missing loader -> explicit error, no state change.
        let r = handle_provider_ipc(br#"{"type":"reloadConfig","v":1}"#, &rt, None);
        let resp: ProviderIpcResponse = serde_json::from_slice(&r).unwrap();
        assert!(resp.error.unwrap().contains("not available"));
        // Bad/unknown/oversized/version errors return typed error JSON.
        for bad in [
            b"".as_slice(),
            b"not json",
            br#"{"type":"bogus","v":1}"#,
            br#"{"type":"ping","v":2,"nonce":1}"#,
            br#"{"type":"ping","v":1,"nonce":"notint"}"#,
        ] {
            let out = handle_provider_ipc(bad, &rt, None);
            let resp: ProviderIpcResponse = serde_json::from_slice(&out).unwrap();
            assert!(
                resp.error.is_some(),
                "expected error for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
        let huge = vec![b' '; MAX_IPC_BYTES + 1];
        let out = handle_provider_ipc(&huge, &rt, None);
        let resp: ProviderIpcResponse = serde_json::from_slice(&out).unwrap();
        assert!(resp.error.unwrap().contains("exceeds"));
        // Reload failure preserves current config and records error.
        std::fs::write(&path, "{broken").unwrap();
        let r = handle_provider_ipc(br#"{"type":"reloadConfig","v":1}"#, &rt, Some(&loader));
        let resp: ProviderIpcResponse = serde_json::from_slice(&r).unwrap();
        assert!(resp.error.is_some());
        assert_eq!(rt.lock().unwrap().config.targets, vec!["com.reloaded.App"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn activation_state_machine_explicit_phases() {
        let mut a = ExtensionActivation::default();
        assert_eq!(a.phase, ActivationPhase::Idle);
        assert_eq!(a.status().phase, "idle");
        assert!(a.begin());
        assert_eq!(a.phase, ActivationPhase::Requesting);
        // second activate while in flight is ignored
        assert!(!a.begin());
        assert_eq!(a.request_count, 1);
        a.needs_user_approval();
        assert_eq!(a.phase, ActivationPhase::NeedsUserApproval);
        assert_eq!(a.phase.label(), "Approval required");
        a.finish(ActivationResult::Completed);
        assert_eq!(a.phase, ActivationPhase::Activated);
        // Re-activation allowed after completion
        assert!(a.begin());
        a.needs_user_approval();
        a.finish(ActivationResult::WillCompleteAfterReboot);
        assert_eq!(a.phase, ActivationPhase::ActivatedPendingReboot);
        assert_eq!(a.phase.code(), "activated-pending-reboot");
        assert_eq!(a.request_count, 2);
        assert!(a.begin());
        a.fail("Operation not permitted [OSSystemExtensionErrorDomain 4]");
        assert_eq!(a.phase.code(), "failed");
        assert!(a.phase.label().contains("OSSystemExtensionErrorDomain 4"));
        assert!(a.begin());
        a.finish(ActivationResult::Unknown(99));
        assert_eq!(a.phase.code(), "failed");
        assert!(a.phase.label().contains("99"));
    }

    #[test]
    fn socks5_framing_matches_legacy_swift_tests() {
        use socks5::*;
        assert_eq!(GREETING, [0x05, 0x01, 0x00]);
        assert!(parse_method_choice(&[0x05, 0x00]));
        assert!(!parse_method_choice(&[0x04, 0x00]));
        assert!(!parse_method_choice(&[0x05, 0xFF]));
        assert!(!parse_method_choice(&[0x05]));
        assert!(!parse_method_choice(&[]));
        assert!(!parse_method_choice(&[0x05, 0x00, 0x00]));

        let req = connect_request("example.com", 443).unwrap();
        let mut expected = vec![0x05, 0x01, 0x00, 0x03, 11];
        expected.extend_from_slice(b"example.com");
        expected.extend_from_slice(&[0x01, 0xBB]);
        assert_eq!(req, expected);
        assert!(connect_request(&"a".repeat(255), 80).is_some());
        assert!(connect_request(&"a".repeat(256), 80).is_none());

        assert_eq!(
            connect_reply_extra_length(&[0x05, 0x00, 0x00, 0x01]),
            ConnectReplyNext::Fixed(6)
        );
        assert_eq!(
            connect_reply_extra_length(&[0x05, 0x00, 0x00, 0x04]),
            ConnectReplyNext::Fixed(18)
        );
        assert_eq!(
            connect_reply_extra_length(&[0x05, 0x00, 0x00, 0x03]),
            ConnectReplyNext::DomainLengthByte
        );
        assert_eq!(
            connect_reply_extra_length(&[0x05, 0x01, 0x00, 0x01]),
            ConnectReplyNext::Failed
        );
        assert_eq!(
            connect_reply_extra_length(&[0x05, 0x00, 0x00, 0x02]),
            ConnectReplyNext::Failed
        );
        assert_eq!(
            connect_reply_extra_length(&[0x05, 0x00, 0x00]),
            ConnectReplyNext::Failed
        );
        assert_eq!(connect_reply_extra_length(&[]), ConnectReplyNext::Failed);

        assert_eq!(
            udp_header("192.168.1.1", 53).unwrap(),
            vec![0x00, 0x00, 0x00, 0x01, 192, 168, 1, 1, 0x00, 0x35]
        );
        let h6 = udp_header("::1", 53).unwrap();
        assert_eq!(&h6[..4], &[0, 0, 0, 4]);
        assert_eq!(h6.len(), 22);
        assert_eq!(
            &h6[4..20],
            &[0u8; 15]
                .iter()
                .chain([1u8].iter())
                .copied()
                .collect::<Vec<_>>()[..]
        );
        let hd = udp_header("example.com", 443).unwrap();
        assert_eq!(hd[3], 0x03);
        assert_eq!(hd[4], 11);
        assert_eq!(&hd[5 + 11..], &[0x01, 0xBB]);
        assert!(udp_header(&"b".repeat(255), 80).is_some());
        assert!(udp_header(&"b".repeat(256), 80).is_none());

        for (host, port) in [
            ("10.0.0.5", 5353u16),
            ("2001:db8::1", 853),
            ("dns.example.org", 53),
            ("127.0.0.1", 1),
        ] {
            let mut packet = udp_header(host, port).unwrap();
            let payload = b"payload";
            packet.extend_from_slice(payload);
            let parsed = parse_udp_datagram(&packet).unwrap();
            assert_eq!(parsed.host, host);
            assert_eq!(parsed.port, port);
            assert_eq!(parsed.payload, payload);
        }
        let mut frag = udp_header("127.0.0.1", 80).unwrap();
        frag[2] = 0x01;
        assert!(parse_udp_datagram(&frag).is_none());
        assert!(parse_udp_datagram(&[0, 0, 0]).is_none());
        assert!(parse_udp_datagram(&[0, 0, 0, 1, 0x7f, 0]).is_none());
        assert!(parse_udp_datagram(&[0, 0, 0, 3, 10, b'a', b'b']).is_none());
        assert!(parse_udp_datagram(&[1, 0, 0, 1, 0x7f, 0, 0, 1, 0, 0x50]).is_none());
        assert!(parse_udp_datagram(&[0, 0, 0, 2, 0, 0x50]).is_none());
        assert_eq!(associate_request().len(), 10);
        assert_eq!(associate_request()[1], 0x03);

        assert_eq!(
            parse_bound_address(0x01, &[127, 0, 0, 1, 0x0B, 0xB8], None),
            Some(("127.0.0.1".into(), 3000))
        );
        assert_eq!(
            parse_bound_address(0x03, &[b'a', b'.', b'b', 0x00, 0x35], Some(3)),
            Some(("a.b".into(), 53))
        );
        assert!(parse_bound_address(0x01, &[127, 0, 0, 1], None).is_none());
    }
}
