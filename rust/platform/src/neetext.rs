use crate::files::{PUBLIC_FILE_MODE, atomic_write};
use crate::osrun::CommandRunner;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
        let n = self.clone().validate()?;
        serde_json::to_string_pretty(&n)
            .map_err(|e| format!("netext: marshal extension config: {e}"))
    }

    pub fn validate(self) -> Result<Self, String> {
        for t in &self.targets {
            let t = t.trim();
            if t.is_empty()
                || t.len() > 255
                || t.chars()
                    .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\0' | '/' | '\\'))
            {
                return Err(format!(
                    "netext: invalid bundle identifier {t:?} in extension target list"
                ));
            }
        }
        let host = self.socks_host.trim();
        if host.is_empty()
            || host.len() > 255
            || host
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\0')
        {
            return Err(format!(
                "netext: invalid SOCKS host {:?} for extension config",
                self.socks_host
            ));
        }
        if self.socks_port == 0 {
            return Err("netext: invalid SOCKS port 0 for extension config".to_string());
        }
        Ok(Self {
            targets: self
                .targets
                .into_iter()
                .map(|t| t.trim().to_string())
                .collect(),
            socks_host: host.to_string(),
            socks_port: self.socks_port,
        }
        .normalized())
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
        let Some(data) =
            crate::files::read_limited(&self.config_path, crate::files::MAX_STATE_BYTES)
                .map_err(|e| format!("netext: extension config: {e}"))?
        else {
            return Ok(None);
        };
        let cfg: ExtensionConfig = serde_json::from_slice(&data).map_err(|e| {
            format!(
                "netext: corrupt extension config {}: {e}",
                self.config_path.display()
            )
        })?;
        Ok(Some(cfg.normalized()))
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
        let cfg = ExtensionConfig {
            targets: targets.to_vec(),
            socks_host: socks_host.to_string(),
            socks_port,
        }
        .validate()?;
        let data = cfg.to_json()?;
        if let Some(parent) = self.config_path.parent() {
            crate::files::ensure_dir(parent, 0o755).map_err(|e| {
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

pub const EXTENSION_BUNDLE_NAME: &str = "com.singctl.proxy.netext.systemextension";
pub const EXTENSION_PROVIDER_ENTITLEMENT: &str = "app-proxy-provider-systemextension";
pub const EXTENSION_PROVIDER_PRINCIPAL: &str = "SingctlTransparentProxyProvider";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemExtensionBundleInfo {
    pub identifier: String,
    pub short_version: String,
    pub bundle_version: String,
    pub executable: String,
    pub principal_class: String,
    pub mach_service_name: String,
    pub digest: String,
}

fn validate_bundle_version(version: &str) -> Result<(), String> {
    if version.trim().is_empty()
        || version.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '&' | '"' | '\'')
        })
    {
        return Err(format!("netext: invalid extension version {version:?}"));
    }
    Ok(())
}

pub fn netext_info_plist(version: &str, team_id: Option<&str>) -> Result<String, String> {
    validate_bundle_version(version)?;
    let mach_service = match team_id {
        Some(team) => {
            let t = team.trim().trim_end_matches('.');
            if t.is_empty() || t.len() > 64 || !t.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(format!("netext: invalid Apple team identifier {team:?}"));
            }
            format!("{t}.{EXTENSION_ID}")
        }
        None => EXTENSION_ID.to_string(),
    };
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<!-- singctl-managed native Rust Network Extension bundle -->\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>CFBundleDevelopmentRegion</key>\n\
    <string>en</string>\n\
    <key>CFBundleDisplayName</key>\n\
    <string>singctl Proxy Extension</string>\n\
    <key>CFBundleExecutable</key>\n\
    <string>singctl-netext</string>\n\
    <key>CFBundleIdentifier</key>\n\
    <string>{EXTENSION_ID}</string>\n\
    <key>CFBundleName</key>\n\
    <string>SingctlNetExt</string>\n\
    <key>CFBundlePackageType</key>\n\
    <string>SYSX</string>\n\
    <key>CFBundleShortVersionString</key>\n\
    <string>{v}</string>\n\
    <key>CFBundleVersion</key>\n\
    <string>{v}</string>\n\
    <key>NetworkExtension</key>\n\
    <dict>\n\
        <key>NEMachServiceName</key>\n\
        <string>{mach}</string>\n\
        <key>NEProviderClasses</key>\n\
        <dict>\n\
            <key>com.apple.networkextension.app-proxy</key>\n\
            <string>{EXTENSION_PROVIDER_PRINCIPAL}</string>\n\
        </dict>\n\
    </dict>\n\
</dict>\n\
</plist>\n",
        v = version,
        mach = mach_service,
    ))
}

