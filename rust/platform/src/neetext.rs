use crate::files::{PUBLIC_FILE_MODE, atomic_write};
use crate::osrun::CommandRunner;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const EXTENSION_ID: &str = "com.singctl.proxy.netext";
pub const APP_GROUP: &str = "group.com.singctl.proxy";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionState {
    Enabled,
    WaitingApproval,
    Unavailable,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub state: ExtensionState,
    pub detail: String,
}

impl ExtensionStatus {
    pub fn enabled() -> Self {
        Self {
            state: ExtensionState::Enabled,
            detail: format!("{EXTENSION_ID} is activated and enabled"),
        }
    }

    pub fn waiting(detail: impl Into<String>) -> Self {
        Self {
            state: ExtensionState::WaitingApproval,
            detail: detail.into(),
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            state: ExtensionState::Unavailable,
            detail: detail.into(),
        }
    }

    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self {
            state: ExtensionState::Unsupported,
            detail: detail.into(),
        }
    }

    pub fn state_name(&self) -> &'static str {
        match self.state {
            ExtensionState::Enabled => "enabled",
            ExtensionState::WaitingApproval => "waiting-approval",
            ExtensionState::Unavailable => "unavailable",
            ExtensionState::Unsupported => "unsupported",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionConfig {
    pub targets: Vec<String>,
    #[serde(rename = "socksHost")]
    pub socks_host: String,
    #[serde(rename = "socksPort")]
    pub socks_port: u16,
}

impl ExtensionConfig {
    pub fn normalized(mut self) -> Self {
        self.targets.sort();
        self.targets.dedup();
        self
    }

    pub fn to_json(&self) -> Result<String, String> {
        let n = self.clone().normalized();
        serde_json::to_string_pretty(&n)
            .map_err(|e| format!("netext: marshal extension config: {e}"))
    }
}

pub trait ExtensionProbe: Send + Sync {
    fn probe(&self) -> ExtensionStatus;
}

pub trait ExtensionControl: Send + Sync {
    fn supported(&self) -> bool;
    fn status(&self) -> ExtensionStatus;
    fn config_path(&self) -> Result<PathBuf, String>;
    fn set_targets(
        &self,
        targets: &[String],
        socks_host: &str,
        socks_port: u16,
    ) -> Result<(), String>;
    fn targets(&self) -> Vec<String>;
}

pub struct SystemExtensionsCtlProbe {
    runner: Arc<dyn CommandRunner>,
}

impl SystemExtensionsCtlProbe {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

pub fn parse_systemextensionsctl_list(out: &str) -> ExtensionStatus {
    for line in out.lines() {
        if !line.contains(EXTENSION_ID) {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("activated enabled") {
            return ExtensionStatus::enabled();
        }
        if lower.contains("waiting")
            || lower.contains("pending")
            || lower.contains("(activated]")
            || lower.contains("activated]")
        {
            return ExtensionStatus::waiting(format!(
                "{EXTENSION_ID} is installed but waiting for user approval in System Settings → General → Login Items & Extensions → Network Extensions"
            ));
        }
        if lower.contains("terminated") || lower.contains("disabled") || lower.contains("not found")
        {
            return ExtensionStatus::unavailable(format!(
                "{EXTENSION_ID} is present but not enabled: {}",
                line.trim()
            ));
        }
        return ExtensionStatus::waiting(format!(
            "{EXTENSION_ID} is not yet approved (systemextensionsctl reports: {}); approve it in System Settings → General → Login Items & Extensions → Network Extensions",
            line.trim()
        ));
    }
    ExtensionStatus::unavailable(format!(
        "{EXTENSION_ID} is not installed or not approved — install Singctl.app with its embedded signed extension and approve it in System Settings → General → Login Items & Extensions → Network Extensions"
    ))
}

impl ExtensionProbe for SystemExtensionsCtlProbe {
    fn probe(&self) -> ExtensionStatus {
        let args = vec!["list".to_string()];
        match self.runner.run("systemextensionsctl", &args, None) {
            Ok(out) if out.success() => parse_systemextensionsctl_list(&out.stdout),
            Ok(out) => ExtensionStatus::unavailable(format!(
                "systemextensionsctl list failed (exit {}): {}",
                out.status,
                out.stderr.trim()
            )),
            Err(e) => ExtensionStatus::unavailable(format!("systemextensionsctl unavailable: {e}")),
        }
    }
}

pub struct FileExtensionControl {
    probe: Arc<dyn ExtensionProbe>,
    config_path: PathBuf,
}

impl FileExtensionControl {
    pub fn new(probe: Arc<dyn ExtensionProbe>, config_path: impl Into<PathBuf>) -> Self {
        Self {
            probe,
            config_path: config_path.into(),
        }
    }

    fn read_config(&self) -> Result<Option<ExtensionConfig>, String> {
        match std::fs::symlink_metadata(&self.config_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "netext: refusing symlinked extension config {}",
                        self.config_path.display()
                    ));
                }
                if !meta.is_file() {
                    return Err(format!(
                        "netext: extension config {} is not a regular file",
                        self.config_path.display()
                    ));
                }
                let data = std::fs::read(&self.config_path).map_err(|e| {
                    format!(
                        "netext: read extension config {}: {e}",
                        self.config_path.display()
                    )
                })?;
                let cfg: ExtensionConfig = serde_json::from_slice(&data).map_err(|e| {
                    format!(
                        "netext: corrupt extension config {}: {e}",
                        self.config_path.display()
                    )
                })?;
                Ok(Some(cfg.normalized()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!(
                "netext: stat extension config {}: {e}",
                self.config_path.display()
            )),
        }
    }
}

impl ExtensionControl for FileExtensionControl {
    fn supported(&self) -> bool {
        self.probe.probe().state != ExtensionState::Unsupported
    }

    fn status(&self) -> ExtensionStatus {
        self.probe.probe()
    }

    fn config_path(&self) -> Result<PathBuf, String> {
        Ok(self.config_path.clone())
    }

    fn set_targets(
        &self,
        targets: &[String],
        socks_host: &str,
        socks_port: u16,
    ) -> Result<(), String> {
        let status = self.probe.probe();
        match status.state {
            ExtensionState::Enabled => {}
            ExtensionState::WaitingApproval => {
                return Err(format!(
                    "netext: system extension {EXTENSION_ID} is waiting for user permission — {}",
                    status.detail
                ));
            }
            ExtensionState::Unavailable => {
                return Err(format!(
                    "netext: system extension {EXTENSION_ID} is unavailable — {}",
                    status.detail
                ));
            }
            ExtensionState::Unsupported => {
                return Err(format!(
                    "netext: per-app extension routing is not supported on this platform — {}",
                    status.detail
                ));
            }
        }
        if socks_host.trim().is_empty() || socks_port == 0 {
            return Err("netext: invalid SOCKS endpoint for extension config".to_string());
        }
        let cfg = ExtensionConfig {
            targets: targets.to_vec(),
            socks_host: socks_host.to_string(),
            socks_port,
        }
        .normalized();
        for t in &cfg.targets {
            if t.trim().is_empty() || t.contains('\0') {
                return Err("netext: invalid empty bundle ID in extension target list".to_string());
            }
        }
        let data = cfg.to_json()?;
        if let Some(parent) = self.config_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "netext: create App Group directory {}: {e} (is singctl signed with the App Group entitlement?)",
                    parent.display()
                )
            })?;
        }
        atomic_write(&self.config_path, data.as_bytes(), PUBLIC_FILE_MODE).map_err(|e| {
            format!(
                "netext: write extension config {}: {e} (is singctl signed with the App Group entitlement?)",
                self.config_path.display()
            )
        })?;
        // Verify the exact bytes landed; never report success on a partial or
        // substituted config.
        let observed = self.read_config()?.ok_or_else(|| {
            "netext: extension config disappeared immediately after write".to_string()
        })?;
        if observed != cfg {
            return Err(format!(
                "netext: extension config readback mismatch at {}",
                self.config_path.display()
            ));
        }
        Ok(())
    }

    fn targets(&self) -> Vec<String> {
        match self.read_config() {
            Ok(Some(cfg)) => cfg.targets,
            _ => Vec::new(),
        }
    }
}

