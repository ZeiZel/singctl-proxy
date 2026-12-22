use crate::files::{
    FILE_MODE, MAX_STATE_BYTES, PUBLIC_FILE_MODE, atomic_write, ensure_private_dir, euid,
    read_limited, reject_symlink_ancestors, remove_if_exists, require_owner_uid, safe_component,
};
use crate::neetext::{EXTENSION_BUNDLE_NAME, netext_info_plist, verify_system_extension_bundle};
use crate::netstate::TargetOs;
use crate::startup::{LINUX_UNIT_MARKER, linux_systemd_unit_content, verify_linux_unit_content};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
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
    <key>NSSystemExtensionUsageDescription</key>\n\
    <string>Singctl uses the system extension to route network traffic of applications you select through your configured proxy.</string>\n\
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_sha256: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ExtensionSource {
    Executable {
        path: PathBuf,
        team_id: Option<String>,
    },
    Bundle {
        path: PathBuf,
    },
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
    if let Ok(meta) = fs::symlink_metadata(root)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "installer: refusing symlinked target root {}",
            root.display()
        ));
    }
    reject_symlink_ancestors(root)?;
    let meta = fs::symlink_metadata(root).map_err(|e| {
        format!(
            "installer: target root {} must already exist and be owned by the installing user: {e}",
            root.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "installer: target root {} is not a regular directory",
            root.display()
        ));
    }
    require_owner_uid(root, euid())?;
    let canon = fs::canonicalize(root)
        .map_err(|e| format!("installer: canonicalize root {}: {e}", root.display()))?;
    reject_symlink_ancestors(&canon)?;
    require_owner_uid(&canon, euid())?;
    Ok(canon)
}

fn validate_config_dir(config_dir: &Path) -> Result<PathBuf, String> {
    if !config_dir.is_absolute() {
        return Err(format!(
            "installer: config directory must be absolute (got {})",
            config_dir.display()
        ));
    }
    reject_symlink_ancestors(config_dir)?;
    if let Ok(meta) = fs::symlink_metadata(config_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "installer: config directory {} is not a regular directory",
                config_dir.display()
            ));
        }
        require_owner_uid(config_dir, euid())?;
    } else {
        if let Some(parent) = config_dir.parent() {
            reject_symlink_ancestors(parent)?;
        }
        fs::create_dir_all(config_dir)
            .map_err(|e| format!("installer: create config dir {}: {e}", config_dir.display()))?;
        require_owner_uid(config_dir, euid())?;
        fs::set_permissions(config_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("installer: chmod config dir {}: {e}", config_dir.display()))?;
    }
    Ok(config_dir.to_path_buf())
}

fn verify_tree_owner(root: &Path, uid: u32) -> Result<(), String> {
    let meta = fs::symlink_metadata(root)
        .map_err(|e| format!("installer: stat {}: {e}", root.display()))?;
    if meta.uid() != uid {
        return Err(format!(
            "installer: refusing {} owned by uid {} (expected uid {})",
            root.display(),
            meta.uid(),
            uid
        ));
    }
    if meta.file_type().is_symlink() {
        return Err(format!(
            "installer: refusing symlink {} in managed tree",
            root.display()
        ));
    }
    if meta.is_dir() {
        for entry in
            fs::read_dir(root).map_err(|e| format!("installer: read {}: {e}", root.display()))?
        {
            let entry = entry.map_err(|e| format!("installer: read {}: {e}", root.display()))?;
            verify_tree_owner(&entry.path(), uid)?;
        }
    } else if !meta.is_file() {
        return Err(format!(
            "installer: unsupported special file {} in managed tree",
            root.display()
        ));
    }
    Ok(())
}

