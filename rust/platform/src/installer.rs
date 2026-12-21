use crate::files::{
    FILE_MODE, MAX_STATE_BYTES, PUBLIC_FILE_MODE, atomic_write, ensure_private_dir, read_limited,
    remove_if_exists, safe_component,
};
use crate::netstate::TargetOs;
use crate::startup::{LINUX_UNIT_MARKER, linux_systemd_unit_content};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};

pub const APP_BUNDLE_ID: &str = "com.singctl.proxy";
pub const APP_MANAGED_KEY: &str = "SingctlManaged";
pub const DESKTOP_MARKER: &str = "X-Singctl-Managed=true";

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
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

fn hash_file(path: &Path) -> Result<String, String> {
    let data = fs::read(path).map_err(|e| format!("installer: read {}: {e}", path.display()))?;
    Ok(sha256_hex(&data))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn desktop_quote(arg: &str) -> String {
    let needs = arg.is_empty()
        || arg.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '\\'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '$'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                )
        });
    if !needs {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn validate_version(version: &str) -> Result<(), String> {
    if version.trim().is_empty()
        || version.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '&' | '"' | '\'')
        })
    {
        return Err(format!("installer: invalid version string {version:?}"));
    }
    Ok(())
}

pub fn mac_info_plist(version: &str) -> Result<String, String> {
    validate_version(version)?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<!-- singctl-managed application bundle -->\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>CFBundleIdentifier</key>\n\
    <string>{APP_BUNDLE_ID}</string>\n\
    <key>CFBundleName</key>\n\
    <string>Singctl</string>\n\
    <key>CFBundleDisplayName</key>\n\
    <string>Singctl</string>\n\
    <key>CFBundleExecutable</key>\n\
    <string>singctl</string>\n\
    <key>CFBundlePackageType</key>\n\
    <string>APPL</string>\n\
    <key>CFBundleVersion</key>\n\
    <string>{v}</string>\n\
    <key>CFBundleShortVersionString</key>\n\
    <string>{v}</string>\n\
    <key>LSMinimumSystemVersion</key>\n\
    <string>12.0</string>\n\
    <key>NSHighResolutionCapable</key>\n\
    <true/>\n\
    <key>{APP_MANAGED_KEY}</key>\n\
    <true/>\n\
    <key>LSEnvironment</key>\n\
    <dict>\n\
        <key>SINGCTL_GUI_LAUNCH</key>\n\
        <string>1</string>\n\
    </dict>\n\
</dict>\n\
</plist>\n",
        v = xml_escape(version)
    ))
}

pub fn linux_desktop_entry(bin: &Path) -> Result<String, String> {
    let bin_s = bin
        .to_str()
        .ok_or_else(|| "installer: binary path is not UTF-8".to_string())?;
    if bin_s.contains('\n') || bin_s.contains('\0') {
        return Err("installer: invalid binary path".to_string());
    }
    Ok(format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=Singctl\n\
Comment=Singctl proxy and VPN\n\
Exec={exec} gui\n\
Terminal=false\n\
Categories=Network;Utility;\n\
StartupNotify=true\n\
{DESKTOP_MARKER}\n",
        exec = desktop_quote(bin_s)
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitKind {
    AppDir,
    File,
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledUnit {
    pub rel: String,
    pub kind: UnitKind,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub link_target: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallState {
    pub root: String,
    pub os: String,
    pub version: String,
    pub source_sha256: String,
    pub units: Vec<InstalledUnit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub os: TargetOs,
    pub version: String,
    pub root: PathBuf,
    pub state_path: PathBuf,
    pub units: Vec<InstalledUnit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallReport {
    pub removed: Vec<String>,
    pub state_removed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    pub restored: Vec<String>,
    pub removed_new: Vec<String>,
}

struct InstallLock {
    file: File,
}

impl InstallLock {
    fn acquire(config_dir: &Path) -> Result<Self, String> {
        ensure_private_dir(config_dir)?;
        let path = config_dir.join("install.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(FILE_MODE)
            .open(&path)
            .map_err(|e| format!("installer: open lock {}: {e}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                return Err(format!(
                    "installer: another install/update transaction holds the lock {}",
                    path.display()
                ));
            }
            return Err(format!("installer: lock {}: {err}", path.display()));
        }
        Ok(Self { file })
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn check_free_space(root: &Path, needed: u128) -> Result<(), String> {
    use std::ffi::CString;
    let c = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| "installer: root path contains NUL".to_string())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(format!(
            "installer: statvfs {}: {}",
            root.display(),
            io::Error::last_os_error()
        ));
    }
    let free = (st.f_bavail as u128).saturating_mul(st.f_frsize as u128);
    if free < needed {
        return Err(format!(
            "installer: insufficient free space in {}: need {} bytes, have {} bytes",
            root.display(),
            needed,
            free
        ));
    }
    Ok(())
}

fn validate_root(root: &Path) -> Result<PathBuf, String> {
    if !root.is_absolute() {
        return Err(format!(
            "installer: target root must be absolute (got {})",
            root.display()
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(root) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "installer: refusing symlinked target root {}",
                root.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "installer: target root {} is not a directory",
                root.display()
            ));
        }
    } else {
        fs::create_dir_all(root)
            .map_err(|e| format!("installer: create target root {}: {e}", root.display()))?;
    }
    let canon = fs::canonicalize(root)
        .map_err(|e| format!("installer: canonicalize root {}: {e}", root.display()))?;
    Ok(canon)
}

fn ensure_safe_parent(root: &Path, parent: &Path) -> Result<(), String> {
    let rel = parent
        .strip_prefix(root)
        .map_err(|_| format!("installer: path {} escapes root", parent.display()))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => cur.push(c),
            _ => return Err(format!("installer: unsafe path {}", parent.display())),
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "installer: refusing symlinked directory component {}",
                        cur.display()
                    ));
                }
                if !meta.is_dir() {
                    return Err(format!(
                        "installer: path component {} is not a directory",
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&cur)
                    .map_err(|e| format!("installer: create directory {}: {e}", cur.display()))?;
            }
            Err(e) => return Err(format!("installer: stat {}: {e}", cur.display())),
        }
    }
    Ok(())
}

