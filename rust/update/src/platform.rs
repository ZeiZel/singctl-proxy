//! Platform integration: installation target validation, macOS code-signature
//! verification and control-socket service management.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdateError};
use crate::manifest::Target;
use crate::state::current_euid;

pub const PACKAGE_MANAGER_PREFIXES: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
    "/snap",
    "/nix",
    "/var/lib",
    "/var/cache",
    "/var/db",
    "/etc",
    "/boot",
    "/proc",
    "/sys",
    "/dev",
];

pub const SNAPSHOT_FILES: &[&str] = &[
    "profile.txt",
    "subscriptions.json",
    "firewall.json",
    "sysproxy.ini",
    "vpn-fail-closed",
    "autostart-mode.txt",
    "intro-shown",
];

pub trait SpaceProbe: Send + Sync {
    fn available(&self, path: &Path) -> Result<u64>;
}

pub struct RealSpaceProbe;

impl SpaceProbe for RealSpaceProbe {
    fn available(&self, path: &Path) -> Result<u64> {
        fs2::available_space(path)
            .map_err(|e| UpdateError::new(format!("could not query free disk space: {e}")))
    }
}

pub fn ensure_free_space(
    probe: &dyn SpaceProbe,
    dir: &Path,
    needed: u64,
    purpose: &str,
) -> Result<()> {
    let available = probe.available(dir)?;
    if available < needed {
        return Err(UpdateError::new(format!(
            "insufficient free disk space for {purpose} in {}: need {} bytes, only {} available",
            dir.display(),
            needed,
            available
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServiceStatus {
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone)]
pub enum InstallUnit {
    MacApp { bundle_root: PathBuf },
    LinuxBinary { binary_path: PathBuf },
}

impl InstallUnit {
    pub fn target_path(&self) -> &Path {
        match self {
            InstallUnit::MacApp { bundle_root } => bundle_root,
            InstallUnit::LinuxBinary { binary_path } => binary_path,
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            InstallUnit::MacApp { .. } => "macos-app",
            InstallUnit::LinuxBinary { .. } => "linux-binary",
        }
    }
}

pub fn find_macos_bundle_root(exe_path: &Path) -> Result<PathBuf> {
    for ancestor in exe_path.ancestors() {
        if let Some(name) = ancestor.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".app") {
                let meta = fs::symlink_metadata(ancestor).map_err(|e| {
                    UpdateError::new(format!(
                        "could not inspect app bundle {}: {e}",
                        ancestor.display()
                    ))
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(UpdateError::new(format!(
                        "app bundle path {} is not a real directory",
                        ancestor.display()
                    )));
                }
                return Ok(ancestor.to_path_buf());
            }
        }
    }
    Err(UpdateError::new(
        "singctl is not running from a Singctl.app bundle; macOS updates require the app bundle installation",
    ))
}

pub fn detect_install_unit(
    target: &Target,
    override_path: Option<&Path>,
    current_exe: &Path,
) -> Result<InstallUnit> {
    target.validate()?;
    match (target.os.as_str(), target.kind.as_str()) {
        ("macos", "macos-app") => {
            let candidate = match override_path {
                Some(path) => path.to_path_buf(),
                None => find_macos_bundle_root(current_exe)?,
            };
            let bundle_root = fs::canonicalize(&candidate).map_err(|e| {
                UpdateError::new(format!(
                    "could not resolve app bundle {}: {e}",
                    candidate.display()
                ))
            })?;
            let meta = fs::symlink_metadata(&bundle_root)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(UpdateError::new(format!(
                    "installation target {} is not a real app bundle directory",
                    bundle_root.display()
                )));
            }
            if !bundle_root
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".app"))
            {
                return Err(UpdateError::new(
                    "macOS installation target must be a .app bundle",
                ));
            }
            Ok(InstallUnit::MacApp { bundle_root })
        }
        ("linux", "linux-binary") => {
            let candidate = match override_path {
                Some(path) => path.to_path_buf(),
                None => current_exe.to_path_buf(),
            };
            let binary_path = fs::canonicalize(&candidate).map_err(|e| {
                UpdateError::new(format!(
                    "could not resolve installed binary {}: {e}",
                    candidate.display()
                ))
            })?;
            let meta = fs::symlink_metadata(&binary_path)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(UpdateError::new(format!(
                    "installation target {} is not a regular file",
                    binary_path.display()
                )));
            }
            validate_linux_target(&binary_path, current_euid())?;
            Ok(InstallUnit::LinuxBinary { binary_path })
        }
        _ => Err(UpdateError::new(format!(
            "unsupported installation target {}",
            target.label()
        ))),
    }
}