fn copy_bundle_tree(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src)
        .map_err(|e| format!("installer: stat extension source {}: {e}", src.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "installer: refusing symlink in extension bundle {}",
            src.display()
        ));
    }
    if meta.uid() != euid() {
        return Err(format!(
            "installer: extension bundle {} owned by uid {} (expected {})",
            src.display(),
            meta.uid(),
            euid()
        ));
    }
    if meta.is_dir() {
        fs::create_dir(dst).map_err(|e| format!("installer: create {}: {e}", dst.display()))?;
        fs::set_permissions(dst, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("installer: chmod {}: {e}", dst.display()))?;
        let mut entries: Vec<_> = fs::read_dir(src)
            .map_err(|e| format!("installer: read {}: {e}", src.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("installer: read {}: {e}", src.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let child_src = src.join(&name);
            let child_dst = dst.join(&name);
            copy_bundle_tree(&child_src, &child_dst)?;
        }
    } else if meta.is_file() {
        let data = fs::read(src).map_err(|e| format!("installer: read {}: {e}", src.display()))?;
        fs::write(dst, data).map_err(|e| format!("installer: write {}: {e}", dst.display()))?;
        let mode = meta.permissions().mode() & 0o777;
        fs::set_permissions(dst, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("installer: chmod {}: {e}", dst.display()))?;
    } else {
        return Err(format!(
            "installer: unsupported special file in extension bundle {}",
            src.display()
        ));
    }
    Ok(())
}

pub fn verify_linux_desktop_content(content: &str, expected_bin: &Path) -> Result<(), String> {
    if !content.contains(DESKTOP_MARKER) {
        return Err("installer: desktop entry missing managed marker".to_string());
    }
    let mut exec = None;
    let mut terminal = None;
    let mut entry_type = None;
    for line in content.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "Exec" => exec = Some(v.trim().to_string()),
                "Terminal" => terminal = Some(v.trim().to_string()),
                "Type" => entry_type = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    let expected = format!("{} gui", desktop_quote(&expected_bin.to_string_lossy()));
    if exec.as_deref() != Some(expected.as_str()) {
        return Err(format!(
            "installer: desktop Exec {:?} does not match {expected:?}",
            exec
        ));
    }
    if terminal.as_deref() != Some("false") {
        return Err("installer: desktop entry Terminal must be false".to_string());
    }
    if entry_type.as_deref() != Some("Application") {
        return Err("installer: desktop entry Type must be Application".to_string());
    }
    Ok(())
}

pub fn verify_mac_app_bundle(
    app: &Path,
    version: &str,
    expected_exe_sha: &str,
    extension_sha: Option<&str>,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(app)
        .map_err(|e| format!("installer: stat app {}: {e}", app.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "installer: app bundle {} is not a regular directory",
            app.display()
        ));
    }
    let info_path = app.join("Contents").join("Info.plist");
    let pmeta = fs::symlink_metadata(&info_path)
        .map_err(|e| format!("installer: stat {}: {e}", info_path.display()))?;
    if pmeta.file_type().is_symlink() || !pmeta.is_file() {
        return Err(format!(
            "installer: {} is not a regular file",
            info_path.display()
        ));
    }
    let value = plist::Value::from_file(&info_path)
        .map_err(|e| format!("installer: parse {}: {e}", info_path.display()))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| "installer: Info.plist root is not a dictionary".to_string())?;
    let get = |k: &str| -> Option<String> {
        dict.get(k)
            .and_then(|v| v.as_string())
            .map(|s| s.to_string())
    };
    if get("CFBundleIdentifier").as_deref() != Some(APP_BUNDLE_ID) {
        return Err("installer: app bundle identifier mismatch".to_string());
    }
    if dict.get(APP_MANAGED_KEY).and_then(|v| v.as_boolean()) != Some(true) {
        return Err("installer: app bundle is not marked singctl-managed".to_string());
    }
    if get("CFBundleExecutable").as_deref() != Some("singctl") {
        return Err("installer: app bundle executable name mismatch".to_string());
    }
    if get("CFBundleShortVersionString").as_deref() != Some(version)
        || get("CFBundleVersion").as_deref() != Some(version)
    {
        return Err("installer: app bundle version mismatch".to_string());
    }
    if get("NSSystemExtensionUsageDescription")
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        return Err(
            "installer: app Info.plist missing NSSystemExtensionUsageDescription".to_string(),
        );
    }
    let exe = app.join("Contents").join("MacOS").join("singctl");
    let emeta = fs::symlink_metadata(&exe)
        .map_err(|e| format!("installer: stat {}: {e}", exe.display()))?;
    if emeta.file_type().is_symlink() || !emeta.is_file() {
        return Err(format!(
            "installer: {} is not a regular file",
            exe.display()
        ));
    }
    if emeta.permissions().mode() & 0o111 == 0 {
        return Err(format!("installer: {} is not executable", exe.display()));
    }
    let got = hash_file(&exe)?;
    if got != expected_exe_sha {
        return Err(format!(
            "installer: installed executable checksum mismatch at {}",
            exe.display()
        ));
    }
    let ext_dir = app
        .join("Contents")
        .join("Library")
        .join("SystemExtensions")
        .join(EXTENSION_BUNDLE_NAME);
    match extension_sha {
        Some(expected) => {
            let info = verify_system_extension_bundle(&ext_dir)?;
            if info.digest != expected {
                return Err(format!(
                    "installer: system extension bundle checksum mismatch at {}",
                    ext_dir.display()
                ));
            }
        }
        None => {
            if fs::symlink_metadata(&ext_dir).is_ok() {
                return Err(format!(
                    "installer: unexpected system extension bundle {} not recorded in install state",
                    ext_dir.display()
                ));
            }
        }
    }
    Ok(())
}

