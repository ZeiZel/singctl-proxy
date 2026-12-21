use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rand::RngCore;

pub const DIR_MODE: u32 = 0o700;
pub const FILE_MODE: u32 = 0o600;
pub const MAX_CONTROL_LINE: usize = 4 * 1024 * 1024;
pub const MAX_CONTROL_REPLY: usize = 32 * 1024 * 1024;

/// Resolve the config directory. SINGCTL_CONFIG_DIR always wins (tests and
/// isolated installs rely on it); otherwise `<home>/.config/singctl`. Under
/// sudo the invoking user's home is used, mirroring v1.17.0's realConfigDir.
pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("SINGCTL_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(home) = invoking_home() {
        return PathBuf::from(home).join(".config").join("singctl");
    }
    PathBuf::from(".config").join("singctl")
}

pub fn invoking_home() -> Option<String> {
    if unsafe { libc::geteuid() } == 0 {
        if let Ok(user) = std::env::var("SUDO_USER") {
            if let Some(home) = home_for_user(&user) {
                return Some(home);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Some(home);
        }
    }
    home_for_uid(unsafe { libc::geteuid() })
}

fn home_for_user(user: &str) -> Option<String> {
    let c = CString::new(user).ok()?;
    let mut buf = vec![0u8; 16384];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwnam_r(
            c.as_ptr(),
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    dir.to_str().ok().map(|s| s.to_string())
}

fn home_for_uid(uid: u32) -> Option<String> {
    let mut buf = vec![0u8; 16384];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    dir.to_str().ok().map(|s| s.to_string())
}

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn egid() -> u32 {
    unsafe { libc::getegid() }
}

pub fn is_root() -> bool {
    euid() == 0
}

pub fn format_time(t: SystemTime) -> String {
    let dt: DateTime<Utc> = t.into();
    let mut s = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = dt.timestamp_subsec_nanos();
    if nanos != 0 {
        let mut frac = format!("{:09}", nanos);
        while frac.ends_with('0') {
            frac.pop();
        }
        s.push('.');
        s.push_str(&frac);
    }
    s.push('Z');
    s
}

pub fn now_rfc3339() -> String {
    format_time(SystemTime::now())
}

pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    let secs = dt.timestamp();
    let nanos = dt.timestamp_subsec_nanos() as u64;
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(secs as u64, nanos as u32))
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::new((-secs) as u64, 0))
            .map(|t| t + Duration::from_nanos(nanos))
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

/// Validate that a path is an absolute-ish safe path without `..` traversal
/// components when used below the config directory.
pub fn safe_join(root: &Path, rel: &str) -> io::Result<PathBuf> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing absolute path {}", rel),
        ));
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing unsafe path {}", rel),
                ));
            }
        }
    }
    Ok(root.join(p))
}

/// Ensure the config directory exists as a private directory owned by us.
/// Existing legacy directories created with 0755 are tightened to 0700 only
/// after ownership and symlink checks pass.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    match fs::symlink_metadata(dir) {
        Ok(md) => {
            if md.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("config directory {} must not be a symlink", dir.display()),
                ));
            }
            if !md.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("config path {} is not a directory", dir.display()),
                ));
            }
            if md.uid() != euid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "config directory {} is owned by uid {}, expected uid {}",
                        dir.display(),
                        md.uid(),
                        euid()
                    ),
                ));
            }
            if md.mode() & 0o777 != DIR_MODE {
                fs::set_permissions(dir, fs::Permissions::from_mode(DIR_MODE))?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(DIR_MODE))?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Verify an existing sensitive file: regular, not a symlink, owned by us, and
/// tighten its mode to 0600 when it is ours but legacy-looser. Returns metadata.
pub fn secure_sensitive_file(path: &Path, fix_mode: bool) -> io::Result<fs::Metadata> {
    let md = fs::symlink_metadata(path)?;
    if md.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink at sensitive path {}", path.display()),
        ));
    }
    if !md.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("sensitive path {} is not a regular file", path.display()),
        ));
    }
    if md.uid() != euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "sensitive file {} is owned by uid {}, expected uid {}",
                path.display(),
                md.uid(),
                euid()
            ),
        ));
    }
    if md.mode() & 0o777 != FILE_MODE {
        if fix_mode {
            fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "sensitive file {} has insecure mode {:04o}, expected {:04o}",
                    path.display(),
                    md.mode() & 0o777,
                    FILE_MODE
                ),
            ));
        }
    }
    Ok(md)
}

pub fn read_sensitive(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    secure_sensitive_file(path, true)?;
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(Some(buf))
}

/// Atomic write via a private temp file in the same directory + fsync + rename
/// + directory fsync. The target is never followed through a symlink.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no parent", path.display()),
        )
    })?;
    ensure_private_dir(parent)?;
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to replace symlink {}", path.display()),
            ));
        }
        if md.uid() != euid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to replace file owned by another user: {}",
                    path.display()
                ),
            ));
        }
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(".{}.{}.tmp", name, random_hex(8)));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true).mode(mode);
    let mut f = opts.open(&tmp)?;
    let res = (|| -> io::Result<()> {
        f.write_all(data)?;
        f.sync_all()?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        drop(f);
        fs::rename(&tmp, path)?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Check the effective UID of a connected Unix peer. Returns the uid or an
/// error if it cannot be established. Uses SO_PEERCRED on Linux and
/// getpeereid on macOS/BSD.
pub fn unix_peer_uid(fd: i32) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid as u32)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        let _ = fd;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credential check is unavailable on this platform",
        ))
    }
}

/// Returns true when the process exists (EPERM counts as alive, mirroring
/// signal-0 probing in v1.17.0).
pub fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Reject paths with a component that is a symlink below `root` (defense in
/// depth for update/backup snapshot operations).
pub fn ensure_no_symlink_components(root: &Path, path: &Path) -> io::Result<()> {
    let rel = path.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} escapes root {}", path.display(), root.display()),
        )
    })?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink path component {}", cur.display()),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn path_display_clean(p: &Path) -> String {
    let bytes = p.as_os_str().as_bytes();
    String::from_utf8_lossy(bytes).to_string()
}

pub fn sync_dir(path: &Path) {
    if let Ok(dir) = File::open(path) {
        let _ = dir.sync_all();
    }
}

pub fn fd_of_file(f: &File) -> i32 {
    f.as_raw_fd()
}

pub fn file_exists(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|md| md.is_file())
        .unwrap_or(false)
}