pub struct UnsupportedExtension {
    reason: String,
}

impl UnsupportedExtension {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl ExtensionControl for UnsupportedExtension {
    fn supported(&self) -> bool {
        false
    }
    fn status(&self) -> ExtensionStatus {
        ExtensionStatus::unsupported(self.reason.clone())
    }
    fn config_path(&self) -> Result<PathBuf, String> {
        Err(format!(
            "netext: per-app extension routing is not supported on this platform — {}",
            self.reason
        ))
    }
    fn set_targets(
        &self,
        _targets: &[String],
        _socks_host: &str,
        _socks_port: u16,
    ) -> Result<(), String> {
        Err(format!(
            "netext: per-app extension routing is not supported on this platform — {}",
            self.reason
        ))
    }
    fn targets(&self) -> Vec<String> {
        Vec::new()
    }
}

pub fn default_app_group_config_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Group Containers")
        .join(APP_GROUP)
        .join("config.json")
}

/// Pure: map a path at/inside a .app bundle to its Contents/Info.plist.
pub fn bundle_info_plist_path(path: &Path) -> Option<PathBuf> {
    let mut p = path;
    loop {
        if p.as_os_str().is_empty() || p == Path::new("/") || p == Path::new(".") {
            return None;
        }
        if p.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(".app"))
            .unwrap_or(false)
        {
            return Some(p.join("Contents").join("Info.plist"));
        }
        p = p.parent()?;
    }
}

/// Read CFBundleIdentifier from a macOS .app bundle (or a path inside one).
pub fn bundle_id_for_path(path: &Path) -> Option<String> {
    let plist_path = bundle_info_plist_path(path)?;
    let value = plist::Value::from_file(&plist_path).ok()?;
    let dict = value.as_dictionary()?;
    let id = dict.get("CFBundleIdentifier")?.as_string()?;
    let id = id.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// Resolve the executable inside <app>/Contents/MacOS, preferring the bundle
/// name and falling back to the first regular file.
pub fn mac_bundle_exe(app_path: &Path) -> Option<PathBuf> {
    let macos = app_path.join("Contents").join("MacOS");
    let entries = std::fs::read_dir(&macos).ok()?;
    let bundle_base = app_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.trim_end_matches(".app"))
        .unwrap_or("");
    let mut first: Option<PathBuf> = None;
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            continue;
        }
        if first.is_none() {
            first = Some(p.clone());
        }
        if let Some(name) = p.file_name().and_then(|n| n.to_str())
            && name.eq_ignore_ascii_case(bundle_base)
        {
            return Some(p);
        }
    }
    first
}