pub fn netext_entitlements_plist() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>com.apple.developer.networking.networkextension</key>\n\
    <array>\n\
        <string>{EXTENSION_PROVIDER_ENTITLEMENT}</string>\n\
    </array>\n\
    <key>com.apple.security.application-groups</key>\n\
    <array>\n\
        <string>{APP_GROUP}</string>\n\
    </array>\n\
</dict>\n\
</plist>\n"
    )
}

fn hash_file_sha256(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("netext: stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "netext: bundle entry {} is not a regular file",
            path.display()
        ));
    }
    let data = std::fs::read(path).map_err(|e| format!("netext: read {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    h.update(&data);
    Ok(hex_encode(&h.finalize()))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Deterministic digest over all regular files (sorted relative paths) in a
/// bundle. Rejects symlinks and special files inside the bundle.
pub fn bundle_content_digest(bundle: &Path) -> Result<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(dir)
            .map_err(|e| format!("netext: stat {}: {e}", dir.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "netext: refusing symlink inside extension bundle {}",
                dir.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "netext: bundle entry {} is not a directory",
                dir.display()
            ));
        }
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("netext: read {}: {e}", dir.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("netext: read {}: {e}", dir.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("netext: stat {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "netext: refusing symlink inside extension bundle {}",
                    path.display()
                ));
            }
            let rel = path
                .strip_prefix(root)
                .map_err(|_| format!("netext: path {} escapes bundle", path.display()))?
                .to_string_lossy()
                .into_owned();
            if meta.is_dir() {
                walk(root, &path, out)?;
            } else if meta.is_file() {
                let hash = hash_file_sha256(&path)?;
                out.push((rel, hash));
            } else {
                return Err(format!(
                    "netext: unsupported special file inside extension bundle {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }
    let root_meta = std::fs::symlink_metadata(bundle)
        .map_err(|e| format!("netext: stat {}: {e}", bundle.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!(
            "netext: extension bundle {} is not a regular directory",
            bundle.display()
        ));
    }
    let mut files = Vec::new();
    walk(bundle, bundle, &mut files)?;
    files.sort();
    let mut h = Sha256::new();
    h.update(b"singctl-netext-bundle-v1\0");
    for (rel, hash) in files {
        h.update(rel.as_bytes());
        h.update(b"\0");
        h.update(hash.as_bytes());
        h.update(b"\0");
    }
    Ok(hex_encode(&h.finalize()))
}

/// Verify structure of a `.systemextension` bundle against the legacy Swift
/// contract (adjusted to the Rust provider principal class). This is a
/// structural check only; Apple code signature/Team ID verification is done by
/// macOS at activation and is not claimed here.
pub fn verify_system_extension_bundle(bundle: &Path) -> Result<SystemExtensionBundleInfo, String> {
    let meta = std::fs::symlink_metadata(bundle)
        .map_err(|e| format!("netext: stat {}: {e}", bundle.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "netext: extension bundle {} is not a regular directory",
            bundle.display()
        ));
    }
    if bundle.file_name().and_then(|n| n.to_str()) != Some(EXTENSION_BUNDLE_NAME) {
        return Err(format!(
            "netext: extension bundle must be named {EXTENSION_BUNDLE_NAME} (got {})",
            bundle.display()
        ));
    }
    let plist_path = bundle.join("Contents").join("Info.plist");
    let pmeta = std::fs::symlink_metadata(&plist_path)
        .map_err(|e| format!("netext: missing {}: {e}", plist_path.display()))?;
    if pmeta.file_type().is_symlink() || !pmeta.is_file() {
        return Err(format!(
            "netext: {} is not a regular file",
            plist_path.display()
        ));
    }
    let value = plist::Value::from_file(&plist_path)
        .map_err(|e| format!("netext: parse {}: {e}", plist_path.display()))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| "netext: Info.plist root is not a dictionary".to_string())?;
    let get_str = |key: &str| -> Result<String, String> {
        dict.get(key)
            .and_then(|v| v.as_string())
            .map(|s| s.to_string())
            .ok_or_else(|| format!("netext: Info.plist missing string key {key}"))
    };
    let identifier = get_str("CFBundleIdentifier")?;
    if identifier != EXTENSION_ID {
        return Err(format!(
            "netext: extension bundle identifier {identifier:?} does not match {EXTENSION_ID}"
        ));
    }
    let package_type = get_str("CFBundlePackageType")?;
    if package_type != "SYSX" {
        return Err(format!(
            "netext: extension CFBundlePackageType {package_type:?} is not SYSX"
        ));
    }
    let executable = get_str("CFBundleExecutable")?;
    if executable.is_empty()
        || executable.contains('/')
        || executable.contains('\\')
        || executable == ".."
        || executable == "."
    {
        return Err(format!(
            "netext: invalid CFBundleExecutable {executable:?} in extension bundle"
        ));
    }
    let short_version = get_str("CFBundleShortVersionString")?;
    validate_bundle_version(&short_version)?;
    let bundle_version = get_str("CFBundleVersion")?;
    validate_bundle_version(&bundle_version)?;
    let ne = dict
        .get("NetworkExtension")
        .and_then(|v| v.as_dictionary())
        .ok_or_else(|| "netext: Info.plist missing NetworkExtension dictionary".to_string())?;
    let mach_service_name = ne
        .get("NEMachServiceName")
        .and_then(|v| v.as_string())
        .map(|s| s.to_string())
        .ok_or_else(|| "netext: Info.plist missing NEMachServiceName".to_string())?;
    if mach_service_name.is_empty()
        || !mach_service_name.ends_with(&format!(".{EXTENSION_ID}"))
            && mach_service_name != EXTENSION_ID
    {
        return Err(format!(
            "netext: unexpected NEMachServiceName {mach_service_name:?}"
        ));
    }
    let principal_class = ne
        .get("NEProviderClasses")
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("com.apple.networkextension.app-proxy"))
        .and_then(|v| v.as_string())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            "netext: Info.plist missing com.apple.networkextension.app-proxy provider class"
                .to_string()
        })?;
    if principal_class != EXTENSION_PROVIDER_PRINCIPAL {
        return Err(format!(
            "netext: extension provider class {principal_class:?} does not match {EXTENSION_PROVIDER_PRINCIPAL}"
        ));
    }
    let exe = bundle.join("Contents").join("MacOS").join(&executable);
    let emeta = std::fs::symlink_metadata(&exe).map_err(|e| {
        format!(
            "netext: missing extension executable {}: {e}",
            exe.display()
        )
    })?;
    if emeta.file_type().is_symlink() || !emeta.is_file() {
        return Err(format!(
            "netext: extension executable {} is not a regular file",
            exe.display()
        ));
    }
    use std::os::unix::fs::PermissionsExt;
    if emeta.permissions().mode() & 0o111 == 0 {
        return Err(format!(
            "netext: extension executable {} is not executable",
            exe.display()
        ));
    }
    let digest = bundle_content_digest(bundle)?;
    Ok(SystemExtensionBundleInfo {
        identifier,
        short_version,
        bundle_version,
        executable,
        principal_class,
        mach_service_name,
        digest,
    })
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
