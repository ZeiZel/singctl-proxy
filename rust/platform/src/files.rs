use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DIR_MODE: u32 = 0o700;
pub const FILE_MODE: u32 = 0o600;
pub const PUBLIC_FILE_MODE: u32 = 0o644;
pub const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn apple_root_alias_target(alias: &str) -> Option<&'static str> {
    match alias {
        "/var" => Some("/private/var"),
        "/tmp" => Some("/private/tmp"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn apple_alias_values_allowed(
    alias: &str,
    link_target: &Path,
    link_uid: u32,
    target_is_dir: bool,
    target_is_symlink: bool,
    target_uid: u32,
    private_is_dir: bool,
    private_is_symlink: bool,
    private_uid: u32,
) -> bool {
    let Some(want) = apple_root_alias_target(alias) else {
        return false;
    };
    if link_uid != 0 {
        return false;
    }
    let abs_target = if link_target.is_absolute() {
        link_target.to_path_buf()
    } else {
        Path::new("/").join(link_target)
    };
    if abs_target != Path::new(want) {
        return false;
    }
    target_is_dir
        && !target_is_symlink
        && target_uid == 0
        && private_is_dir
        && !private_is_symlink
        && private_uid == 0
}

/// On macOS, `/var` -> `private/var` and `/tmp` -> `private/tmp` are Apple
/// root-owned system aliases present on every install. Allow only those two
/// verified aliases; every other symlinked ancestor stays rejected.
#[cfg(target_os = "macos")]
fn allowed_macos_root_alias(cur: &Path, link_meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(alias) = cur.to_str() else {
        return false;
    };
    let Some(want) = apple_root_alias_target(alias) else {
        return false;
    };
    let Ok(link_target) = fs::read_link(cur) else {
        return false;
    };
    let Ok(private_meta) = fs::symlink_metadata("/private") else {
        return false;
    };
    let Ok(target_meta) = fs::symlink_metadata(want) else {
        return false;
    };
    apple_alias_values_allowed(
        alias,
        &link_target,
        link_meta.uid(),
        target_meta.is_dir(),
        target_meta.file_type().is_symlink(),
        target_meta.uid(),
        private_meta.is_dir(),
        private_meta.file_type().is_symlink(),
        private_meta.uid(),
    )
}

#[cfg(not(target_os = "macos"))]
fn allowed_macos_root_alias(_cur: &Path, _link_meta: &fs::Metadata) -> bool {
    false
}

/// Reject any existing symlink component in an absolute path, including the
/// final component. Relative paths are resolved against the current directory
/// only for this check; callers that create files still use the original path.
pub fn reject_symlink_ancestors(path: &Path) -> Result<(), String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("platform: current_dir: {e}"))?
            .join(path)
    };
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => {
                cur.push(Path::new("/"));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(part) => {
                cur.push(part);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() && !allowed_macos_root_alias(&cur, &meta) {
                            return Err(format!(
                                "platform: refusing symlinked path component {}",
                                cur.display()
                            ));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        // Missing components below this point do not exist.
                        break;
                    }
                    Err(e) => {
                        return Err(format!("platform: stat {}: {e}", cur.display()));
                    }
                }
            }
            Component::Prefix(_) => {}
        }
    }
    Ok(())
}

pub fn require_owner_uid(path: &Path, uid: u32) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("platform: stat {}: {e}", path.display()))?;
    if meta.uid() != uid {
        return Err(format!(
            "platform: refusing {} owned by uid {} (expected uid {})",
            path.display(),
            meta.uid(),
            uid
        ));
    }
    Ok(())
}

/// Non-root processes must own the state files/directories they use. Root is
/// allowed to operate on a user-owned config dir (root daemon with user state)
/// unless a caller explicitly requires strict ownership.
fn reject_wrong_owner(path: &Path, meta: &fs::Metadata) -> Result<(), String> {
    let me = euid();
    if me != 0 && meta.uid() != me {
        return Err(format!(
            "platform: refusing {} owned by uid {} (expected uid {})",
            path.display(),
            meta.uid(),
            me
        ));
    }
    Ok(())
}

pub fn ensure_private_dir(path: &Path) -> Result<(), String> {
    ensure_dir(path, DIR_MODE)
}

pub fn ensure_dir(path: &Path, mode: u32) -> Result<(), String> {
    reject_symlink_ancestors(path)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "platform: refusing symlinked directory {}",
                path.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "platform: path {} is not a directory",
                path.display()
            ));
        }
        reject_wrong_owner(path, &meta)?;
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        reject_symlink_ancestors(parent)?;
    }
    fs::create_dir_all(path)
        .map_err(|e| format!("platform: create directory {}: {e}", path.display()))?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("platform: stat directory {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "platform: {} is not a regular directory",
            path.display()
        ));
    }
    reject_wrong_owner(path, &meta)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("platform: chmod directory {}: {e}", path.display()))?;
    Ok(())
}

pub fn safe_component(rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!("platform: refusing absolute path {rel}"));
    }
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            _ => return Err(format!("platform: refusing unsafe path {rel}")),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("platform: refusing empty path".to_string());
    }
    Ok(out)
}

pub fn check_no_symlink_leaf(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "platform: refusing to follow symlink {}",
            path.display()
        ));
    }
    Ok(())
}

