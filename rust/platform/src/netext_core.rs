//! Pure, testable core for the optional Rust macOS Network Extension:
//! target matching, provider runtime state, typed provider IPC, SOCKS5 framing,
//! and the explicit activation/approval state machine. The Objective-C/Network
//! Extension adapter lives in `macos_native` (compiled only on macOS).

use crate::neetext::{EXTENSION_ID, ExtensionConfig};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

pub const DEFAULT_MAX_ACTIVE_FLOWS: usize = 1024;
pub const MAX_ACTIVE_FLOWS_CEILING: usize = 65536;
pub const MAX_UDP_DATAGRAMS_PER_BATCH: usize = 64;
pub const MAX_UDP_DATAGRAM_SIZE: usize = 65507;
pub const SOCKS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Bounded active-flow tracker used by the native provider for both TCP and
/// UDP relays. Every registered flow gets a cancellation flag; shutdown wakes
/// all flows and new flows are refused until accepting starts again.
#[derive(Debug)]
pub struct FlowTracker {
    max_active: usize,
    next_id: u64,
    active: BTreeMap<u64, Arc<AtomicBool>>,
    shutting_down: bool,
    rejected: u64,
    completed: u64,
}

impl FlowTracker {
    pub fn new(max_active: usize) -> Result<Self, String> {
        if max_active == 0 || max_active > MAX_ACTIVE_FLOWS_CEILING {
            return Err(format!(
                "netext: max_active_flows must be in 1..={MAX_ACTIVE_FLOWS_CEILING} (got {max_active})"
            ));
        }
        Ok(Self {
            max_active,
            next_id: 1,
            active: BTreeMap::new(),
            shutting_down: false,
            rejected: 0,
            completed: 0,
        })
    }

    pub fn default_limits() -> Self {
        Self::new(DEFAULT_MAX_ACTIVE_FLOWS).expect("default flow limit is valid")
    }

    pub fn acquire(&mut self) -> Result<(u64, Arc<AtomicBool>), String> {
        if self.shutting_down {
            self.rejected = self.rejected.saturating_add(1);
            return Err("netext: provider is shutting down; refusing new flow".to_string());
        }
        if self.active.len() >= self.max_active {
            self.rejected = self.rejected.saturating_add(1);
            return Err(format!(
                "netext: active flow limit {} reached; refusing new flow",
                self.max_active
            ));
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.active.insert(id, cancel.clone());
        Ok((id, cancel))
    }

    pub fn release(&mut self, id: u64) {
        if self.active.remove(&id).is_some() {
            self.completed = self.completed.saturating_add(1);
        }
    }

    /// Cancel every active flow and stop accepting. Returns each flow's
    /// cancellation flag. Workers can still call `release` safely; it is a
    /// no-op for already-drained entries.
    pub fn begin_shutdown(&mut self) -> Vec<Arc<AtomicBool>> {
        self.shutting_down = true;
        let drained: Vec<Arc<AtomicBool>> = self.active.values().cloned().collect();
        for flag in &drained {
            flag.store(true, Ordering::SeqCst);
        }
        self.active.clear();
        drained
    }

    pub fn begin_accepting(&mut self) {
        self.shutting_down = false;
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    pub fn max_active(&self) -> usize {
        self.max_active
    }

    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    pub fn completed(&self) -> u64 {
        self.completed
    }
}

impl Default for FlowTracker {
    fn default() -> Self {
        Self::default_limits()
    }
}

/// Real SOCKS5 UDP ASSOCIATE client (RFC 1928 §7) used by the native provider.
/// The TCP control connection stays open for the association lifetime; the UDP
/// socket is connected to the relay endpoint returned by the server. Methods
/// take `&self` so one association can be shared by sender/receiver workers.
#[derive(Debug)]
pub struct SocksUdpAssociation {
    control: TcpStream,
    udp: UdpSocket,
    relay_addr: SocketAddr,
    proxy_addr: SocketAddr,
}

fn resolve_proxy(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("netext: resolve SOCKS proxy {host}:{port}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!(
            "netext: SOCKS proxy {host}:{port} resolved to no addresses"
        ));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(format!("{addr}: {e}")),
        }
    }
    Err(format!(
        "netext: connect SOCKS proxy {host}:{port}: {}",
        last_err.unwrap_or_else(|| "connection failed".to_string())
    ))
}

impl SocksUdpAssociation {
    pub fn connect(proxy_host: &str, proxy_port: u16) -> Result<Self, String> {
        Self::connect_with_timeout(proxy_host, proxy_port, SOCKS_HANDSHAKE_TIMEOUT)
    }