fn unique_dir(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let p = parent.join(format!(
            "{}{}.{}",
            prefix,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&p) {
            Ok(()) => {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("installer: chmod {}: {e}", p.display()))?;
                return Ok(p);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "installer: create staging dir {}: {e}",
                    p.display()
                ));
            }
        }
    }
    Err("installer: could not allocate unique staging directory".to_string())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JournalUnit {
    rel: String,
    kind: UnitKind,
    existed: bool,
    new_sha256: Option<String>,
    new_link_target: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct InstallJournal {
    root: String,
    config_dir: String,
    backup_dir: String,
    stage_dir: String,
    state_existed: bool,
    units: Vec<JournalUnit>,
}

pub struct Installer {
    root: PathBuf,
    config_dir: PathBuf,
    source_bin: PathBuf,
    os: TargetOs,
    version: String,
}

impl Installer {
    pub fn new(
        root: impl Into<PathBuf>,
        config_dir: impl Into<PathBuf>,
        source_bin: impl Into<PathBuf>,
        os: TargetOs,
        version: impl Into<String>,
    ) -> Self {
        Self {
            root: root.into(),
            config_dir: config_dir.into(),
            source_bin: source_bin.into(),
            os,
            version: version.into(),
        }
    }

    fn state_path(&self) -> PathBuf {
        self.config_dir.join("install-state.json")
    }

    fn journal_path(&self) -> PathBuf {
        self.config_dir.join("install-journal.json")
    }

    fn validate_source(&self) -> Result<Vec<u8>, String> {
        validate_version(&self.version)?;
        let meta = fs::symlink_metadata(&self.source_bin).map_err(|e| {
            format!(
                "installer: source binary {}: {e}",
                self.source_bin.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "installer: refusing symlinked source binary {}",
                self.source_bin.display()
            ));
        }
        if !meta.is_file() {
            return Err(format!(
                "installer: source binary {} is not a regular file",
                self.source_bin.display()
            ));
        }
        if meta.len() == 0 {
            return Err("installer: source binary is empty".to_string());
        }
        if meta.len() > 512 * 1024 * 1024 {
            return Err("installer: source binary exceeds 512 MiB safety limit".to_string());
        }
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "installer: source binary {} is not executable",
                self.source_bin.display()
            ));
        }
        fs::read(&self.source_bin).map_err(|e| {
            format!(
                "installer: read source binary {}: {e}",
                self.source_bin.display()
            )
        })
    }

    fn planned_units(&self, root: &Path, source_sha: &str) -> Result<Vec<InstalledUnit>, String> {
        match self.os {
            TargetOs::MacOs => {
                let app_rel = "Applications/Singctl.app".to_string();
                let link_target = root
                    .join(&app_rel)
                    .join("Contents")
                    .join("MacOS")
                    .join("singctl");
                Ok(vec![
                    InstalledUnit {
                        rel: app_rel,
                        kind: UnitKind::AppDir,
                        sha256: Some(source_sha.to_string()),
                        link_target: None,
                    },
                    InstalledUnit {
                        rel: ".local/bin/singctl".to_string(),
                        kind: UnitKind::Symlink,
                        sha256: None,
                        link_target: Some(link_target.to_string_lossy().into_owned()),
                    },
                ])
            }
            TargetOs::Linux => Ok(vec![
                InstalledUnit {
                    rel: ".local/bin/singctl".to_string(),
                    kind: UnitKind::File,
                    sha256: Some(source_sha.to_string()),
                    link_target: None,
                },
                InstalledUnit {
                    rel: ".local/share/applications/singctl.desktop".to_string(),
                    kind: UnitKind::File,
                    sha256: None,
                    link_target: None,
                },
                InstalledUnit {
                    rel: ".config/systemd/user/com.singctl.proxy.service".to_string(),
                    kind: UnitKind::File,
                    sha256: None,
                    link_target: None,
                },
            ]),
        }
    }

    fn build_stage(
        &self,
        root: &Path,
        stage: &Path,
        source: &[u8],
        source_sha: &str,
    ) -> Result<Vec<InstalledUnit>, String> {
        let mut units = self.planned_units(root, source_sha)?;
        match self.os {
            TargetOs::MacOs => {
                let app = stage.join("Applications").join("Singctl.app");
                let macos_dir = app.join("Contents").join("MacOS");
                fs::create_dir_all(&macos_dir).map_err(|e| {
                    format!(
                        "installer: create staged app dir {}: {e}",
                        macos_dir.display()
                    )
                })?;
                let exe = macos_dir.join("singctl");
                fs::write(&exe, source)
                    .map_err(|e| format!("installer: stage binary {}: {e}", exe.display()))?;
                fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("installer: chmod staged binary: {e}"))?;
                let plist = app.join("Contents").join("Info.plist");
                let plist_data = mac_info_plist(&self.version)?;
                fs::write(&plist, plist_data)
                    .map_err(|e| format!("installer: stage Info.plist: {e}"))?;
                fs::set_permissions(&plist, fs::Permissions::from_mode(PUBLIC_FILE_MODE))
                    .map_err(|e| format!("installer: chmod Info.plist: {e}"))?;
                let pkginfo = app.join("Contents").join("PkgInfo");
                fs::write(&pkginfo, b"APPL????")
                    .map_err(|e| format!("installer: stage PkgInfo: {e}"))?;
            }
            TargetOs::Linux => {
                let bin_final = root.join(".local/bin/singctl");
                let bin = stage.join("bin").join("singctl");
                if let Some(parent) = bin.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("installer: create stage bin dir: {e}"))?;
                }
                fs::write(&bin, source).map_err(|e| format!("installer: stage binary: {e}"))?;
                fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("installer: chmod staged binary: {e}"))?;
                let desktop = linux_desktop_entry(&bin_final)?;
                let desktop_path = stage.join("singctl.desktop");
                fs::write(&desktop_path, desktop)
                    .map_err(|e| format!("installer: stage desktop entry: {e}"))?;
                fs::set_permissions(&desktop_path, fs::Permissions::from_mode(PUBLIC_FILE_MODE))
                    .map_err(|e| format!("installer: chmod desktop entry: {e}"))?;
                let unit = linux_systemd_unit_content(&bin_final, &self.config_dir)?;
                let unit_path = stage.join("com.singctl.proxy.service");
                fs::write(&unit_path, unit)
                    .map_err(|e| format!("installer: stage systemd unit: {e}"))?;
                fs::set_permissions(&unit_path, fs::Permissions::from_mode(PUBLIC_FILE_MODE))
                    .map_err(|e| format!("installer: chmod systemd unit: {e}"))?;
            }
        }
        // Fill recorded sha256 for all generated files from the staged bytes
        // so uninstall can verify exactly what we installed.
        for u in &mut units {
            if u.sha256.is_some() || u.kind == UnitKind::Symlink {
                continue;
            }
            match (self.os, u.rel.as_str()) {
                (TargetOs::MacOs, "Applications/Singctl.app") => {
                    u.sha256 = Some(source_sha.to_string());
                }
                (TargetOs::Linux, ".local/bin/singctl") => {
                    u.sha256 = Some(source_sha.to_string());
                }
                (TargetOs::Linux, rel) => {
                    let staged = match rel {
                        ".local/share/applications/singctl.desktop" => {
                            stage.join("singctl.desktop")
                        }
                        ".config/systemd/user/com.singctl.proxy.service" => {
                            stage.join("com.singctl.proxy.service")
                        }
                        _ => stage.join(rel),
                    };
                    u.sha256 = Some(hash_file(&staged)?);
                }
                _ => {}
            }
        }
        Ok(units)
    }

    pub fn plan(&self) -> Result<(String, Vec<InstalledUnit>), String> {
        let source = self.validate_source()?;
        let root = validate_root(&self.root)?;
        let sha = sha256_hex(&source);
        let units = self.planned_units(&root, &sha)?;
        Ok((sha, units))
    }

    pub fn install(&self) -> Result<InstallReport, String> {
        let tx = self.begin()?;
        tx.commit()
    }

    /// Begin a reversible staged install. Applies and verifies the staged
    /// units but keeps the backup and journal until commit(); dropping without
    /// commit rolls back. Used by the updater to fill the rollback window.
    pub fn begin(&self) -> Result<InstallTransaction, String> {
        let lock = InstallLock::acquire(&self.config_dir)?;
        let source = self.validate_source()?;
        let source_sha = sha256_hex(&source);
        let root = validate_root(&self.root)?;
        validate_root(&self.root)?;
        let units = self.planned_units(&root, &source_sha)?;

        // Preflight all target paths before touching anything: no symlinked
        // ancestors and no unknown directory where a file unit is expected.
        for u in &units {
            let rel = safe_component(&u.rel)?;
            let target = root.join(&rel);
            if let Some(parent) = target.parent() {
                ensure_safe_parent(&root, parent)?;
            }
            if let Ok(meta) = fs::symlink_metadata(&target) {
                match u.kind {
                    UnitKind::AppDir => {
                        if !meta.is_dir() && !meta.file_type().is_symlink() {
                            return Err(format!(
                                "installer: target {} exists and is not a directory/symlink",
                                target.display()
                            ));
                        }
                    }
                    _ => {
                        if meta.is_dir() && !meta.file_type().is_symlink() {
                            return Err(format!(
                                "installer: target {} is a directory; refusing to replace",
                                target.display()
                            ));
                        }
                    }
                }
            }
        }
        let needed = (source.len() as u128)
            .saturating_mul(2)
            .saturating_add(2 * 1024 * 1024);
        check_free_space(&root, needed)?;

        let stage = unique_dir(&root, ".singctl-stage-")?;
        let backup = match unique_dir(&root, ".singctl-backup-") {
            Ok(b) => b,
            Err(e) => {
                let _ = fs::remove_dir_all(&stage);
                return Err(e);
            }
        };
        let prepared = (|| -> Result<Vec<InstalledUnit>, String> {
            let units = self.build_stage(&root, &stage, &source, &source_sha)?;
            // Verify staged binary content matches source hash before moving.
            let staged_bin = match self.os {
                TargetOs::MacOs => stage
                    .join("Applications")
                    .join("Singctl.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("singctl"),
                TargetOs::Linux => stage.join("bin").join("singctl"),
            };
            let staged_sha = hash_file(&staged_bin)?;
            if staged_sha != source_sha {
                return Err(format!(
                    "installer: staged binary checksum mismatch (expected {source_sha}, got {staged_sha})"
                ));
            }
            Ok(units)
        })();
        let units = match prepared {
            Ok(u) => u,
            Err(e) => {
                let _ = fs::remove_dir_all(&stage);
                let _ = fs::remove_dir_all(&backup);
                return Err(e);
            }
        };

        let state_path = self.state_path();
        let previous_state = read_limited(&state_path, MAX_STATE_BYTES)?;
        let state_existed = previous_state.is_some();
        if let Some(prev) = previous_state.as_ref() {
            fs::write(backup.join("_install-state.json"), prev)
                .map_err(|e| format!("installer: backup install state: {e}"))?;
        }
        let mut journal_units = Vec::new();
        for u in &units {
            let target = root.join(&u.rel);
            let existed = fs::symlink_metadata(&target).is_ok();
            journal_units.push(JournalUnit {
                rel: u.rel.clone(),
                kind: u.kind,
                existed,
                new_sha256: u.sha256.clone(),
                new_link_target: u.link_target.clone(),
            });
        }
        let journal = InstallJournal {
            root: root.to_string_lossy().into_owned(),
            config_dir: self.config_dir.to_string_lossy().into_owned(),
            backup_dir: backup.to_string_lossy().into_owned(),
            stage_dir: stage.to_string_lossy().into_owned(),
            state_existed,
            units: journal_units,
        };
        ensure_private_dir(&self.config_dir)?;
        let journal_bytes = serde_json::to_vec_pretty(&journal)
            .map_err(|e| format!("installer: marshal install journal: {e}"))?;
        atomic_write(&self.journal_path(), &journal_bytes, FILE_MODE)?;

        let mut tx = InstallTransaction {
            root: root.clone(),
            backup,
            stage,
            journal: journal.clone(),
            journal_path: self.journal_path(),
            state_path,
            os: self.os,
            version: self.version.clone(),
            units: units.clone(),
            source_sha256: source_sha.clone(),
            finished: false,
            lock: Some(lock),
        };
        if let Err(e) = tx.apply() {
            let rb = tx.rollback_internal();
            return Err(match rb {
                Ok(()) => e,
                Err(re) => format!("{e}; rollback failed: {re}"),
            });
        }
        if let Err(e) = tx.verify_installed_source() {
            let rb = tx.rollback_internal();
            return Err(match rb {
                Ok(()) => e,
                Err(re) => format!("{e}; rollback failed: {re}"),
            });
        }
        Ok(tx)
    }

    pub fn uninstall(&self) -> Result<UninstallReport, String> {
        let _lock = InstallLock::acquire(&self.config_dir)?;
        let root = validate_root(&self.root)?;
        let state_path = self.state_path();
        let bytes = read_limited(&state_path, MAX_STATE_BYTES)?.ok_or_else(|| {
            format!(
                "installer: no installation state at {}; refusing to remove files without ownership evidence",
                state_path.display()
            )
        })?;
        let state: InstallState = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "installer: corrupt installation state {}: {e}; refusing to uninstall",
                state_path.display()
            )
        })?;
        if state.root != root.to_string_lossy() {
            return Err(format!(
                "installer: installation state root {} does not match target root {}",
                state.root,
                root.display()
            ));
        }
        if state.os != self.os.as_str() {
            return Err(format!(
                "installer: installation state OS {} does not match {}",
                state.os,
                self.os.as_str()
            ));
        }
        // Pre-validate every unit; refuse all if any target is foreign/changed.
        for u in &state.units {
            let rel = safe_component(&u.rel)?;
            let target = root.join(&rel);
            match u.kind {
                UnitKind::AppDir => {
                    let meta = fs::symlink_metadata(&target).map_err(|e| {
                        format!(
                            "installer: uninstall refused: installed app {} is missing ({e})",
                            target.display()
                        )
                    })?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(format!(
                            "installer: uninstall refused: {} is no longer a managed app directory",
                            target.display()
                        ));
                    }
                    let plist = target.join("Contents").join("Info.plist");
                    let plist_text = fs::read_to_string(&plist).map_err(|e| {
                        format!(
                            "installer: uninstall refused: cannot read {}: {e}",
                            plist.display()
                        )
                    })?;
                    if !plist_text.contains(APP_MANAGED_KEY) || !plist_text.contains(APP_BUNDLE_ID)
                    {
                        return Err(format!(
                            "installer: uninstall refused: {} is not a singctl-managed bundle",
                            target.display()
                        ));
                    }
                    let exe = target.join("Contents").join("MacOS").join("singctl");
                    let got = hash_file(&exe)?;
                    if u.sha256.as_deref() != Some(got.as_str()) {
                        return Err(format!(
                            "installer: uninstall refused: {} was modified since install",
                            exe.display()
                        ));
                    }
                }
                UnitKind::File => {
                    let meta = fs::symlink_metadata(&target).map_err(|e| {
                        format!(
                            "installer: uninstall refused: installed file {} is missing ({e})",
                            target.display()
                        )
                    })?;
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(format!(
                            "installer: uninstall refused: {} is not a regular installed file",
                            target.display()
                        ));
                    }
                    if u.rel.ends_with(".desktop") {
                        let text = fs::read_to_string(&target).map_err(|e| {
                            format!(
                                "installer: uninstall refused: read {}: {e}",
                                target.display()
                            )
                        })?;
                        if !text.contains(DESKTOP_MARKER) {
                            return Err(format!(
                                "installer: uninstall refused: {} is not singctl-managed",
                                target.display()
                            ));
                        }
                    }
                    if u.rel.ends_with(".service") {
                        let text = fs::read_to_string(&target).map_err(|e| {
                            format!(
                                "installer: uninstall refused: read {}: {e}",
                                target.display()
                            )
                        })?;
                        if !text.contains(LINUX_UNIT_MARKER) {
                            return Err(format!(
                                "installer: uninstall refused: {} is not singctl-managed",
                                target.display()
                            ));
                        }
                    }
                    let got = hash_file(&target)?;
                    if u.sha256.as_deref() != Some(got.as_str()) {
                        return Err(format!(
                            "installer: uninstall refused: {} was modified since install",
                            target.display()
                        ));
                    }
                }
                UnitKind::Symlink => {
                    let meta = fs::symlink_metadata(&target).map_err(|e| {
                        format!(
                            "installer: uninstall refused: installed CLI link {} is missing ({e})",
                            target.display()
                        )
                    })?;
                    if !meta.file_type().is_symlink() {
                        return Err(format!(
                            "installer: uninstall refused: {} is not a symlink",
                            target.display()
                        ));
                    }
                    let link = fs::read_link(&target)
                        .map_err(|e| format!("installer: readlink {}: {e}", target.display()))?;
                    if Some(link.to_string_lossy().into_owned()) != u.link_target {
                        return Err(format!(
                            "installer: uninstall refused: CLI symlink {} points to another target",
                            target.display()
                        ));
                    }
                }
            }
        }
        let mut removed = Vec::new();
        for u in state.units.iter().rev() {
            let rel = safe_component(&u.rel)?;
            let target = root.join(&rel);
            match u.kind {
                UnitKind::AppDir => fs::remove_dir_all(&target)
                    .map_err(|e| format!("installer: remove {}: {e}", target.display()))?,
                _ => fs::remove_file(&target)
                    .map_err(|e| format!("installer: remove {}: {e}", target.display()))?,
            }
            removed.push(u.rel.clone());
        }
        remove_if_exists(&state_path)?;
        Ok(UninstallReport {
            removed,
            state_removed: true,
        })
    }

    /// Crash recovery for an interrupted transaction recorded in the config
    /// dir journal. Rolls back to the backup before any new install proceeds.
    pub fn recover_pending(&self) -> Result<Option<RecoveryReport>, String> {
        let _lock = InstallLock::acquire(&self.config_dir)?;
        let path = self.journal_path();
        let Some(bytes) = read_limited(&path, MAX_STATE_BYTES)? else {
            return Ok(None);
        };
        let journal: InstallJournal = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "installer: corrupt install journal {}: {e}; inspect manually",
                path.display()
            )
        })?;
        let root = validate_root(&self.root)?;
        if journal.root != root.to_string_lossy() {
            return Err(format!(
                "installer: install journal root {} does not match target root {}",
                journal.root,
                root.display()
            ));
        }
        if journal.config_dir != self.config_dir.to_string_lossy() {
            return Err(format!(
                "installer: install journal config dir {} does not match {}",
                journal.config_dir,
                self.config_dir.display()
            ));
        }
        let report = rollback_journal(&journal)?;
        remove_if_exists(&path)?;
        let backup = PathBuf::from(&journal.backup_dir);
        let _ = fs::remove_dir_all(&backup);
        Ok(Some(report))
    }
}