/// Linux safety checks: refuse package-manager locations, root-owned files and
/// installs whose parent directory is not owned/writable by the current user.
pub fn validate_linux_target(binary_path: &Path, euid: u32) -> Result<()> {
    if !binary_path.is_absolute() {
        return Err(UpdateError::new("Linux installation path must be absolute"));
    }
    if binary_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(UpdateError::new(
            "Linux installation path must not contain '..'",
        ));
    }
    for prefix in PACKAGE_MANAGER_PREFIXES {
        if binary_path.starts_with(prefix) {
            return Err(UpdateError::new(format!(
                "installation at {} is in a package-manager managed location; update it through your package manager instead of overwriting it",
                binary_path.display()
            )));
        }
    }
    let meta = fs::symlink_metadata(binary_path).map_err(|e| {
        UpdateError::new(format!(
            "could not inspect installed binary {}: {e}",
            binary_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(UpdateError::new(
            "installed Linux binary path is not a regular non-symlink file",
        ));
    }
    if meta.uid() != euid {
        return Err(UpdateError::new(format!(
            "installed binary {} is owned by uid {}, not by you; reinstall it in a user-owned location or use your package manager",
            binary_path.display(),
            meta.uid()
        )));
    }
    if meta.mode() & 0o6000 != 0 {
        return Err(UpdateError::new(format!(
            "refusing to update setuid/setgid binary {}",
            binary_path.display()
        )));
    }
    if meta.mode() & 0o111 == 0 {
        return Err(UpdateError::new(format!(
            "installed file {} is not executable",
            binary_path.display()
        )));
    }
    let parent = binary_path
        .parent()
        .ok_or_else(|| UpdateError::new("installation path has no parent directory"))?;
    let pmeta = fs::symlink_metadata(parent).map_err(|e| {
        UpdateError::new(format!(
            "could not inspect install directory {}: {e}",
            parent.display()
        ))
    })?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(UpdateError::new(format!(
            "install directory {} is not a real directory",
            parent.display()
        )));
    }
    if pmeta.uid() != euid {
        return Err(UpdateError::new(format!(
            "install directory {} is not owned by you; use a user-owned installation directory",
            parent.display()
        )));
    }
    if !dir_writable(parent) {
        return Err(UpdateError::new(format!(
            "install directory {} is not writable",
            parent.display()
        )));
    }
    Ok(())
}

pub fn dir_writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cstr) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: cstr is a valid NUL-terminated path.
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

