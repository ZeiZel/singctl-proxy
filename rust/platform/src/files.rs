use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DIR_MODE: u32 = 0o700;
pub const FILE_MODE: u32 = 0o600;
pub const PUBLIC_FILE_MODE: u32 = 0o644;
pub const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "platform: refusing symlinked state directory {}",
                path.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "platform: state path {} is not a directory",
                path.display()
            ));
        }
        return Ok(());
    }
    fs::create_dir_all(path)
        .map_err(|e| format!("platform: create state directory {}: {e}", path.display()))?;
    // create_dir_all follows existing parent symlinks; verify the final path.
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("platform: stat state directory {}: {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "platform: state path {} is not a directory",
            path.display()
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(DIR_MODE))
        .map_err(|e| format!("platform: chmod state directory {}: {e}", path.display()))?;
    Ok(())
}

pub fn ensure_dir(path: &Path, mode: u32) -> Result<(), String> {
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
        return Ok(());
    }
    fs::create_dir_all(path)
        .map_err(|e| format!("platform: create directory {}: {e}", path.display()))?;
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
    fs::create_dir_all(parent)
        .map_err(|e| format!("platform: create directory {}: {e}", parent.display()))?;
    check_no_symlink_leaf(path)?;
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
    match fs::symlink_metadata(path) {
        Ok(meta) => {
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
    fs::create_dir_all(parent)
        .map_err(|e| format!("platform: create directory {}: {e}", parent.display()))?;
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