pub struct InstallTransaction {
    root: PathBuf,
    backup: PathBuf,
    stage: PathBuf,
    journal: InstallJournal,
    journal_path: PathBuf,
    state_path: PathBuf,
    os: TargetOs,
    version: String,
    units: Vec<InstalledUnit>,
    source_sha256: String,
    finished: bool,
    lock: Option<InstallLock>,
}

impl std::fmt::Debug for InstallTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallTransaction")
            .field("root", &self.root)
            .field("version", &self.version)
            .field("finished", &self.finished)
            .finish()
    }
}

impl InstallTransaction {
    fn apply(&mut self) -> Result<(), String> {
        // Back up and install each unit atomically on the same filesystem.
        for (u, ju) in self.units.iter().zip(self.journal.units.iter()) {
            let rel = safe_component(&u.rel)?;
            let target = self.root.join(&rel);
            if let Some(parent) = target.parent() {
                ensure_safe_parent(&self.root, parent)?;
            }
            if ju.existed {
                let bak = self.backup.join(&rel);
                if let Some(parent) = bak.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("installer: create backup dir: {e}"))?;
                }
                fs::rename(&target, &bak).map_err(|e| {
                    format!(
                        "installer: move existing {} to backup: {e}",
                        target.display()
                    )
                })?;
            }
            match u.kind {
                UnitKind::Symlink => {
                    let link_target = u
                        .link_target
                        .as_deref()
                        .ok_or_else(|| "installer: missing symlink target".to_string())?;
                    let tmp = target
                        .parent()
                        .unwrap()
                        .join(format!(".singctl-link-{}", std::process::id()));
                    let _ = fs::remove_file(&tmp);
                    std::os::unix::fs::symlink(link_target, &tmp)
                        .map_err(|e| format!("installer: create CLI symlink: {e}"))?;
                    fs::rename(&tmp, &target).map_err(|e| {
                        let _ = fs::remove_file(&tmp);
                        format!("installer: install CLI symlink {}: {e}", target.display())
                    })?;
                }
                _ => {
                    let src = self.stage_path(u);
                    fs::rename(&src, &target).map_err(|e| {
                        format!(
                            "installer: move staged {} -> {}: {e}",
                            src.display(),
                            target.display()
                        )
                    })?;
                }
            }
        }
        Ok(())
    }

    fn stage_path(&self, u: &InstalledUnit) -> PathBuf {
        // Return the path where Installer::build_stage placed this unit.
        match self.os {
            TargetOs::MacOs => match u.kind {
                UnitKind::AppDir => self.stage.join("Applications").join("Singctl.app"),
                _ => self.stage.join(&u.rel),
            },
            TargetOs::Linux => match u.rel.as_str() {
                ".local/bin/singctl" => self.stage.join("bin").join("singctl"),
                ".local/share/applications/singctl.desktop" => self.stage.join("singctl.desktop"),
                ".config/systemd/user/com.singctl.proxy.service" => {
                    self.stage.join("com.singctl.proxy.service")
                }
                _ => self.stage.join(&u.rel),
            },
        }
    }

    fn verify_installed_source(&self) -> Result<(), String> {
        match self.os {
            TargetOs::MacOs => {
                let app = self.root.join("Applications/Singctl.app");
                let exe = app.join("Contents/MacOS/singctl");
                let got = hash_file(&exe)?;
                if got != self.source_sha256 {
                    return Err(format!(
                        "installer: installed executable checksum mismatch at {}",
                        exe.display()
                    ));
                }
                let meta = fs::symlink_metadata(&exe)
                    .map_err(|e| format!("installer: stat installed exe: {e}"))?;
                if meta.permissions().mode() & 0o111 == 0 {
                    return Err("installer: installed executable is not executable".to_string());
                }
                let plist = fs::read_to_string(app.join("Contents/Info.plist"))
                    .map_err(|e| format!("installer: verify Info.plist: {e}"))?;
                if !plist.contains(APP_BUNDLE_ID)
                    || !plist.contains(APP_MANAGED_KEY)
                    || !plist.contains(&self.version)
                {
                    return Err("installer: installed Info.plist failed verification".to_string());
                }
                let link = self.root.join(".local/bin/singctl");
                let meta = fs::symlink_metadata(&link)
                    .map_err(|e| format!("installer: verify CLI symlink: {e}"))?;
                if !meta.file_type().is_symlink() {
                    return Err("installer: CLI path is not a symlink".to_string());
                }
                let target = fs::read_link(&link)
                    .map_err(|e| format!("installer: read CLI symlink: {e}"))?;
                if target != exe {
                    return Err(format!(
                        "installer: CLI symlink points to {}, expected {}",
                        target.display(),
                        exe.display()
                    ));
                }
            }
            TargetOs::Linux => {
                let bin = self.root.join(".local/bin/singctl");
                let got = hash_file(&bin)?;
                if got != self.source_sha256 {
                    return Err(format!(
                        "installer: installed executable checksum mismatch at {}",
                        bin.display()
                    ));
                }
                let meta = fs::symlink_metadata(&bin)
                    .map_err(|e| format!("installer: stat installed exe: {e}"))?;
                if meta.permissions().mode() & 0o111 == 0 {
                    return Err("installer: installed executable is not executable".to_string());
                }
                let desktop =
                    fs::read_to_string(self.root.join(".local/share/applications/singctl.desktop"))
                        .map_err(|e| format!("installer: verify desktop file: {e}"))?;
                if !desktop.contains(DESKTOP_MARKER)
                    || !desktop.contains(bin.to_string_lossy().as_ref())
                    || !desktop.contains(" gui")
                {
                    return Err("installer: desktop entry failed verification".to_string());
                }
                let unit = fs::read_to_string(
                    self.root
                        .join(".config/systemd/user/com.singctl.proxy.service"),
                )
                .map_err(|e| format!("installer: verify systemd unit: {e}"))?;
                if !unit.contains(LINUX_UNIT_MARKER) || !unit.contains("--daemon") {
                    return Err("installer: user unit failed verification".to_string());
                }
            }
        }
        let state = InstallState {
            root: self.root.to_string_lossy().into_owned(),
            os: self.os.as_str().to_string(),
            version: self.version.clone(),
            source_sha256: self.source_sha256.clone(),
            units: self.units.clone(),
        };
        let data = serde_json::to_vec_pretty(&state)
            .map_err(|e| format!("installer: marshal install state: {e}"))?;
        atomic_write(&self.state_path, &data, FILE_MODE)
    }

    pub fn commit(mut self) -> Result<InstallReport, String> {
        let _ = fs::remove_dir_all(&self.backup);
        let _ = fs::remove_dir_all(&self.stage);
        remove_if_exists(&self.journal_path)?;
        self.finished = true;
        self.lock = None;
        Ok(InstallReport {
            os: self.os,
            version: self.version.clone(),
            root: self.root.clone(),
            state_path: self.state_path.clone(),
            units: self.units.clone(),
        })
    }

    fn rollback_internal(&mut self) -> Result<(), String> {
        rollback_journal(&self.journal)?;
        let _ = fs::remove_dir_all(&self.stage);
        let _ = fs::remove_dir_all(&self.backup);
        remove_if_exists(&self.journal_path)?;
        self.finished = true;
        self.lock = None;
        Ok(())
    }

    pub fn rollback(mut self) -> Result<(), String> {
        self.rollback_internal()
    }
}

