use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::firewall::Rule;
use crate::settings::Settings;
use crate::sub::Subscription;
use crate::util::{
    atomic_write, ensure_private_dir, file_exists, now_rfc3339, random_hex, read_sensitive,
    secure_sensitive_file, sha256_hex,
};

pub const STORE_VERSION: &str = "1.18.0-dev.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateDoc {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub selected_proxy: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub active_mode: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for StateDoc {
    fn default() -> Self {
        Self {
            selected_proxy: String::new(),
            active_mode: String::new(),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Corruption {
    pub file: String,
    pub path: String,
    pub error: String,
    pub backup_dir: Option<String>,
    pub recovery: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MigrationReport {
    pub migrated: bool,
    pub backup_dir: Option<String>,
    pub files: Vec<String>,
    pub corruptions: Vec<Corruption>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
    pub report: MigrationReport,
}

#[derive(Serialize, Deserialize)]
struct SnapshotManifest {
    version: String,
    created_at: String,
    source_hash: String,
    files: Vec<SnapshotFile>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotFile {
    name: String,
    size: u64,
    sha256: String,
}

const LEGACY_FILES: &[&str] = &[
    "profile.txt",
    "subscriptions.json",
    "firewall.json",
    "sysproxy.ini",
    "vpn-fail-closed",
    "autostart-mode.txt",
    "intro-shown",
];
const NEW_FILES: &[&str] = &["settings.json", "state.json"];

/// Serialize pretty JSON with Go encoding/json's default HTML escaping of
/// `&`, `<` and `>` inside strings, so on-disk files match v1.17.0 bytes.
pub fn go_json_pretty<T: Serialize + ?Sized>(v: &T) -> Result<Vec<u8>, String> {
    let s = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    let mut out = String::with_capacity(s.len() + 8);
    let mut in_str = false;
    let mut escape = false;
    for ch in s.chars() {
        if in_str {
            if escape {
                out.push(ch);
                escape = false;
                continue;
            }
            if ch == '\\' {
                out.push(ch);
                escape = true;
            } else if ch == '"' {
                in_str = false;
                out.push(ch);
            } else if ch == '&' {
                out.push_str("\\u0026");
            } else if ch == '<' {
                out.push_str("\\u003c");
            } else if ch == '>' {
                out.push_str("\\u003e");
            } else {
                out.push(ch);
            }
        } else {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
        }
    }
    Ok(out.into_bytes())
}

impl Store {
    /// Open (creating if needed) the private config directory and run the
    /// idempotent v1.17.0 → 1.18 migration/validation pass.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Store> {
        let dir = dir.as_ref().to_path_buf();
        ensure_private_dir(&dir)?;
        let mut store = Store {
            dir,
            report: MigrationReport::default(),
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn existing_sensitive_files(&self) -> Vec<&'static str> {
        LEGACY_FILES
            .iter()
            .chain(NEW_FILES.iter())
            .copied()
            .filter(|name| {
                let p = self.path(name);
                fs::symlink_metadata(&p).is_ok()
            })
            .collect()
    }

    fn read_optional(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        read_sensitive(&self.path(name))
    }

    fn compute_source_hash(&self, names: &[&str]) -> io::Result<String> {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for name in names {
            if let Some(data) = self.read_optional(name)? {
                h.update(name.as_bytes());
                h.update([0u8]);
                h.update((data.len() as u64).to_le_bytes());
                h.update(&data);
            }
        }
        Ok(hex::encode(h.finalize()))
    }

    fn validate_file(&self, name: &str, data: &[u8]) -> Result<(), String> {
        match name {
            "profile.txt" => {
                let s = std::str::from_utf8(data)
                    .map_err(|_| "profile.txt is not valid UTF-8".to_string())?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    crate::protocol::parse_manual_blob(trimmed)
                        .map_err(|e| crate::logger::redact_secrets(&e))?;
                }
                Ok(())
            }
            "subscriptions.json" => {
                let subs: Vec<Subscription> = serde_json::from_slice(data)
                    .map_err(|e| format!("invalid subscriptions JSON: {}", e))?;
                for s in &subs {
                    validate_sub_url(&s.url)?;
                }
                Ok(())
            }
            "firewall.json" => {
                let rules: Vec<Rule> = serde_json::from_slice(data)
                    .map_err(|e| format!("invalid firewall JSON: {}", e))?;
                for r in &rules {
                    r.validate()?;
                }
                Ok(())
            }
            "sysproxy.ini" => {
                std::str::from_utf8(data)
                    .map_err(|_| "sysproxy.ini is not valid UTF-8".to_string())?;
                Ok(())
            }
            "vpn-fail-closed" => {
                let s = std::str::from_utf8(data)
                    .map_err(|_| "vpn-fail-closed is not valid UTF-8".to_string())?
                    .trim();
                if s != "0" && s != "1" && !s.is_empty() {
                    return Err(format!(
                        "vpn-fail-closed contains invalid value {:?} (want 0 or 1)",
                        s
                    ));
                }
                Ok(())
            }
            "autostart-mode.txt" => {
                let s = std::str::from_utf8(data)
                    .map_err(|_| "autostart-mode.txt is not valid UTF-8".to_string())?
                    .trim();
                if s.is_empty() || matches!(s, "off" | "proxy" | "vpn") {
                    Ok(())
                } else {
                    Err(format!(
                        "autostart-mode.txt contains unknown mode {:?} (want off, proxy, or vpn)",
                        s
                    ))
                }
            }
            "intro-shown" => Ok(()),
            "settings.json" => {
                let s: Settings = serde_json::from_slice(data)
                    .map_err(|e| format!("invalid settings JSON: {}", e))?;
                s.validate()
                    .map_err(|e| format!("invalid settings value: {}", e))?;
                Ok(())
            }
            "state.json" => {
                let s: StateDoc = serde_json::from_slice(data)
                    .map_err(|e| format!("invalid state JSON: {}", e))?;
                validate_state_doc(&s)?;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Idempotent migration: validate legacy files, snapshot them privately
    /// before any change, preserve the originals on corruption, and tighten
    /// permissions/ownership. The original file formats remain canonical so
    /// nothing is lost and old tooling can still read them.
    fn migrate(&mut self) -> io::Result<()> {
        let present = self.existing_sensitive_files();
        let source_hash = self.compute_source_hash(&present)?;
        let marker_path = self.path(".migration-1.18.json");
        let marker_matches = self
            .read_optional(".migration-1.18.json")
            .ok()
            .flatten()
            .and_then(|d| serde_json::from_slice::<Value>(&d).ok())
            .and_then(|v| {
                v.get("source_hash")
                    .and_then(|h| h.as_str())
                    .map(|s| s == source_hash)
            })
            .unwrap_or(false);

        let mut corruptions = Vec::new();
        let mut warnings = Vec::new();
        let backup_dir = if !present.is_empty() {
            self.ensure_snapshot(&present, &source_hash)?
        } else {
            None
        };
        for &name in &present {
            let data = match self.read_optional(name)? {
                Some(d) => d,
                None => continue,
            };
            if let Err(err) = self.validate_file(name, &data) {
                let path = self.path(name);
                corruptions.push(Corruption {
                    file: name.to_string(),
                    path: path.display().to_string(),
                    error: err.clone(),
                    backup_dir: backup_dir.clone(),
                    recovery: format!(
                        "original preserved untouched at {}; repair or delete it, or restore a previous copy from {}",
                        path.display(),
                        backup_dir
                            .clone()
                            .unwrap_or_else(|| self.dir.join("backups").display().to_string())
                    ),
                });
            }
        }
        // Note process firewall rules as an explicit runtime limitation so
        // nothing silently claims they are enforced.
        if let Some(data) = self.read_optional("firewall.json")? {
            if let Ok(rules) = serde_json::from_slice::<Vec<Rule>>(&data) {
                let n = rules.iter().filter(|r| !r.process.is_empty()).count();
                if n > 0 {
                    warnings.push(format!(
                        "firewall.json contains {} process-scoped rule(s); process attribution is best-effort on the userspace proxy and unresolved block rules fail closed",
                        n
                    ));
                }
            }
        }
        if let Some(data) = self.read_optional("vpn-fail-closed")? {
            if String::from_utf8_lossy(&data).trim() == "1" && !cfg!(target_os = "macos") {
                warnings.push(
                    "vpn-fail-closed preference is set but VPN fail-closed protection is macOS-only and not available in this build".to_string(),
                );
            } else if String::from_utf8_lossy(&data).trim() == "1" {
                warnings.push(
                    "vpn-fail-closed preference is preserved, but the TUN fail-closed driver is not implemented in this Rust 1.18 build; VPN mode fails closed instead of pretending to protect"
                        .to_string(),
                );
            }
        }
        let migrated = !marker_matches;
        // Only write the migration marker when all present files validated.
        // A corrupt file is never modified and the marker is not advanced so
        // the warning persists until the user repairs or restores it.
        for &name in &present {
            // Tighten owned legacy file modes to 0600 after the snapshot
            // exists. Content of corrupt originals is never modified.
            match secure_sensitive_file(&self.path(name), true) {
                Ok(_) => {}
                Err(e) => warnings.push(format!("{}: {}", self.path(name).display(), e)),
            }
        }
        if corruptions.is_empty() {
            if !marker_matches {
                let marker = serde_json::json!({
                    "version": STORE_VERSION,
                    "migrated_at": now_rfc3339(),
                    "source_hash": source_hash,
                    "files": present,
                    "backup_dir": backup_dir,
                });
                let bytes = go_json_pretty(&marker).map_err(other_io)?;
                atomic_write(&marker_path, &bytes, 0o600)?;
            }
        }
        self.report = MigrationReport {
            migrated,
            backup_dir,
            files: present.iter().map(|s| s.to_string()).collect(),
            corruptions,
            warnings,
        };
        Ok(())
    }

    fn ensure_snapshot(&self, names: &[&str], source_hash: &str) -> io::Result<Option<String>> {
        let short: String = source_hash.chars().take(16).collect();
        let dir = self
            .dir
            .join("backups")
            .join(format!("migration-{}", short));
        let manifest_path = dir.join("manifest.json");
        if manifest_path.exists() {
            return Ok(Some(dir.display().to_string()));
        }
        ensure_private_dir(&self.dir.join("backups"))?;
        ensure_private_dir(&dir)?;
        let mut manifest_files = Vec::new();
        for name in names {
            let data = match self.read_optional(name)? {
                Some(d) => d,
                None => continue,
            };
            atomic_write(&dir.join(name), &data, 0o600)?;
            manifest_files.push(SnapshotFile {
                name: name.to_string(),
                size: data.len() as u64,
                sha256: sha256_hex(&data),
            });
        }
        let manifest = SnapshotManifest {
            version: STORE_VERSION.to_string(),
            created_at: now_rfc3339(),
            source_hash: source_hash.to_string(),
            files: manifest_files,
        };
        let bytes = go_json_pretty(&manifest).map_err(other_io)?;
        atomic_write(&manifest_path, &bytes, 0o600)?;
        Ok(Some(dir.display().to_string()))
    }

    pub fn backups(&self) -> io::Result<Vec<PathBuf>> {
        let base = self.dir.join("backups");
        let mut out = Vec::new();
        match fs::read_dir(&base) {
            Ok(rd) => {
                for ent in rd {
                    let ent = ent?;
                    let p = ent.path();
                    if p.is_dir() && p.join("manifest.json").is_file() {
                        out.push(p);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        out.sort();
        Ok(out)
    }

    /// Explicit recovery helper: restore one file from a snapshot directory
    /// after verifying its manifest hash. Never runs automatically.
    pub fn restore_from_backup(&self, snapshot_dir: &Path, file_name: &str) -> io::Result<()> {
        let manifest_bytes = read_sensitive(&snapshot_dir.join("manifest.json"))?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "snapshot manifest missing"))?;
        let manifest: SnapshotManifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let entry = manifest
            .files
            .iter()
            .find(|f| f.name == file_name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "file not in snapshot"))?;
        let data = read_sensitive(&snapshot_dir.join(file_name))?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "snapshot file missing"))?;
        if sha256_hex(&data) != entry.sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot file checksum mismatch",
            ));
        }
        atomic_write(&self.path(file_name), &data, 0o600)
    }

    // --- profile.txt -------------------------------------------------------

    pub fn load_profile(&self) -> Result<String, String> {
        let data = read_sensitive(&self.path("profile.txt")).map_err(|e| {
            format!(
                "profile: read {}: {}",
                self.path("profile.txt").display(),
                e
            )
        })?;
        match data {
            None => Ok(String::new()),
            Some(d) => String::from_utf8(d)
                .map(|s| s.trim().to_string())
                .map_err(|_| {
                    format!(
                        "profile: {} is not valid UTF-8",
                        self.path("profile.txt").display()
                    )
                }),
        }
    }

    pub fn save_profile(&self, links: &str) -> Result<(), String> {
        atomic_write(&self.path("profile.txt"), links.trim().as_bytes(), 0o600)
            .map_err(|e| format!("profile: save: {}", e))
    }

    // --- subscriptions.json ------------------------------------------------

    pub fn load_subscriptions(&self) -> Result<Vec<Subscription>, String> {
        let path = self.path("subscriptions.json");
        let data = read_sensitive(&path)
            .map_err(|e| format!("profile: read {}: {}", path.display(), e))?;
        let Some(d) = data else {
            return Ok(Vec::new());
        };
        let subs: Vec<Subscription> = serde_json::from_slice(&d).map_err(|e| {
            format!(
                "profile: {} is corrupt ({}); delete it to reset subscriptions (original preserved)",
                path.display(),
                e
            )
        })?;
        Ok(subs)
    }

    pub fn save_subscriptions(&self, subs: &[Subscription]) -> Result<(), String> {
        let path = self.path("subscriptions.json");
        if subs.is_empty() {
            return match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("profile: remove {}: {}", path.display(), e)),
            };
        }
        let bytes = go_json_pretty(subs)?;
        atomic_write(&path, &bytes, 0o600)
            .map_err(|e| format!("profile: save {}: {}", path.display(), e))
    }

    // --- firewall.json -----------------------------------------------------

    pub fn load_firewall_rules(&self) -> Result<Vec<Rule>, String> {
        let path = self.path("firewall.json");
        let data = read_sensitive(&path)
            .map_err(|e| format!("profile: read {}: {}", path.display(), e))?;
        let Some(d) = data else {
            return Ok(Vec::new());
        };
        let rules: Vec<Rule> = serde_json::from_slice(&d).map_err(|e| {
            format!(
                "profile: {} is corrupt ({}); delete it to reset firewall rules (original preserved)",
                path.display(),
                e
            )
        })?;
        Ok(rules)
    }

    pub fn save_firewall_rules(&self, rules: &[Rule]) -> Result<(), String> {
        let path = self.path("firewall.json");
        if rules.is_empty() {
            return match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("profile: remove {}: {}", path.display(), e)),
            };
        }
        let bytes = go_json_pretty(rules)?;
        atomic_write(&path, &bytes, 0o600)
            .map_err(|e| format!("profile: save {}: {}", path.display(), e))
    }

    // --- sysproxy.ini / flags / markers -----------------------------------

    pub fn load_sysproxy_config(&self) -> Result<Option<Vec<u8>>, String> {
        read_sensitive(&self.path("sysproxy.ini")).map_err(|e| {
            format!(
                "profile: read {}: {}",
                self.path("sysproxy.ini").display(),
                e
            )
        })
    }

    pub fn save_sysproxy_config(&self, data: &[u8]) -> Result<(), String> {
        atomic_write(&self.path("sysproxy.ini"), data, 0o600)
            .map_err(|e| format!("profile: save sysproxy.ini: {}", e))
    }

    pub fn load_vpn_fail_closed(&self) -> Result<bool, String> {
        let path = self.path("vpn-fail-closed");
        let data = read_sensitive(&path)
            .map_err(|e| format!("profile: read {}: {}", path.display(), e))?;
        match data {
            None => Ok(false),
            Some(d) => Ok(String::from_utf8_lossy(&d).trim() == "1"),
        }
    }

    pub fn save_vpn_fail_closed(&self, enabled: bool) -> Result<(), String> {
        atomic_write(
            &self.path("vpn-fail-closed"),
            if enabled { b"1" } else { b"0" },
            0o600,
        )
        .map_err(|e| format!("profile: save vpn-fail-closed: {}", e))
    }

    pub fn load_autostart_mode(&self) -> Result<String, String> {
        let path = self.path("autostart-mode.txt");
        let data = read_sensitive(&path)
            .map_err(|e| format!("profile: read {}: {}", path.display(), e))?;
        match data {
            None => Ok("off".into()),
            Some(d) => {
                let s = String::from_utf8_lossy(&d).trim().to_string();
                if s.is_empty() {
                    Ok("off".into())
                } else if matches!(s.as_str(), "off" | "proxy" | "vpn") {
                    Ok(s)
                } else {
                    Err(format!(
                        "profile: {} is corrupt (unknown mode {:?}); original preserved",
                        path.display(),
                        s
                    ))
                }
            }
        }
    }

    pub fn save_autostart_mode(&self, mode: &str) -> Result<(), String> {
        if !matches!(mode, "off" | "proxy" | "vpn") {
            return Err(format!(
                "unknown autostart mode {:?} (want off, proxy, or vpn)",
                mode
            ));
        }
        atomic_write(&self.path("autostart-mode.txt"), mode.as_bytes(), 0o600)
            .map_err(|e| format!("profile: save autostart-mode.txt: {}", e))
    }

    pub fn has_seen_intro(&self) -> bool {
        file_exists(&self.path("intro-shown"))
    }

    pub fn mark_intro_seen(&self) -> Result<(), String> {
        atomic_write(&self.path("intro-shown"), b"1", 0o600)
            .map_err(|e| format!("profile: save intro-shown: {}", e))
    }

    // --- new secure state --------------------------------------------------

    pub fn load_settings(&self) -> Result<Option<Settings>, String> {
        let path = self.path("settings.json");
        let data = read_sensitive(&path)
            .map_err(|e| format!("profile: read {}: {}", path.display(), e))?;
        let Some(d) = data else { return Ok(None) };
        let s: Settings = serde_json::from_slice(&d).map_err(|e| {
            format!(
                "profile: {} is corrupt ({}); original preserved",
                path.display(),
                e
            )
        })?;
        s.validate().map_err(|e| {
            format!(
                "profile: {} is corrupt ({}); original preserved",
                path.display(),
                e
            )
        })?;
        Ok(Some(s))
    }

    pub fn save_settings(&self, s: &Settings) -> Result<(), String> {
        let bytes = go_json_pretty(s)?;
        atomic_write(&self.path("settings.json"), &bytes, 0o600)
            .map_err(|e| format!("profile: save settings.json: {}", e))
    }

    pub fn load_state(&self) -> Result<StateDoc, String> {
        let path = self.path("state.json");
        let data = read_sensitive(&path)
            .map_err(|e| format!("profile: read {}: {}", path.display(), e))?;
        let Some(d) = data else {
            return Ok(StateDoc::default());
        };
        let s: StateDoc = serde_json::from_slice(&d).map_err(|e| {
            format!(
                "profile: {} is corrupt ({}); original preserved",
                path.display(),
                e
            )
        })?;
        validate_state_doc(&s).map_err(|e| {
            format!(
                "profile: {} is corrupt ({}); original preserved",
                path.display(),
                e
            )
        })?;
        Ok(s)
    }

    pub fn save_state(&self, s: &StateDoc) -> Result<(), String> {
        let bytes = go_json_pretty(s)?;
        atomic_write(&self.path("state.json"), &bytes, 0o600)
            .map_err(|e| format!("profile: save state.json: {}", e))
    }

    /// Create a fresh random ID for a firewall rule (same 128-bit hex shape as
    /// v1.17.0's randomHex).
    pub fn new_rule_id() -> String {
        random_hex(16)
    }

    pub fn unknown_field_names(value: &Value) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(obj) = value.as_object() {
            for k in obj.keys() {
                keys.push(k.clone());
            }
        }
        keys.sort();
        keys
    }
}