fn ensure_safe_parent(root: &Path, parent: &Path) -> Result<(), String> {
    reject_symlink_ancestors(root)?;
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
                if meta.uid() != euid() {
                    return Err(format!(
                        "installer: refusing directory {} owned by uid {} (expected {})",
                        cur.display(),
                        meta.uid(),
                        euid()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(format!(
                            "installer: create directory {}: {e}",
                            cur.display()
                        ));
                    }
                }
                let meta = fs::symlink_metadata(&cur)
                    .map_err(|e| format!("installer: stat {}: {e}", cur.display()))?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!(
                        "installer: {} is not a regular directory",
                        cur.display()
                    ));
                }
                if meta.uid() != euid() {
                    return Err(format!(
                        "installer: created directory {} owned by wrong uid {}",
                        cur.display(),
                        meta.uid()
                    ));
                }
            }
            Err(e) => return Err(format!("installer: stat {}: {e}", cur.display())),
        }
    }
    Ok(())
}

fn unique_dir(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    reject_symlink_ancestors(parent)?;
    require_owner_uid(parent, euid())?;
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
                require_owner_uid(&p, euid())?;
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
    #[serde(default)]
    extension_sha256: Option<String>,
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

fn verify_state_unit(
    root: &Path,
    u: &InstalledUnit,
    require_present: bool,
) -> Result<bool, String> {
    let rel = safe_component(&u.rel)?;
    let target = root.join(&rel);
    if let Some(parent) = target.parent() {
        reject_symlink_ancestors(parent)?;
    }
    let meta = match fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if require_present {
                return Err(format!(
                    "installer: uninstall refused: installed unit {} is missing",
                    target.display()
                ));
            }
            return Ok(false);
        }
        Err(e) => return Err(format!("installer: stat {}: {e}", target.display())),
    };
    if meta.uid() != euid() {
        return Err(format!(
            "installer: refusing {} owned by uid {} (expected {})",
            target.display(),
            meta.uid(),
            euid()
        ));
    }
    match u.kind {
        UnitKind::AppDir => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "installer: uninstall refused: {} is not a managed app directory",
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
            if !plist_text.contains(APP_MANAGED_KEY) || !plist_text.contains(APP_BUNDLE_ID) {
                return Err(format!(
                    "installer: uninstall refused: {} is not a singctl-managed bundle",
                    target.display()
                ));
            }
            let exe = target.join("Contents").join("MacOS").join("singctl");
            if let Some(expected) = &u.sha256 {
                let got = hash_file(&exe)?;
                if got != *expected {
                    return Err(format!(
                        "installer: uninstall refused: {} was modified since install",
                        exe.display()
                    ));
                }
            } else {
                return Err("installer: app state is missing executable checksum".to_string());
            }
            let ext_dir = target
                .join("Contents")
                .join("Library")
                .join("SystemExtensions")
                .join(EXTENSION_BUNDLE_NAME);
            match &u.extension_sha256 {
                Some(expected) => {
                    let info = verify_system_extension_bundle(&ext_dir).map_err(|e| {
                        format!(
                            "installer: uninstall refused: system extension bundle {} is not valid: {e}",
                            ext_dir.display()
                        )
                    })?;
                    if info.digest != *expected {
                        return Err(format!(
                            "installer: uninstall refused: system extension bundle {} was modified since install",
                            ext_dir.display()
                        ));
                    }
                }
                None => {
                    if fs::symlink_metadata(&ext_dir).is_ok() {
                        return Err(format!(
                            "installer: uninstall refused: unexpected system extension bundle {} not owned by install state",
                            ext_dir.display()
                        ));
                    }
                }
            }
        }
        UnitKind::File => {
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
            let expected = u
                .sha256
                .as_ref()
                .ok_or_else(|| "installer: file state is missing checksum".to_string())?;
            let got = hash_file(&target)?;
            if got != *expected {
                return Err(format!(
                    "installer: uninstall refused: {} was modified since install",
                    target.display()
                ));
            }
        }
        UnitKind::Symlink => {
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
    Ok(true)
}