pub fn validate_macos_bundle_target(bundle_root: &Path, euid: u32) -> Result<()> {
    let meta = fs::symlink_metadata(bundle_root).map_err(|e| {
        UpdateError::new(format!(
            "could not inspect app bundle {}: {e}",
            bundle_root.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(UpdateError::new(format!(
            "app bundle {} is not a real directory",
            bundle_root.display()
        )));
    }
    if meta.uid() != euid {
        // A root-owned bundle in a system location is only replaceable when
        // the parent directory is writable without privilege escalation.
        let parent = bundle_root
            .parent()
            .ok_or_else(|| UpdateError::new("app bundle has no parent directory"))?;
        if !dir_writable(parent) {
            return Err(UpdateError::new(format!(
                "app bundle {} is owned by uid {} and its directory is not writable; system-wide installations must be updated with the installer package",
                bundle_root.display(),
                meta.uid()
            )));
        }
    }
    let parent = bundle_root
        .parent()
        .ok_or_else(|| UpdateError::new("app bundle has no parent directory"))?;
    let pmeta = fs::symlink_metadata(parent)?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(UpdateError::new(
            "app bundle parent is not a real directory",
        ));
    }
    if !dir_writable(parent) {
        return Err(UpdateError::new(format!(
            "cannot update app bundle {}: directory {} is not writable (system installations require the installer package)",
            bundle_root.display(),
            parent.display()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleInfo {
    pub identifier: String,
    pub version: String,
    pub executable_name: String,
    pub executable_path: PathBuf,
}

pub fn read_macos_bundle_info(bundle_root: &Path) -> Result<BundleInfo> {
    let plist_path = bundle_root.join("Contents").join("Info.plist");
    let meta = fs::symlink_metadata(&plist_path).map_err(|e| {
        UpdateError::new(format!(
            "app bundle {} is missing Contents/Info.plist: {e}",
            bundle_root.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(UpdateError::new(
            "Contents/Info.plist must be a regular non-symlink file",
        ));
    }
    if meta.len() > 1024 * 1024 {
        return Err(UpdateError::new(
            "Contents/Info.plist is unexpectedly large",
        ));
    }
    let bytes = fs::read(&plist_path)?;
    let value = plist::Value::from_reader(std::io::Cursor::new(bytes))
        .map_err(|e| UpdateError::new(format!("could not parse Contents/Info.plist: {e}")))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| UpdateError::new("Contents/Info.plist root is not a dictionary"))?;
    let get_str = |key: &str| -> Result<String> {
        dict.get(key)
            .and_then(|v| v.as_string())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| UpdateError::new(format!("Info.plist is missing string key {key}")))
    };
    let identifier = get_str("CFBundleIdentifier")?;
    if identifier.len() > 255
        || !identifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(UpdateError::new(
            "Info.plist CFBundleIdentifier contains invalid characters",
        ));
    }
    let version = get_str("CFBundleShortVersionString")?;
    let executable_name = get_str("CFBundleExecutable")?;
    if executable_name.len() > 128
        || executable_name.contains(['/', '\\', '\0'])
        || executable_name == "."
        || executable_name == ".."
        || !executable_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(UpdateError::new(
            "Info.plist CFBundleExecutable is not a safe file name",
        ));
    }
    let executable_path = bundle_root
        .join("Contents")
        .join("MacOS")
        .join(&executable_name);
    let emeta = fs::symlink_metadata(&executable_path).map_err(|e| {
        UpdateError::new(format!(
            "app bundle executable {} is missing: {e}",
            executable_path.display()
        ))
    })?;
    if emeta.file_type().is_symlink() || !emeta.is_file() {
        return Err(UpdateError::new(
            "app bundle executable must be a regular non-symlink file",
        ));
    }
    Ok(BundleInfo {
        identifier,
        version,
        executable_name,
        executable_path,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureIdentity {
    pub identifier: String,
    pub team_id: String,
    pub authority: String,
}

pub trait SignatureVerifier: Send + Sync {
    fn verify_bundle(&self, bundle_root: &Path, info: &BundleInfo) -> Result<SignatureIdentity>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodesignInfo {
    pub identifier: String,
    pub team_id: String,
    pub authorities: Vec<String>,
}

/// Parse `codesign -d --verbose=4` output (written to stderr).
pub fn parse_codesign_output(text: &str) -> Result<CodesignInfo> {
    let mut identifier: Option<String> = None;
    let mut team_id: Option<String> = None;
    let mut authorities = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Identifier=") {
            identifier = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("TeamIdentifier=") {
            team_id = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Authority=") {
            authorities.push(rest.trim().to_string());
        }
    }
    let identifier = identifier
        .filter(|s| !s.is_empty())
        .ok_or_else(|| UpdateError::new("code signature has no identifier"))?;
    let team_id = team_id
        .filter(|s| !s.is_empty() && s != "not set")
        .ok_or_else(|| UpdateError::new("code signature has no TeamIdentifier"))?;
    if authorities.is_empty() {
        return Err(UpdateError::new(
            "code signature has no certificate authority chain",
        ));
    }
    Ok(CodesignInfo {
        identifier,
        team_id,
        authorities,
    })
}

pub fn validate_developer_id_signature(
    info: &CodesignInfo,
    expected_identifier: &str,
) -> Result<SignatureIdentity> {
    if info.identifier != expected_identifier {
        return Err(UpdateError::new(format!(
            "code signature identifier {:?} does not match bundle identifier {:?}",
            info.identifier, expected_identifier
        )));
    }
    let developer = info
        .authorities
        .iter()
        .find(|a| a.starts_with("Developer ID Application:"))
        .ok_or_else(|| {
            UpdateError::new("app bundle is not signed with a Developer ID Application certificate")
        })?;
    let suffix = format!("({})", info.team_id);
    if !developer.ends_with(&suffix) {
        return Err(UpdateError::new(
            "Developer ID certificate authority does not match the signing TeamIdentifier",
        ));
    }
    Ok(SignatureIdentity {
        identifier: info.identifier.clone(),
        team_id: info.team_id.clone(),
        authority: developer.clone(),
    })
}

pub struct RealMacSignatureVerifier;

impl SignatureVerifier for RealMacSignatureVerifier {
    fn verify_bundle(&self, bundle_root: &Path, info: &BundleInfo) -> Result<SignatureIdentity> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (bundle_root, info);
            return Err(UpdateError::new(
                "macOS code-signature verification is only available on macOS",
            ));
        }
        #[cfg(target_os = "macos")]
        {
            let verify = Command::new("/usr/bin/codesign")
                .args(["--verify", "--deep", "--strict", "--verbose=2"])
                .arg(bundle_root)
                .output()
                .map_err(|e| UpdateError::new(format!("could not run codesign: {e}")))?;
            if !verify.status.success() {
                let stderr = String::from_utf8_lossy(&verify.stderr);
                return Err(UpdateError::new(format!(
                    "app bundle code signature verification failed: {}",
                    stderr.trim().chars().take(400).collect::<String>()
                )));
            }
            let details = Command::new("/usr/bin/codesign")
                .args(["-d", "--verbose=4"])
                .arg(bundle_root)
                .output()
                .map_err(|e| {
                    UpdateError::new(format!("could not inspect codesign details: {e}"))
                })?;
            if !details.status.success() {
                return Err(UpdateError::new(
                    "could not read app bundle code-signing identity",
                ));
            }
            let text = String::from_utf8_lossy(&details.stderr);
            let parsed = parse_codesign_output(&text)?;
            let identity = validate_developer_id_signature(&parsed, &info.identifier)?;
            // Do not bypass Gatekeeper: the extracted bundle must pass the
            // system assessment as an executable.
            let assess = Command::new("/usr/sbin/spctl")
                .args(["--assess", "--type", "execute", "--verbose=4"])
                .arg(bundle_root)
                .output()
                .map_err(|e| UpdateError::new(format!("could not run spctl: {e}")))?;
            if !assess.status.success() {
                let stderr = String::from_utf8_lossy(&assess.stderr);
                return Err(UpdateError::new(format!(
                    "Gatekeeper assessment rejected the app bundle: {}",
                    stderr.trim().chars().take(400).collect::<String>()
                )));
            }
            Ok(identity)
        }
    }
}

pub fn compare_identities(old: &SignatureIdentity, new: &SignatureIdentity) -> Result<()> {
    if old.identifier != new.identifier {
        return Err(UpdateError::new(format!(
            "update app bundle identifier {:?} does not match installed identifier {:?}",
            new.identifier, old.identifier
        )));
    }
    if old.team_id != new.team_id {
        return Err(UpdateError::new(format!(
            "update app bundle Team ID {:?} does not match installed Team ID {:?}",
            new.team_id, old.team_id
        )));
    }
    Ok(())
}

pub fn validate_bundle_matches_version(info: &BundleInfo, expected_version: &str) -> Result<()> {
    let installed = crate::manifest::normalize_version(&info.version).map_err(|e| {
        UpdateError::new(format!(
            "app bundle version {:?} is not valid SemVer: {}",
            info.version, e.0
        ))
    })?;
    let expected = crate::manifest::normalize_version(expected_version)?;
    if installed != expected {
        return Err(UpdateError::new(format!(
            "app bundle version {} does not match update version {}",
            info.version, expected_version
        )));
    }
    Ok(())
}

/// Promptly run a staged/installed binary with `--version` and require its
/// output to contain the exact expected version token. No user arguments or
/// secrets are passed, and a clean environment is used.
pub fn check_binary_version(
    executable: &Path,
    expected_version: &str,
    timeout: Duration,
) -> Result<String> {
    let mut cmd = Command::new(executable);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    let mut child = cmd.spawn().map_err(|e| {
        UpdateError::new(format!(
            "new singctl binary {} could not be executed: {e}",
            executable.display()
        ))
    })?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(UpdateError::new(
                        "new singctl binary --version check timed out",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(UpdateError::new(format!(
                    "could not wait for new singctl binary: {e}"
                )));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| UpdateError::new(format!("could not read new binary version output: {e}")))?;
    if !output.status.success() {
        return Err(UpdateError::new(format!(
            "new singctl binary --version exited with {}",
            output.status
        )));
    }
    if output.stdout.len() > 16 * 1024 || output.stderr.len() > 16 * 1024 {
        return Err(UpdateError::new(
            "new singctl binary --version produced unexpectedly large output",
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let expected = crate::manifest::normalize_version(expected_version)?;
    let found = text
        .split_whitespace()
        .filter_map(|token| {
            crate::manifest::normalize_version(token.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '+'
            }))
            .ok()
        })
        .any(|v| v == expected);
    if !found {
        return Err(UpdateError::new(format!(
            "new singctl binary reports a different version than {expected_version} (output: {:?})",
            text.trim().chars().take(160).collect::<String>()
        )));
    }
    Ok(text.trim().to_string())
}

// ---------------------------------------------------------------------------
// Service control socket (existing 1.17 protocol over Unix socket)
// ---------------------------------------------------------------------------

pub fn control_socket_path(config_dir: &Path) -> PathBuf {
    config_dir.join("control.sock")
}

fn socket_is_safe(socket: &Path) -> Result<bool> {
    match fs::symlink_metadata(socket) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                return Err(UpdateError::new(format!(
                    "control socket path {} is not a Unix socket",
                    socket.display()
                )));
            }
            if meta.uid() != current_euid() {
                return Err(UpdateError::new(format!(
                    "control socket {} is owned by another user; refusing to talk to it",
                    socket.display()
                )));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(UpdateError::new(format!(
            "could not inspect control socket {}: {err}",
            socket.display()
        ))),
    }
}

fn control_request_raw(socket: &Path, line: &str, timeout: Duration) -> Result<Option<String>> {
    if line.contains(['\n', '\r']) {
        return Err(UpdateError::new("control request must be a single line"));
    }
    if !socket_is_safe(socket)? {
        return Ok(None);
    }
    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionReset
            ) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(UpdateError::new(format!(
                "could not connect to singctl control socket: {err}"
            )));
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|e| UpdateError::new(format!("could not send service command: {e}")))?;
    stream
        .flush()
        .map_err(|e| UpdateError::new(format!("could not flush service command: {e}")))?;
    let mut buf = Vec::new();
    let mut limited = stream.take(1024 * 1024 + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| UpdateError::new(format!("could not read service reply: {e}")))?;
    if buf.len() > 1024 * 1024 {
        return Err(UpdateError::new("service reply is too large"));
    }
    let reply = String::from_utf8_lossy(&buf).trim().to_string();
    if let Some(error) = reply.strip_prefix("ERR ") {
        return Err(UpdateError::new(format!(
            "service command {line} failed: {error}"
        )));
    }
    Ok(Some(reply))
}

/// Query STATUS. Returns `Ok(None)` when no service is listening.
pub fn query_service(config_dir: &Path, timeout: Duration) -> Result<Option<ServiceStatus>> {
    let socket = control_socket_path(config_dir);
    match control_request_raw(&socket, "STATUS", timeout)? {
        None => Ok(None),
        Some(reply) => {
            if reply.is_empty() {
                return Ok(None);
            }
            let status: ServiceStatus = serde_json::from_str(&reply)
                .map_err(|e| UpdateError::new(format!("malformed singctl STATUS reply: {e}")))?;
            if status.mode.is_empty() {
                return Err(UpdateError::new(
                    "singctl STATUS reply is missing the mode field",
                ));
            }
            Ok(Some(status))
        }
    }
}

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) only checks for existence/permission.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        true
    } else {
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
}

/// Ask the running service to stop and wait for its control socket and process
/// to disappear. Never signals or kills the process directly.
pub fn stop_service(
    config_dir: &Path,
    timeout: Duration,
    command_timeout: Duration,
) -> Result<Option<ServiceStatus>> {
    let Some(status) = query_service(config_dir, command_timeout)? else {
        return Ok(None);
    };
    let socket = control_socket_path(config_dir);
    let reply = control_request_raw(&socket, "STOP", command_timeout)?;
    if reply.as_deref() != Some("OK") {
        return Err(UpdateError::new(
            "singctl service did not acknowledge STOP with OK",
        ));
    }
    let start = Instant::now();
    loop {
        let still_up = match query_service(config_dir, Duration::from_millis(500)) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => true,
        };
        let pid_gone = status.pid.map(|p| !pid_alive(p)).unwrap_or(true);
        if !still_up && pid_gone {
            return Ok(Some(status));
        }
        if start.elapsed() > timeout {
            return Err(UpdateError::new(format!(
                "singctl service did not stop within {} seconds; update aborted before replacing files",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn send_mode(config_dir: &Path, mode: &str, timeout: Duration) -> Result<()> {
    if !matches!(mode, "off" | "proxy" | "vpn") {
        return Err(UpdateError::new(format!(
            "refusing to restore unknown service mode {mode:?}"
        )));
    }
    let socket = control_socket_path(config_dir);
    let reply = control_request_raw(&socket, &format!("MODE {mode}"), timeout)?;
    match reply.as_deref() {
        Some("OK") => Ok(()),
        Some(other) => Err(UpdateError::new(format!(
            "service MODE {mode} returned unexpected reply {other:?}"
        ))),
        None => Err(UpdateError::new(
            "service control socket disappeared while restoring mode",
        )),
    }
}

pub struct ServiceStartSpec<'a> {
    pub config_dir: &'a Path,
    pub executable: &'a Path,
    pub expected_version: &'a str,
    pub previous_mode: &'a str,
    pub start_timeout: Duration,
    pub command_timeout: Duration,
}

/// Start the installed binary with `--daemon` (same executable), wait for its
/// STATUS reply and restore the previous mode. The arguments contain no keys or
/// secrets; the service loads its own state from SINGCTL_CONFIG_DIR.
pub fn start_and_verify_service(spec: &ServiceStartSpec<'_>) -> Result<ServiceStatus> {
    if !spec.executable.is_file() {
        return Err(UpdateError::new(format!(
            "service executable {} is missing",
            spec.executable.display()
        )));
    }
    if !matches!(spec.previous_mode, "off" | "proxy" | "vpn") {
        return Err(UpdateError::new(format!(
            "unknown previous service mode {:?}",
            spec.previous_mode
        )));
    }
    let mut cmd = Command::new(spec.executable);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("SINGCTL_CONFIG_DIR", spec.config_dir)
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| {
        UpdateError::new(format!(
            "could not start new singctl service {}: {e}",
            spec.executable.display()
        ))
    })?;
    // Reap the child if it exits immediately, otherwise let it detach.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let start = Instant::now();
    let mut status = None;
    while start.elapsed() < spec.start_timeout {
        match query_service(spec.config_dir, spec.command_timeout) {
            Ok(Some(st)) => {
                if st.mode != "off" || spec.previous_mode == "off" {
                    status = Some(st);
                    break;
                }
                status = Some(st);
                break;
            }
            Ok(None) => {}
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut status = status.ok_or_else(|| {
        UpdateError::new(format!(
            "new singctl service did not provide a STATUS reply within {} seconds",
            spec.start_timeout.as_secs()
        ))
    })?;
    if let Some(pid) = status.pid {
        if pid == 0 || !pid_alive(pid) {
            return Err(UpdateError::new(
                "new singctl service reported a PID that is not alive",
            ));
        }
    }
    if let Some(version) = &status.version {
        let got = crate::manifest::normalize_version(version)?;
        let expected = crate::manifest::normalize_version(spec.expected_version)?;
        if got != expected {
            return Err(UpdateError::new(format!(
                "new singctl service reports version {} instead of {}",
                version, spec.expected_version
            )));
        }
    }
    if status.mode != spec.previous_mode {
        send_mode(spec.config_dir, spec.previous_mode, spec.command_timeout)?;
        let start = Instant::now();
        loop {
            match query_service(spec.config_dir, spec.command_timeout)? {
                Some(st) if st.mode == spec.previous_mode => {
                    status = st;
                    break;
                }
                Some(_) if start.elapsed() < spec.start_timeout => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Some(st) => {
                    return Err(UpdateError::new(format!(
                        "new singctl service stayed in mode {:?} instead of restoring {:?}",
                        st.mode, spec.previous_mode
                    )));
                }
                None => {
                    return Err(UpdateError::new(
                        "new singctl service disappeared while restoring its mode",
                    ));
                }
            }
        }
    }
    Ok(status)
}

// ---------------------------------------------------------------------------
// Config snapshot (selection, keys, proxy, autostart, firewall)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub name: String,
    pub present: bool,
    #[serde(default)]
    pub mode: u32,
}

fn safe_snapshot_name(name: &str) -> Result<()> {
    if !SNAPSHOT_FILES.contains(&name) {
        return Err(UpdateError::new(
            "journal references an unknown config file",
        ));
    }
    Ok(())
}

pub fn snapshot_config_files(
    config_dir: &Path,
    backup_dir: &Path,
    euid: u32,
) -> Result<Vec<SnapshotEntry>> {
    fs::create_dir_all(backup_dir)?;
    fs::set_permissions(backup_dir, fs::Permissions::from_mode(0o700))?;
    let mut entries = Vec::new();
    for name in SNAPSHOT_FILES {
        let path = config_dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(UpdateError::new(format!(
                        "configuration file {} is not a regular file; refusing to snapshot it",
                        path.display()
                    )));
                }
                if meta.uid() != euid {
                    return Err(UpdateError::new(format!(
                        "configuration file {} is owned by another user",
                        path.display()
                    )));
                }
                if meta.len() > 32 * 1024 * 1024 {
                    return Err(UpdateError::new(format!(
                        "configuration file {} is unexpectedly large",
                        path.display()
                    )));
                }
                let data = fs::read(&path)?;
                let backup_file = backup_dir.join(name);
                let mut opts = fs::OpenOptions::new();
                opts.write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags_for_backup();
                let mut out = opts.open(&backup_file)?;
                out.write_all(&data)?;
                out.sync_all()?;
                fs::set_permissions(&backup_file, fs::Permissions::from_mode(0o600))?;
                entries.push(SnapshotEntry {
                    name: (*name).to_string(),
                    present: true,
                    mode: meta.mode() & 0o777,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                entries.push(SnapshotEntry {
                    name: (*name).to_string(),
                    present: false,
                    mode: 0,
                });
            }
            Err(err) => {
                return Err(UpdateError::new(format!(
                    "could not inspect configuration file {}: {err}",
                    path.display()
                )));
            }
        }
    }
    Ok(entries)
}

trait BackupOpenOptionsExt {
    fn custom_flags_for_backup(&mut self) -> &mut Self;
}

impl BackupOpenOptionsExt for fs::OpenOptions {
    fn custom_flags_for_backup(&mut self) -> &mut Self {
        self.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
    }
}

pub fn restore_config_files(
    config_dir: &Path,
    backup_dir: &Path,
    entries: &[SnapshotEntry],
    sweep_new_files: bool,
    euid: u32,
) -> Result<()> {
    for entry in entries {
        safe_snapshot_name(&entry.name)?;
        let target = config_dir.join(&entry.name);
        if entry.present {
            let backup_file = backup_dir.join(&entry.name);
            let meta = fs::symlink_metadata(&backup_file).map_err(|e| {
                UpdateError::new(format!(
                    "rollback backup {} is missing: {e}",
                    backup_file.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(UpdateError::new(
                    "rollback config backup is not a regular file",
                ));
            }
            let data = fs::read(&backup_file)?;
            let tmp = config_dir.join(format!(".rollback-{}", crate::state::unique_suffix()));
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            let mut out = opts.open(&tmp)?;
            let res = (|| -> Result<()> {
                out.write_all(&data)?;
                out.sync_all()?;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(entry.mode & 0o777))?;
                if let Ok(meta) = fs::symlink_metadata(&target) {
                    if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != euid {
                        return Err(UpdateError::new(format!(
                            "refusing to overwrite unsafe config path {}",
                            target.display()
                        )));
                    }
                }
                fs::rename(&tmp, &target)?;
                Ok(())
            })();
            if res.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            res?;
        }
    }
    if sweep_new_files {
        // Files that did not exist before the update are removed only if they
        // are known config names, regular and user-owned.
        for name in SNAPSHOT_FILES {
            if entries.iter().any(|e| e.name == *name && e.present) {
                continue;
            }
            let path = config_dir.join(name);
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.is_file() && !meta.file_type().is_symlink() && meta.uid() == euid {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
    Ok(())
}