fn validate_state_doc(s: &StateDoc) -> Result<(), String> {
    if !s.active_mode.is_empty() && !matches!(s.active_mode.as_str(), "off" | "proxy" | "vpn") {
        return Err(format!("unknown active_mode {:?}", s.active_mode));
    }
    if !s.selected_proxy.is_empty()
        && s.selected_proxy != "auto"
        && !s
            .selected_proxy
            .strip_prefix("proxy-")
            .map(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(false)
    {
        return Err(format!("invalid selected_proxy {:?}", s.selected_proxy));
    }
    Ok(())
}

pub fn validate_sub_url(raw: &str) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty subscription URL".into());
    }
    let u =
        url::Url::parse(raw).map_err(|e| format!("invalid subscription URL {:?}: {}", raw, e))?;
    match u.scheme().to_ascii_lowercase().as_str() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "subscription URL must be http(s), got {:?} — a share link ({}://…) is a key, add it with KEYS-ADD instead",
                other, other
            ));
        }
    }
    if u.host_str().map(|h| h.is_empty()).unwrap_or(true) {
        return Err(format!("subscription URL {:?} has no host", raw));
    }
    Ok(())
}

fn other_io(e: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// Parse `settings.json`-style flattened unknown fields helper used in tests.
pub fn flatten_unknown(input: &str) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(input) {
        for (k, v) in map {
            out.insert(k, v);
        }
    }
    out
}