impl Drop for InstallTransaction {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.rollback_internal();
        }
    }
}

fn remove_path_any(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("installer: remove {}: {e}", path.display()))
            } else {
                fs::remove_file(path)
                    .map_err(|e| format!("installer: remove {}: {e}", path.display()))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("installer: stat {}: {e}", path.display())),
    }
}

fn target_matches_planned(
    target: &Path,
    kind: UnitKind,
    new_sha: Option<&str>,
    new_link: Option<&str>,
) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("installer: stat {}: {e}", target.display())),
    };
    match kind {
        UnitKind::AppDir => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Ok(false);
            }
            let exe = target.join("Contents/MacOS/singctl");
            let plist = target.join("Contents/Info.plist");
            let Ok(ph) = hash_file(&exe) else {
                return Ok(false);
            };
            if new_sha != Some(ph.as_str()) {
                return Ok(false);
            }
            let Ok(text) = fs::read_to_string(&plist) else {
                return Ok(false);
            };
            Ok(text.contains(APP_MANAGED_KEY))
        }
        UnitKind::File => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Ok(false);
            }
            let Ok(ph) = hash_file(target) else {
                return Ok(false);
            };
            Ok(new_sha == Some(ph.as_str()))
        }
        UnitKind::Symlink => {
            if !meta.file_type().is_symlink() {
                return Ok(false);
            }
            let Ok(link) = fs::read_link(target) else {
                return Ok(false);
            };
            Ok(new_link == Some(link.to_string_lossy().as_ref()))
        }
    }
}