pub struct Installer {
    root: PathBuf,
    config_dir: PathBuf,
    source_bin: PathBuf,
    os: TargetOs,
    version: String,
    extension: Option<ExtensionSource>,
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
            extension: None,
        }
    }

    /// Optionally stage a native Rust Network Extension executable as
    /// `com.singctl.proxy.netext.systemextension` inside the macOS `.app`.
    /// The executable is not signed by this installer; release tooling must
    /// sign with the Network Extension entitlement and the supplied team ID.
    pub fn with_system_extension_executable(
        mut self,
        path: impl Into<PathBuf>,
        team_id: Option<String>,
    ) -> Self {
        self.extension = Some(ExtensionSource::Executable {
            path: path.into(),
            team_id,
        });
        self
    }

    /// Optionally embed an already prepared/signed `.systemextension` bundle
    /// directory (must be named com.singctl.proxy.netext.systemextension).
    pub fn with_system_extension_bundle(mut self, path: impl Into<PathBuf>) -> Self {
        self.extension = Some(ExtensionSource::Bundle { path: path.into() });
        self
    }

    fn validate_extension_config(&self) -> Result<(), String> {
        let Some(ext) = &self.extension else {
            return Ok(());
        };
        if self.os != TargetOs::MacOs {
            return Err(
                "installer: System Extension bundle is supported only for macOS .app installs"
                    .to_string(),
            );
        }
        match ext {
            ExtensionSource::Executable { path, team_id } => {
                reject_symlink_ancestors(path)?;
                let meta = fs::symlink_metadata(path).map_err(|e| {
                    format!("installer: extension executable {}: {e}", path.display())
                })?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(format!(
                        "installer: extension executable {} is not a regular file",
                        path.display()
                    ));
                }
                require_owner_uid(path, euid())?;
                if meta.len() == 0 || meta.len() > 512 * 1024 * 1024 {
                    return Err("installer: extension executable size is invalid".to_string());
                }
                if meta.permissions().mode() & 0o111 == 0 {
                    return Err(format!(
                        "installer: extension executable {} is not executable",
                        path.display()
                    ));
                }
                let _ = team_id;
                netext_info_plist(&self.version, team_id.as_deref())?;
            }
            ExtensionSource::Bundle { path } => {
                reject_symlink_ancestors(path)?;
                require_owner_uid(path, euid())?;
                verify_system_extension_bundle(path)?;
                verify_tree_owner(path, euid())?;
            }
        }
        Ok(())
    }

    fn state_path(&self) -> PathBuf {
        self.config_dir.join("install-state.json")
    }

    fn journal_path(&self) -> PathBuf {
        self.config_dir.join("install-journal.json")
    }

    fn validate_source(&self) -> Result<Vec<u8>, String> {
        validate_version(&self.version)?;
        if let Ok(meta) = fs::symlink_metadata(&self.source_bin)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "installer: refusing symlinked source binary {}",
                self.source_bin.display()
            ));
        }
        reject_symlink_ancestors(&self.source_bin)?;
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
        require_owner_uid(&self.source_bin, euid())?;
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
                        extension_sha256: None,
                    },
                    InstalledUnit {
                        rel: ".local/bin/singctl".to_string(),
                        kind: UnitKind::Symlink,
                        sha256: None,
                        link_target: Some(link_target.to_string_lossy().into_owned()),
                        extension_sha256: None,
                    },
                ])
            }
            TargetOs::Linux => Ok(vec![
                InstalledUnit {
                    rel: ".local/bin/singctl".to_string(),
                    kind: UnitKind::File,
                    sha256: Some(source_sha.to_string()),
                    link_target: None,
                    extension_sha256: None,
                },
                InstalledUnit {
                    rel: ".local/share/applications/singctl.desktop".to_string(),
                    kind: UnitKind::File,
                    sha256: None,
                    link_target: None,
                    extension_sha256: None,
                },
                InstalledUnit {
                    rel: ".config/systemd/user/com.singctl.proxy.service".to_string(),
                    kind: UnitKind::File,
                    sha256: None,
                    link_target: None,
                    extension_sha256: None,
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
        self.validate_extension_config()?;
        let mut extension_digest: Option<String> = None;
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
                fs::set_permissions(&pkginfo, fs::Permissions::from_mode(PUBLIC_FILE_MODE))
                    .map_err(|e| format!("installer: chmod PkgInfo: {e}"))?;
                if let Some(ext) = &self.extension {
                    extension_digest = Some(self.stage_extension(&app, ext)?);
                }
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
                fs::write(&desktop_path, &desktop)
                    .map_err(|e| format!("installer: stage desktop entry: {e}"))?;
                fs::set_permissions(&desktop_path, fs::Permissions::from_mode(PUBLIC_FILE_MODE))
                    .map_err(|e| format!("installer: chmod desktop entry: {e}"))?;
                let unit = linux_systemd_unit_content(&bin_final, &self.config_dir)?;
                verify_linux_unit_content(&unit, &bin_final, &self.config_dir)?;
                verify_linux_desktop_content(&desktop, &bin_final)?;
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
        if let Some(digest) = extension_digest {
            for u in &mut units {
                if u.kind == UnitKind::AppDir {
                    u.extension_sha256 = Some(digest.clone());
                }
            }
        }
        Ok(units)
    }

    fn stage_extension(&self, app: &Path, ext: &ExtensionSource) -> Result<String, String> {
        let ext_root = app
            .join("Contents")
            .join("Library")
            .join("SystemExtensions")
            .join(EXTENSION_BUNDLE_NAME);
        if let Some(parent) = ext_root.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("installer: create SystemExtensions dir: {e}"))?;
        }
        match ext {
            ExtensionSource::Bundle { path } => {
                copy_bundle_tree(path, &ext_root)?;
                let info = verify_system_extension_bundle(&ext_root)?;
                Ok(info.digest)
            }
            ExtensionSource::Executable { path, team_id } => {
                let data = fs::read(path)
                    .map_err(|e| format!("installer: read extension executable: {e}"))?;
                let contents = ext_root.join("Contents");
                let macos = contents.join("MacOS");
                fs::create_dir_all(&macos)
                    .map_err(|e| format!("installer: create extension dir: {e}"))?;
                let exe = macos.join("singctl-netext");
                fs::write(&exe, &data)
                    .map_err(|e| format!("installer: stage extension executable: {e}"))?;
                fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("installer: chmod extension executable: {e}"))?;
                let plist = contents.join("Info.plist");
                fs::write(
                    &plist,
                    netext_info_plist(&self.version, team_id.as_deref())?,
                )
                .map_err(|e| format!("installer: stage extension Info.plist: {e}"))?;
                fs::set_permissions(&plist, fs::Permissions::from_mode(PUBLIC_FILE_MODE))
                    .map_err(|e| format!("installer: chmod extension Info.plist: {e}"))?;
                let info = verify_system_extension_bundle(&ext_root)?;
                Ok(info.digest)
            }
        }
    }

    pub fn plan(&self) -> Result<(String, Vec<InstalledUnit>), String> {
        let source = self.validate_source()?;
        self.validate_extension_config()?;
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
        let config_dir = validate_config_dir(&self.config_dir)?;
        let lock = InstallLock::acquire(&config_dir)?;
        validate_config_dir(&config_dir)?;
        if self.journal_path().exists() {
            return Err(format!(
                "installer: pending install journal {} exists; run recover_pending before installing",
                self.journal_path().display()
            ));
        }
        let source = self.validate_source()?;
        self.validate_extension_config()?;
        let source_sha = sha256_hex(&source);
        let root = validate_root(&self.root)?;
        let units = self.planned_units(&root, &source_sha)?;

        // Refuse symlinked/wrong-owner paths and unmanaged/modified existing
        // targets before creating staging dirs or touching any file.
        for u in &units {
            let rel = safe_component(&u.rel)?;
            let target = root.join(&rel);
            if let Some(parent) = target.parent() {
                reject_symlink_ancestors(parent)?;
            }
            if let Ok(meta) = fs::symlink_metadata(&target) {
                if meta.uid() != euid() {
                    return Err(format!(
                        "installer: refusing {} owned by uid {} (expected {})",
                        target.display(),
                        meta.uid(),
                        euid()
                    ));
                }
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
        self.validate_existing_for_upgrade(&root, &units)?;
        let needed = (source.len() as u128)
            .saturating_mul(2)
            .saturating_add(4 * 1024 * 1024);
        check_free_space(&root, needed)?;
        for u in &units {
            let rel = safe_component(&u.rel)?;
            let target = root.join(&rel);
            if let Some(parent) = target.parent() {
                // Create/validate parent chain only after all ownership,
                // unmanaged-target and free-space checks passed.
                ensure_safe_parent(&root, parent)?;
            }
        }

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
        if state_existed {
            require_owner_uid(&state_path, euid())?;
        }
        if let Some(prev) = previous_state.as_ref() {
            fs::write(backup.join("_install-state.json"), prev)
                .map_err(|e| format!("installer: backup install state: {e}"))?;
            fs::set_permissions(
                backup.join("_install-state.json"),
                fs::Permissions::from_mode(FILE_MODE),
            )
            .map_err(|e| format!("installer: chmod backup install state: {e}"))?;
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
                extension_sha256: u.extension_sha256.clone(),
            });
        }
        let journal = InstallJournal {
            root: root.to_string_lossy().into_owned(),
            config_dir: config_dir.to_string_lossy().into_owned(),
            backup_dir: backup.to_string_lossy().into_owned(),
            stage_dir: stage.to_string_lossy().into_owned(),
            state_existed,
            units: journal_units,
        };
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

    fn validate_existing_for_upgrade(
        &self,
        root: &Path,
        units: &[InstalledUnit],
    ) -> Result<(), String> {
        let state_path = self.state_path();
        let old_units: Vec<InstalledUnit> = match read_limited(&state_path, MAX_STATE_BYTES)? {
            Some(bytes) => {
                require_owner_uid(&state_path, euid())?;
                let state: InstallState = serde_json::from_slice(&bytes).map_err(|e| {
                    format!(
                        "installer: corrupt installation state {}: {e}; refusing to overwrite",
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
                for old in &state.units {
                    verify_state_unit(root, old, false)?;
                }
                state.units
            }
            None => Vec::new(),
        };
        // Every planned target that already exists must belong to the verified
        // previous install state; otherwise refuse to overwrite foreign/user
        // edited content.
        for u in units {
            let target = root.join(safe_component(&u.rel)?);
            if fs::symlink_metadata(&target).is_ok() && !old_units.iter().any(|o| o.rel == u.rel) {
                return Err(format!(
                    "installer: refusing to replace existing unmanaged path {}; move it aside first",
                    target.display()
                ));
            }
        }
        Ok(())
    }

    pub fn uninstall(&self) -> Result<UninstallReport, String> {
        let config_dir = validate_config_dir(&self.config_dir)?;
        let _lock = InstallLock::acquire(&config_dir)?;
        if self.journal_path().exists() {
            return Err(format!(
                "installer: pending install journal {} exists; run recover_pending before uninstalling",
                self.journal_path().display()
            ));
        }
        let root = validate_root(&self.root)?;
        let state_path = self.state_path();
        let bytes = read_limited(&state_path, MAX_STATE_BYTES)?.ok_or_else(|| {
            format!(
                "installer: no installation state at {}; refusing to remove files without ownership evidence",
                state_path.display()
            )
        })?;
        require_owner_uid(&state_path, euid())?;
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
        // Pre-validate every unit; refuse all if any target is foreign,
        // symlinked, wrong-owner, missing or modified (preserves user edits).
        for u in &state.units {
            verify_state_unit(&root, u, true)?;
        }
        let mut removed = Vec::new();
        for u in state.units.iter().rev() {
            let rel = safe_component(&u.rel)?;
            let target = root.join(&rel);
            if let Some(parent) = target.parent() {
                reject_symlink_ancestors(parent)?;
            }
            match u.kind {
                UnitKind::AppDir => fs::remove_dir_all(&target)
                    .map_err(|e| format!("installer: remove {}: {e}", target.display()))?,
                _ => fs::remove_file(&target)
                    .map_err(|e| format!("installer: remove {}: {e}", target.display()))?,
            }
            removed.push(u.rel.clone());
        }
        require_owner_uid(&state_path, euid())?;
        remove_if_exists(&state_path)?;
        Ok(UninstallReport {
            removed,
            state_removed: true,
        })
    }

    /// Crash recovery for an interrupted transaction recorded in the config
    /// dir journal. Rolls back to the backup before any new install proceeds.
    pub fn recover_pending(&self) -> Result<Option<RecoveryReport>, String> {
        let config_dir = validate_config_dir(&self.config_dir)?;
        let _lock = InstallLock::acquire(&config_dir)?;
        let path = self.journal_path();
        let Some(bytes) = read_limited(&path, MAX_STATE_BYTES)? else {
            return Ok(None);
        };
        require_owner_uid(&path, euid())?;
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
        if journal.config_dir != config_dir.to_string_lossy() {
            return Err(format!(
                "installer: install journal config dir {} does not match {}",
                journal.config_dir,
                config_dir.display()
            ));
        }
        let backup = validate_journal_dir(&root, &journal.backup_dir, ".singctl-backup-")?;
        let stage = validate_journal_dir(&root, &journal.stage_dir, ".singctl-stage-")?;
        let report = rollback_journal(&journal)?;
        require_owner_uid(&path, euid())?;
        remove_if_exists(&path)?;
        let _ = fs::remove_dir_all(&backup);
        let _ = fs::remove_dir_all(&stage);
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
                let exe = app.join("Contents").join("MacOS").join("singctl");
                let ext_sha = self
                    .units
                    .iter()
                    .find(|u| u.kind == UnitKind::AppDir)
                    .and_then(|u| u.extension_sha256.as_deref());
                verify_mac_app_bundle(&app, &self.version, &self.source_sha256, ext_sha)?;
                let link = self.root.join(".local/bin/singctl");
                if let Some(parent) = link.parent() {
                    reject_symlink_ancestors(parent)?;
                }
                let meta = fs::symlink_metadata(&link)
                    .map_err(|e| format!("installer: verify CLI symlink: {e}"))?;
                if meta.uid() != euid() {
                    return Err("installer: CLI symlink has wrong owner".to_string());
                }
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
                let resolved = fs::canonicalize(&link)
                    .map_err(|e| format!("installer: CLI symlink does not resolve: {e}"))?;
                let expected = fs::canonicalize(&exe)
                    .map_err(|e| format!("installer: executable does not resolve: {e}"))?;
                if resolved != expected {
                    return Err("installer: CLI symlink resolves to another executable".to_string());
                }
                let rmeta = fs::metadata(&resolved)
                    .map_err(|e| format!("installer: stat resolved CLI: {e}"))?;
                if rmeta.permissions().mode() & 0o111 == 0 {
                    return Err("installer: CLI target is not executable".to_string());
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
                let desktop_path = self.root.join(".local/share/applications/singctl.desktop");
                let desktop = fs::read_to_string(&desktop_path)
                    .map_err(|e| format!("installer: verify desktop file: {e}"))?;
                verify_linux_desktop_content(&desktop, &bin)?;
                let unit_path = self
                    .root
                    .join(".config/systemd/user/com.singctl.proxy.service");
                let unit = fs::read_to_string(&unit_path)
                    .map_err(|e| format!("installer: verify systemd unit: {e}"))?;
                verify_linux_unit_content(&unit, &bin, Path::new(&self.journal.config_dir))?;
                for p in [&bin, &desktop_path, &unit_path] {
                    require_owner_uid(p, euid())?;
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
    new_extension_sha: Option<&str>,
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
            if !text.contains(APP_MANAGED_KEY) {
                return Ok(false);
            }
            let ext_dir = target
                .join("Contents")
                .join("Library")
                .join("SystemExtensions")
                .join(EXTENSION_BUNDLE_NAME);
            match new_extension_sha {
                Some(expected) => match verify_system_extension_bundle(&ext_dir) {
                    Ok(info) => Ok(info.digest == expected),
                    Err(_) => Ok(false),
                },
                None => Ok(fs::symlink_metadata(&ext_dir).is_err()),
            }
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

fn validate_journal_dir(root: &Path, raw: &str, prefix: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    reject_symlink_ancestors(&path)?;
    if path.parent() != Some(root) {
        return Err(format!(
            "installer: journal directory {} escapes target root {}",
            path.display(),
            root.display()
        ));
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err("installer: journal directory has invalid name".to_string());
    };
    if !name.starts_with(prefix) {
        return Err(format!(
            "installer: journal directory {} has unexpected prefix",
            path.display()
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "installer: journal directory {} is not a regular directory",
                path.display()
            ));
        }
        if meta.uid() != euid() {
            return Err(format!(
                "installer: journal directory {} owned by uid {} (expected {})",
                path.display(),
                meta.uid(),
                euid()
            ));
        }
    }
    Ok(path)
}

fn rollback_journal(journal: &InstallJournal) -> Result<RecoveryReport, String> {
    let root = PathBuf::from(&journal.root);
    let config_dir = PathBuf::from(&journal.config_dir);
    reject_symlink_ancestors(&root)?;
    reject_symlink_ancestors(&config_dir)?;
    let backup = validate_journal_dir(&root, &journal.backup_dir, ".singctl-backup-")?;
    let _stage = validate_journal_dir(&root, &journal.stage_dir, ".singctl-stage-")?;
    let mut removed_new = Vec::new();
    let mut restored = Vec::new();
    if !backup.exists() {
        // Crash happened during/after commit (backup already removed). Keep
        // the committed install and state; only the journal/stage remain.
        let _ = fs::remove_dir_all(&_stage);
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
                    u.extension_sha256.as_deref(),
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
                u.extension_sha256.as_deref(),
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
                    u.extension_sha256.as_deref(),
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
                ensure_safe_parent(&root, parent)?;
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
                u.extension_sha256.as_deref(),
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
        reject_symlink_ancestors(&config_dir)?;
        require_owner_uid(&config_dir, euid())?;
        atomic_write(&state_path, &data, FILE_MODE)?;
    } else {
        remove_if_exists(&state_path)?;
    }
    let _ = fs::remove_dir_all(&_stage);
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
            let p = fs::canonicalize(&p).unwrap_or(p);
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