    pub fn connect_with_timeout(
        proxy_host: &str,
        proxy_port: u16,
        timeout: Duration,
    ) -> Result<Self, String> {
        if proxy_host.trim().is_empty() || proxy_port == 0 {
            return Err("netext: invalid SOCKS proxy endpoint for UDP ASSOCIATE".to_string());
        }
        let mut control = resolve_proxy(proxy_host, proxy_port, timeout)?;
        let _ = control.set_read_timeout(Some(timeout));
        let _ = control.set_write_timeout(Some(timeout));
        let proxy_addr = control
            .peer_addr()
            .map_err(|e| format!("netext: SOCKS control peer address: {e}"))?;

        control
            .write_all(&socks5::GREETING)
            .map_err(|e| format!("netext: SOCKS greeting write: {e}"))?;
        let mut choice = [0u8; 2];
        control
            .read_exact(&mut choice)
            .map_err(|e| format!("netext: SOCKS method reply read: {e}"))?;
        if !socks5::parse_method_choice(&choice) {
            return Err("netext: SOCKS server rejected no-auth method for UDP".to_string());
        }
        control
            .write_all(&socks5::associate_request())
            .map_err(|e| format!("netext: SOCKS UDP ASSOCIATE write: {e}"))?;
        let mut head = [0u8; 4];
        control
            .read_exact(&mut head)
            .map_err(|e| format!("netext: SOCKS UDP ASSOCIATE reply header: {e}"))?;
        let (bound_host, bound_port) = match socks5::connect_reply_extra_length(&head) {
            socks5::ConnectReplyNext::Failed => {
                return Err("netext: SOCKS server rejected UDP ASSOCIATE (or bad ATYP)".to_string());
            }
            socks5::ConnectReplyNext::Fixed(n) => {
                let mut rest = vec![0u8; n];
                control
                    .read_exact(&mut rest)
                    .map_err(|e| format!("netext: SOCKS UDP bind reply read: {e}"))?;
                socks5::parse_bound_address(head[3], &rest, None)
                    .ok_or_else(|| "netext: malformed SOCKS UDP bound address".to_string())?
            }
            socks5::ConnectReplyNext::DomainLengthByte => {
                let mut len = [0u8; 1];
                control
                    .read_exact(&mut len)
                    .map_err(|e| format!("netext: SOCKS UDP domain length read: {e}"))?;
                let mut rest = vec![0u8; len[0] as usize + 2];
                control
                    .read_exact(&mut rest)
                    .map_err(|e| format!("netext: SOCKS UDP bind domain read: {e}"))?;
                socks5::parse_bound_address(0x03, &rest, Some(len[0] as usize))
                    .ok_or_else(|| "netext: malformed SOCKS UDP bound domain".to_string())?
            }
        };
        if bound_port == 0 {
            return Err("netext: SOCKS server returned UDP relay port 0".to_string());
        }
        let wildcard = bound_host == "0.0.0.0" || bound_host == "::" || bound_host.is_empty();
        let host_for_relay = if wildcard {
            proxy_host.to_string()
        } else {
            bound_host.clone()
        };
        let relay_candidates: Vec<SocketAddr> = (host_for_relay.as_str(), bound_port)
            .to_socket_addrs()
            .map_err(|e| {
                format!("netext: resolve SOCKS UDP relay {host_for_relay}:{bound_port}: {e}")
            })?
            .collect();
        if relay_candidates.is_empty() {
            return Err("netext: SOCKS UDP relay resolved to no addresses".to_string());
        }
        let relay_addr = if bound_host == "0.0.0.0" || bound_host.is_empty() {
            relay_candidates
                .iter()
                .copied()
                .find(|a| a.is_ipv4())
                .or_else(|| relay_candidates.first().copied())
                .unwrap()
        } else if bound_host == "::" {
            relay_candidates
                .iter()
                .copied()
                .find(|a| a.is_ipv6())
                .or_else(|| {
                    proxy_addr
                        .is_ipv6()
                        .then_some(proxy_addr)
                        .or_else(|| relay_candidates.first().copied())
                })
                .unwrap()
        } else {
            relay_candidates[0]
        };
        let bind_addr: SocketAddr = if relay_addr.is_ipv4() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        };
        let udp = UdpSocket::bind(bind_addr)
            .map_err(|e| format!("netext: bind UDP socket for SOCKS relay: {e}"))?;
        udp.connect(relay_addr)
            .map_err(|e| format!("netext: connect UDP relay {relay_addr}: {e}"))?;
        // Control socket stays blocking; control_closed uses nonblocking peek.
        let _ = control.set_read_timeout(None);
        let _ = control.set_write_timeout(None);
        Ok(Self {
            control,
            udp,
            relay_addr,
            proxy_addr,
        })
    }

    pub fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }

    pub fn proxy_addr(&self) -> SocketAddr {
        self.proxy_addr
    }

    pub fn local_udp_addr(&self) -> Result<SocketAddr, String> {
        self.udp
            .local_addr()
            .map_err(|e| format!("netext: local UDP address: {e}"))
    }

    pub fn send_datagram(&self, host: &str, port: u16, payload: &[u8]) -> Result<(), String> {
        if host.is_empty() || port == 0 {
            return Err("netext: invalid UDP destination".to_string());
        }
        let header = socks5::udp_header(host, port)
            .ok_or_else(|| "netext: UDP destination hostname exceeds 255 bytes".to_string())?;
        let total = header.len() + payload.len();
        if total > MAX_UDP_DATAGRAM_SIZE {
            return Err(format!(
                "netext: UDP datagram of {total} bytes exceeds SOCKS5 limit {MAX_UDP_DATAGRAM_SIZE}"
            ));
        }
        let mut packet = Vec::with_capacity(total);
        packet.extend_from_slice(&header);
        packet.extend_from_slice(payload);
        let sent = self
            .udp
            .send(&packet)
            .map_err(|e| format!("netext: send SOCKS UDP datagram: {e}"))?;
        if sent != packet.len() {
            return Err(format!(
                "netext: short UDP send ({sent} of {} bytes)",
                packet.len()
            ));
        }
        Ok(())
    }

    /// Receive one datagram with a bounded wait. `Ok(None)` means the timeout
    /// expired (caller should re-check cancellation/shutdown and retry).
    pub fn recv_datagram_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<socks5::UdpDatagram>, String> {
        let _ = self.udp.set_read_timeout(Some(timeout));
        let mut buf = vec![0u8; MAX_UDP_DATAGRAM_SIZE + 1];
        match self.udp.recv(&mut buf) {
            Ok(0) => Ok(None),
            Ok(n) => {
                if n > MAX_UDP_DATAGRAM_SIZE {
                    return Err("netext: SOCKS UDP relay datagram too large".to_string());
                }
                buf.truncate(n);
                socks5::parse_udp_datagram(&buf)
                    .map(Some)
                    .ok_or_else(|| "netext: malformed SOCKS5 UDP relay datagram".to_string())
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(e) => Err(format!("netext: receive SOCKS UDP datagram: {e}")),
        }
    }

    /// Nonblocking liveness check for the TCP control connection (RFC 1928 §7
    /// association lifetime). Returns true when the control connection closed
    /// or produced unexpected data/errors.
    pub fn control_closed(&self) -> bool {
        if self.control.set_nonblocking(true).is_err() {
            return true;
        }
        let mut byte = [0u8; 1];
        let closed = match self.control.peek(&mut byte) {
            Ok(0) => true,
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(_) => true,
        };
        let _ = self.control.set_nonblocking(false);
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neetext::{EXTENSION_ID, ExtensionConfig};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::mpsc;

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

    #[test]
    fn flow_tracker_bounds_and_shutdown_cancellation() {
        assert!(FlowTracker::new(0).is_err());
        assert!(FlowTracker::new(MAX_ACTIVE_FLOWS_CEILING + 1).is_err());
        let mut tracker = FlowTracker::new(2).unwrap();
        assert_eq!(tracker.max_active(), 2);
        let (id1, cancel1) = tracker.acquire().unwrap();
        let (id2, _cancel2) = tracker.acquire().unwrap();
        assert_ne!(id1, id2);
        assert_eq!(tracker.active_count(), 2);
        assert!(!cancel1.load(Ordering::SeqCst));
        let err = tracker.acquire().unwrap_err();
        assert!(err.contains("active flow limit 2"), "{err}");
        assert_eq!(tracker.rejected(), 1);
        assert_eq!(tracker.active_count(), 2);
        tracker.release(id1);
        assert_eq!(tracker.completed(), 1);
        tracker.release(id1); // idempotent
        assert_eq!(tracker.completed(), 1);
        let (id3, _cancel3) = tracker.acquire().unwrap();
        assert!(id3 > id2);
        // Shutdown drains flows and flips every cancellation flag.
        let cancelled = tracker.begin_shutdown();
        assert_eq!(cancelled.len(), 2);
        assert!(cancelled.iter().all(|c| c.load(Ordering::SeqCst)));
        assert!(tracker.is_shutting_down());
        assert_eq!(tracker.active_count(), 0);
        let err = tracker.acquire().unwrap_err();
        assert!(err.contains("shutting down"), "{err}");
        assert_eq!(tracker.rejected(), 2);
        tracker.release(id3); // already drained -> no-op
        tracker.begin_accepting();
        assert!(!tracker.is_shutting_down());
        let (id4, _) = tracker.acquire().unwrap();
        assert!(id4 > id3);
        // Default limits are bounded and valid.
        let def = FlowTracker::default();
        assert_eq!(def.max_active(), DEFAULT_MAX_ACTIVE_FLOWS);
        assert_eq!(MAX_UDP_DATAGRAMS_PER_BATCH, 64);
        assert_eq!(MAX_UDP_DATAGRAM_SIZE, 65507);
        assert_eq!(UDP_IDLE_TIMEOUT, Duration::from_secs(120));
    }

    type MockProxyHandle = (
        u16,
        mpsc::Sender<()>,
        std::thread::JoinHandle<Vec<(String, u16, Vec<u8>)>>,
    );

    fn mock_socks_proxy_ipv4(
        reply_wildcard: bool,
        reject_mode: bool,
        reject_associate: bool,
        zero_port: bool,
    ) -> MockProxyHandle {
        let tcp = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let tcp_port = tcp.local_addr().unwrap().port();
        let udp = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut ctrl, peer) = tcp.accept().unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut greeting = [0u8; 3];
            ctrl.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            if reject_mode {
                ctrl.write_all(&[5, 0xFF]).unwrap();
                return Vec::new();
            }
            ctrl.write_all(&[5, 0]).unwrap();
            let mut assoc = [0u8; 10];
            ctrl.read_exact(&mut assoc).unwrap();
            assert_eq!(assoc[0], 5);
            assert_eq!(assoc[1], 3);
            if reject_associate {
                ctrl.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, 0x00, 0x50])
                    .unwrap();
                return Vec::new();
            }
            let port = if zero_port { 0u16 } else { udp_port };
            let host_bytes: [u8; 4] = if reply_wildcard {
                [0, 0, 0, 0]
            } else {
                [127, 0, 0, 1]
            };
            let mut reply = vec![5, 0, 0, 1];
            reply.extend_from_slice(&host_bytes);
            reply.extend_from_slice(&port.to_be_bytes());
            ctrl.write_all(&reply).unwrap();
            if zero_port {
                return Vec::new();
            }
            udp.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut observed = Vec::new();
            let mut buf = [0u8; 65535];
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match udp.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        let parsed = socks5::parse_udp_datagram(&buf[..n]).unwrap();
                        observed.push((parsed.host.clone(), parsed.port, parsed.payload.clone()));
                        // Reply with both an IPv6 destination source and payload echo.
                        let mut out = socks5::udp_header("2001:db8::1", 5353).unwrap();
                        out.extend_from_slice(b"echo:");
                        out.extend_from_slice(&parsed.payload);
                        udp.send_to(&out, src).unwrap();
                    }
                    Err(_) => {
                        let _ = peer;
                    }
                }
            }
            observed
        });
        (tcp_port, stop_tx, handle)
    }

    #[test]
    fn socks_udp_association_real_loopback_ipv4_and_errors() {
        // Successful IPv4 association with wildcard bound address and IPv6
        // destination header (supports IPv4 + IPv6 destinations/sources).
        let (port, stop, handle) = mock_socks_proxy_ipv4(true, false, false, false);
        let assoc = SocksUdpAssociation::connect("127.0.0.1", port).unwrap();
        assert!(assoc.relay_addr().is_ipv4());
        assert_eq!(assoc.proxy_addr().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(assoc.local_udp_addr().unwrap().is_ipv4());
        assert!(!assoc.control_closed());
        assoc.send_datagram("example.com", 443, b"ping").unwrap();
        let reply = assoc
            .recv_datagram_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(reply.host, "2001:db8::1");
        assert_eq!(reply.port, 5353);
        assert_eq!(reply.payload, b"echo:ping");
        // Timeout returns None, not an error.
        assert!(
            assoc
                .recv_datagram_timeout(Duration::from_millis(50))
                .unwrap()
                .is_none()
        );
        // Bounds and validation errors.
        assert!(
            assoc
                .send_datagram("example.com", 443, &vec![0u8; MAX_UDP_DATAGRAM_SIZE])
                .is_err()
        );
        assert!(assoc.send_datagram(&"h".repeat(256), 80, b"x").is_err());
        assert!(assoc.send_datagram("example.com", 0, b"x").is_err());
        assert!(assoc.send_datagram("", 80, b"x").is_err());
        // Closing server control connection is detected.
        stop.send(()).unwrap();
        let observed = handle.join().unwrap();
        assert_eq!(
            observed[0],
            ("example.com".to_string(), 443, b"ping".to_vec())
        );
        // Wait briefly for TCP FIN to become visible via peek.
        let mut closed = false;
        for _ in 0..40 {
            if assoc.control_closed() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(closed, "control_closed must observe server TCP close");
        // Method rejection.
        let (port_bad, _stop, h) = mock_socks_proxy_ipv4(false, true, false, false);
        let err = SocksUdpAssociation::connect("127.0.0.1", port_bad).unwrap_err();
        assert!(err.contains("rejected no-auth"), "{err}");
        h.join().unwrap();
        // ASSOCIATE rejection.
        let (port_rej, _stop, h) = mock_socks_proxy_ipv4(false, false, true, false);
        let err = SocksUdpAssociation::connect("127.0.0.1", port_rej).unwrap_err();
        assert!(err.contains("rejected UDP ASSOCIATE"), "{err}");
        h.join().unwrap();
        // Port zero.
        let (port_zero, _stop, h) = mock_socks_proxy_ipv4(false, false, false, true);
        let err = SocksUdpAssociation::connect("127.0.0.1", port_zero).unwrap_err();
        assert!(err.contains("port 0"), "{err}");
        h.join().unwrap();
        // Connection refused and bad arguments fail closed.
        let closed_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let dead_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        assert!(SocksUdpAssociation::connect("127.0.0.1", dead_port).is_err());
        assert!(SocksUdpAssociation::connect("", 1080).is_err());
        assert!(SocksUdpAssociation::connect("127.0.0.1", 0).is_err());
    }

    #[test]
    fn socks_udp_association_loopback_ipv6_when_available() {
        let Ok(tcp) = std::net::TcpListener::bind(("[::1]", 0)) else {
            return; // host without IPv6 loopback: IPv6 framing covered by pure tests
        };
        let Ok(udp) = UdpSocket::bind(("[::1]", 0)) else {
            return;
        };
        let tcp_port = tcp.local_addr().unwrap().port();
        let udp_port = udp.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut ctrl, _) = tcp.accept().unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut greeting = [0u8; 3];
            ctrl.read_exact(&mut greeting).unwrap();
            ctrl.write_all(&[5, 0]).unwrap();
            let mut assoc = [0u8; 10];
            ctrl.read_exact(&mut assoc).unwrap();
            // Reply ATYP=IPv6 wildcard "::" with the UDP relay port.
            let mut reply = vec![5, 0, 0, 4];
            reply.extend_from_slice(&[0u8; 15]);
            reply.push(1); // ::1 bound address
            reply.extend_from_slice(&udp_port.to_be_bytes());
            ctrl.write_all(&reply).unwrap();
            udp.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut buf = [0u8; 65535];
            let mut observed = None;
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                if let Ok((n, src)) = udp.recv_from(&mut buf) {
                    let parsed = socks5::parse_udp_datagram(&buf[..n]).unwrap();
                    observed = Some((parsed.host.clone(), parsed.port, parsed.payload.clone()));
                    let mut out = socks5::udp_header("2001:db8::9", 853).unwrap();
                    out.extend_from_slice(b"v6ack");
                    udp.send_to(&out, src).unwrap();
                }
            }
            observed
        });
        let assoc = SocksUdpAssociation::connect("::1", tcp_port).unwrap();
        assert!(assoc.relay_addr().is_ipv6());
        assert!(assoc.local_udp_addr().unwrap().is_ipv6());
        assoc.send_datagram("2001:db8::5", 53, b"query").unwrap();
        let reply = assoc
            .recv_datagram_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(reply.host, "2001:db8::9");
        assert_eq!(reply.port, 853);
        assert_eq!(reply.payload, b"v6ack");
        stop_tx.send(()).unwrap();
        let observed = handle.join().unwrap();
        assert_eq!(
            observed,
            Some(("2001:db8::5".to_string(), 53, b"query".to_vec()))
        );
    }
}