pub fn read_limited(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    reject_symlink_ancestors(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "platform: refusing to read symlinked file {}",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "platform: {} is not a regular file",
                    path.display()
                ));
            }
            if meta.len() > max {
                return Err(format!(
                    "platform: {} exceeds {} bytes",
                    path.display(),
                    max
                ));
            }
            reject_wrong_owner(path, &meta)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("platform: stat {}: {e}", path.display())),
    }
    let mut f =
        fs::File::open(path).map_err(|e| format!("platform: open {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    std::io::Read::by_ref(&mut f)
        .take(max + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("platform: read {}: {e}", path.display()))?;
    if buf.len() as u64 > max {
        return Err(format!(
            "platform: {} exceeds {} bytes",
            path.display(),
            max
        ));
    }
    Ok(Some(buf))
}

/// Atomically replace `path` with `data` using a same-directory O_EXCL temp
/// file. Refuses a symlinked destination and fsyncs the file before rename.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("platform: {} has no parent directory", path.display()))?;
    reject_symlink_ancestors(parent)?;
    if !parent.exists() {
        ensure_dir(parent, 0o700)?;
    }
    reject_symlink_ancestors(parent)?;
    let pmeta = fs::symlink_metadata(parent)
        .map_err(|e| format!("platform: stat directory {}: {e}", parent.display()))?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(format!(
            "platform: {} is not a regular directory",
            parent.display()
        ));
    }
    reject_wrong_owner(parent, &pmeta)?;
    check_no_symlink_leaf(path)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        reject_wrong_owner(path, &meta)?;
    }
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| format!("platform: invalid file name {}", path.display()))?;
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        name,
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = parent.join(tmp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true).mode(mode);
    let mut f = opts
        .open(&tmp)
        .map_err(|e| format!("platform: create temp file {}: {e}", tmp.display()))?;
    let result = (|| {
        f.write_all(data)
            .map_err(|e| format!("platform: write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("platform: fsync {}: {e}", tmp.display()))?;
        drop(f);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("platform: chmod {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| {
            format!(
                "platform: rename {} -> {}: {e}",
                tmp.display(),
                path.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    if result.is_ok()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    result
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write(path, data, FILE_MODE)
}

pub fn write_public(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write(path, data, PUBLIC_FILE_MODE)
}

pub fn remove_if_exists(path: &Path) -> Result<(), String> {
    reject_symlink_ancestors(path)?;
    check_no_symlink_leaf(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            reject_wrong_owner(path, &meta)?;
            if meta.is_dir() {
                return Err(format!(
                    "platform: refusing to remove directory as file {}",
                    path.display()
                ));
            }
            fs::remove_file(path).map_err(|e| format!("platform: remove {}: {e}", path.display()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("platform: stat {}: {e}", path.display())),
    }
}

pub fn temp_sibling(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
    reject_symlink_ancestors(parent)?;
    if !parent.exists() {
        ensure_dir(parent, 0o700)?;
    }
    for _ in 0..32 {
        let p = parent.join(format!(
            "{}{}.{}",
            prefix,
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&p)
        {
            Ok(_) => {
                let _ = fs::remove_file(&p);
                return Ok(p);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("platform: reserve temp path {}: {e}", p.display())),
        }
    }
    Err("platform: could not allocate a unique temp path".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_alias_validation_only_accepts_exact_root_owned_aliases() {
        assert_eq!(apple_root_alias_target("/var"), Some("/private/var"));
        assert_eq!(apple_root_alias_target("/tmp"), Some("/private/tmp"));
        assert_eq!(apple_root_alias_target("/var/folders"), None);
        assert_eq!(apple_root_alias_target("/tmp/x"), None);
        assert_eq!(apple_root_alias_target("/etc"), None);
        let ok = |alias: &str, target: &str, link_uid: u32, target_uid: u32, priv_uid: u32| {
            apple_alias_values_allowed(
                alias,
                Path::new(target),
                link_uid,
                true,
                false,
                target_uid,
                true,
                false,
                priv_uid,
            )
        };
        assert!(ok("/var", "private/var", 0, 0, 0));
        assert!(ok("/var", "/private/var", 0, 0, 0));
        assert!(ok("/tmp", "private/tmp", 0, 0, 0));
        assert!(ok("/tmp", "/private/tmp", 0, 0, 0));
        // Wrong target, wrong alias path, non-root owner, non-dir, symlinked
        // target, or wrong /private owner are all rejected.
        assert!(!ok("/var", "private/tmp", 0, 0, 0));
        assert!(!ok("/var", "/tmp", 0, 0, 0));
        assert!(!ok("/var", "private/var/..", 0, 0, 0));
        assert!(!ok("/var/folders", "private/var", 0, 0, 0));
        assert!(!ok("/var", "private/var", 501, 0, 0));
        assert!(!ok("/var", "private/var", 0, 501, 0));
        assert!(!ok("/var", "private/var", 0, 0, 501));
        assert!(!apple_alias_values_allowed(
            "/var",
            Path::new("private/var"),
            0,
            false,
            false,
            0,
            true,
            false,
            0
        ));
        assert!(!apple_alias_values_allowed(
            "/tmp",
            Path::new("private/tmp"),
            0,
            true,
            true,
            0,
            true,
            false,
            0
        ));
        assert!(!apple_alias_values_allowed(
            "/tmp",
            Path::new("private/tmp"),
            0,
            true,
            false,
            0,
            false,
            false,
            0
        ));
        assert!(!apple_alias_values_allowed(
            "/tmp",
            Path::new("private/tmp"),
            0,
            true,
            false,
            0,
            true,
            true,
            0
        ));
    }
}