fn rollback_journal(journal: &InstallJournal) -> Result<RecoveryReport, String> {
    let root = PathBuf::from(&journal.root);
    let config_dir = PathBuf::from(&journal.config_dir);
    let backup = PathBuf::from(&journal.backup_dir);
    let mut removed_new = Vec::new();
    let mut restored = Vec::new();
    if !backup.exists() {
        // Crash happened during/after commit (backup already removed). Keep
        // the committed install and state; only the journal/stage remain.
        let stage = PathBuf::from(&journal.stage_dir);
        let _ = fs::remove_dir_all(&stage);
        return Ok(RecoveryReport {
            restored,
            removed_new,
        });
    }
    // Pre-validate every target/backup pair before changing anything.
    for u in &journal.units {
        let rel = safe_component(&u.rel)?;
        let target = root.join(&rel);
        let bak = backup.join(&rel);
        let bak_exists = fs::symlink_metadata(&bak).is_ok();
        let target_meta = fs::symlink_metadata(&target);
        if u.existed && bak_exists {
            if target_meta.is_ok()
                && !target_matches_planned(
                    &target,
                    u.kind,
                    u.new_sha256.as_deref(),
                    u.new_link_target.as_deref(),
                )?
            {
                return Err(format!(
                    "installer: recovery refused: {} was modified by another process; backup kept at {}",
                    target.display(),
                    backup.display()
                ));
            }
        } else if bak_exists {
            return Err(format!(
                "installer: recovery failed: unexpected backup exists for previously absent {}",
                target.display()
            ));
        } else if target_meta.is_ok()
            && !target_matches_planned(
                &target,
                u.kind,
                u.new_sha256.as_deref(),
                u.new_link_target.as_deref(),
            )?
        {
            return Err(format!(
                "installer: recovery refused: {} was modified by another process",
                target.display()
            ));
        }
    }
    // Remove installed-new units and restore backups.
    for u in &journal.units {
        let rel = safe_component(&u.rel)?;
        let target = root.join(&rel);
        let bak = backup.join(&rel);
        if u.existed {
            let bak_exists = fs::symlink_metadata(&bak).is_ok();
            if !bak_exists {
                // Old file was never moved; target remains the original.
                continue;
            }
            if fs::symlink_metadata(&target).is_ok() {
                if target_matches_planned(
                    &target,
                    u.kind,
                    u.new_sha256.as_deref(),
                    u.new_link_target.as_deref(),
                )? {
                    remove_path_any(&target)?;
                    removed_new.push(u.rel.clone());
                } else {
                    return Err(format!(
                        "installer: recovery refused: {} changed during rollback",
                        target.display()
                    ));
                }
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("installer: create parent for restore: {e}"))?;
            }
            fs::rename(&bak, &target)
                .map_err(|e| format!("installer: restore {} from backup: {e}", target.display()))?;
            restored.push(u.rel.clone());
        } else if fs::symlink_metadata(&target).is_ok()
            && target_matches_planned(
                &target,
                u.kind,
                u.new_sha256.as_deref(),
                u.new_link_target.as_deref(),
            )?
        {
            remove_path_any(&target)?;
            removed_new.push(u.rel.clone());
        }
    }
    // Restore install-state file from backup (or remove it if none existed).
    let state_path = config_dir.join("install-state.json");
    if journal.state_existed {
        let bak_state = backup.join("_install-state.json");
        let data = fs::read(&bak_state).map_err(|e| {
            format!(
                "installer: restore backed-up install state {}: {e}",
                bak_state.display()
            )
        })?;
        ensure_private_dir(&config_dir)?;
        atomic_write(&state_path, &data, FILE_MODE)?;
    } else {
        remove_if_exists(&state_path)?;
    }
    let stage = PathBuf::from(&journal.stage_dir);
    let _ = fs::remove_dir_all(&stage);
    Ok(RecoveryReport {
        restored,
        removed_new,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "singctl-installer-unit-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_bin(path: &Path, data: &[u8]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, data).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn abandon_crash(mut tx: InstallTransaction) {
        tx.finished = true;
        tx.lock = None;
        std::mem::forget(tx);
    }

    #[test]
    fn crash_recovery_restores_previous_install_and_absent_install() {
        let tmp = Tmp::new();
        let root = tmp.0.join("root");
        fs::create_dir_all(&root).unwrap();
        let config = root.join(".config/singctl");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("profile.txt"), "keep-me").unwrap();
        let src1 = tmp.0.join("src1");
        write_bin(&src1, b"v1-binary");
        let src2 = tmp.0.join("src2");
        write_bin(&src2, b"v2-binary");

        // First install v1 normally.
        Installer::new(&root, &config, &src1, TargetOs::Linux, "1.0.0")
            .install()
            .unwrap();
        let state_v1 = fs::read(config.join("install-state.json")).unwrap();
        let bin = root.join(".local/bin/singctl");
        assert_eq!(fs::read(&bin).unwrap(), b"v1-binary");

        // Crash mid-update to v2 after apply/state write (simulated by
        // forgetting the transaction without commit/rollback).
        let inst2 = Installer::new(&root, &config, &src2, TargetOs::Linux, "2.0.0");
        let tx = inst2.begin().unwrap();
        assert_eq!(fs::read(&bin).unwrap(), b"v2-binary");
        abandon_crash(tx);
        assert!(config.join("install-journal.json").exists());
        let report = inst2.recover_pending().unwrap().unwrap();
        assert_eq!(report.restored.len(), 3);
        assert_eq!(fs::read(&bin).unwrap(), b"v1-binary");
        assert_eq!(
            fs::read(config.join("install-state.json")).unwrap(),
            state_v1
        );
        assert!(!config.join("install-journal.json").exists());
        assert_eq!(fs::read(config.join("profile.txt")).unwrap(), b"keep-me");
        // Recovery is idempotent.
        assert!(inst2.recover_pending().unwrap().is_none());

        // Crash during a fresh install (no previous install) removes new units
        // and state, leaving user profiles.
        let tmp2 = Tmp::new();
        let root2 = tmp2.0.join("root");
        fs::create_dir_all(&root2).unwrap();
        let config2 = root2.join(".config/singctl");
        fs::create_dir_all(&config2).unwrap();
        fs::write(config2.join("profile.txt"), "keep-me-too").unwrap();
        let src = tmp2.0.join("src");
        write_bin(&src, b"fresh-binary");
        let inst = Installer::new(&root2, &config2, &src, TargetOs::MacOs, "1.0.0");
        let tx = inst.begin().unwrap();
        abandon_crash(tx);
        let report = inst.recover_pending().unwrap().unwrap();
        assert_eq!(report.removed_new.len(), 2);
        assert!(!root2.join("Applications/Singctl.app").exists());
        assert!(fs::symlink_metadata(root2.join(".local/bin/singctl")).is_err());
        assert!(!config2.join("install-state.json").exists());
        assert_eq!(
            fs::read(config2.join("profile.txt")).unwrap(),
            b"keep-me-too"
        );

        // Crash after backup removal (commit started): recovery keeps the new
        // install and simply clears the stale journal.
        let tx = inst2.begin().unwrap();
        let backup = tx.backup.clone();
        abandon_crash(tx);
        fs::remove_dir_all(&backup).unwrap();
        let report = inst2.recover_pending().unwrap().unwrap();
        assert!(report.restored.is_empty());
        assert_eq!(fs::read(&bin).unwrap(), b"v2-binary");
        assert!(!config.join("install-journal.json").exists());
    }

    #[test]
    fn crash_recovery_refuses_tampered_target() {
        let tmp = Tmp::new();
        let root = tmp.0.join("root");
        fs::create_dir_all(&root).unwrap();
        let config = root.join(".config/singctl");
        fs::create_dir_all(&config).unwrap();
        let src = tmp.0.join("src");
        write_bin(&src, b"binary-one");
        let inst = Installer::new(&root, &config, &src, TargetOs::Linux, "1.0.0");
        let tx = inst.begin().unwrap();
        abandon_crash(tx);
        // Tamper installed binary with foreign content before recovery.
        fs::write(root.join(".local/bin/singctl"), b"foreign-replacement").unwrap();
        let err = inst.recover_pending().unwrap_err();
        assert!(err.contains("recovery refused"), "{err}");
        assert!(config.join("install-journal.json").exists());
        // Backup retained for manual recovery.
        let backup_left = fs::read_dir(&root).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".singctl-backup-")
        });
        assert!(backup_left);
    }
}
