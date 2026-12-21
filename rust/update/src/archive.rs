//! Safe extraction of the macOS `.app` bundle package.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use zip::ZipArchive;

use crate::error::{Result, UpdateError};

const MAX_ENTRIES: usize = 20_000;
const MAX_SINGLE_FILE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ExtractedBundle {
    pub dest_root: PathBuf,
    pub bundle_dir: PathBuf,
    pub total_uncompressed: u64,
    pub entries: usize,
}

fn sanitize_components(name: &str) -> Result<Vec<String>> {
    if name.is_empty() || name.len() > 1024 {
        return Err(UpdateError::new("archive entry has an invalid name length"));
    }
    if name.contains('\\') || name.contains('\0') || name.starts_with('/') {
        return Err(UpdateError::new(format!(
            "archive entry {name:?} uses an unsafe path"
        )));
    }
    let mut out = Vec::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| UpdateError::new("archive entry name is not valid UTF-8"))?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(UpdateError::new(
                        "archive entry contains traversal components",
                    ));
                }
                out.push(s.to_string());
            }
            Component::CurDir => {}
            _ => {
                return Err(UpdateError::new(format!(
                    "archive entry {name:?} contains absolute or parent path components"
                )));
            }
        }
    }
    if out.is_empty() {
        return Err(UpdateError::new("archive entry has an empty path"));
    }
    Ok(out)
}

/// Extract a zip containing a single top-level `Singctl.app` bundle. Rejects
/// symlinks, special files, path traversal, duplicates, excessive entry counts
/// and excessive uncompressed size. Permissions are normalised: directories
/// 0755, executables 0755, other files 0644 (no setuid/setgid bits).
pub fn extract_macos_bundle(
    zip_path: &Path,
    dest_root: &Path,
    max_uncompressed: u64,
) -> Result<ExtractedBundle> {
    let file = File::open(zip_path)
        .map_err(|e| UpdateError::new(format!("could not open update package: {e}")))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| UpdateError::new(format!("update package is not a valid zip archive: {e}")))?;
    if archive.is_empty() {
        return Err(UpdateError::new("update package archive is empty"));
    }
    if archive.len() > MAX_ENTRIES {
        return Err(UpdateError::new(
            "update package contains too many archive entries",
        ));
    }
    fs::create_dir_all(dest_root)?;
    fs::set_permissions(dest_root, fs::Permissions::from_mode(0o700))?;

    let mut total = 0u64;
    let mut count = 0usize;
    let mut seen_paths = std::collections::HashSet::new();

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| UpdateError::new(format!("invalid update package entry: {e}")))?;
        let raw_name = entry.name().to_string();
        let is_dir = entry.is_dir();
        let mut parts = sanitize_components(&raw_name)?;
        if parts.first().map(String::as_str) != Some("Singctl.app") {
            return Err(UpdateError::new(format!(
                "update package entry {raw_name:?} is outside the expected Singctl.app bundle"
            )));
        }
        if raw_name.ends_with('/') && !is_dir {
            // Names ending in slash are directories even if mode says otherwise.
        }
        if parts.len() == 1 && !is_dir {
            return Err(UpdateError::new(
                "update package contains a non-directory Singctl.app entry",
            ));
        }
        if is_dir && !raw_name.ends_with('/') {
            // Directory entries may omit the trailing slash; components still
            // identify them.
        }
        let unix_mode = entry.unix_mode();
        if let Some(mode) = unix_mode {
            let kind = mode & 0o170000;
            // 0 means no type bits recorded; otherwise require regular or dir.
            if kind != 0 && kind != 0o100000 && kind != 0o040000 {
                return Err(UpdateError::new(format!(
                    "update package entry {raw_name:?} is not a regular file or directory (symlinks and special files are forbidden)"
                )));
            }
            if kind == 0o040000 && !is_dir {
                // Trust the type bits only if zip agrees; disagreement is malformed.
                return Err(UpdateError::new(format!(
                    "update package entry {raw_name:?} has an inconsistent directory mode"
                )));
            }
        }
        if entry.is_symlink() {
            return Err(UpdateError::new(format!(
                "update package entry {raw_name:?} is a symlink, which is forbidden"
            )));
        }

        let rel_path: PathBuf = parts.iter().collect();
        let dest = dest_root.join(&rel_path);
        if !seen_paths.insert(rel_path.clone()) {
            return Err(UpdateError::new(format!(
                "update package contains duplicate entry {raw_name:?}"
            )));
        }
        if is_dir {
            if dest.exists() && !dest.is_dir() {
                return Err(UpdateError::new(format!(
                    "update package path conflict at {raw_name:?}"
                )));
            }
            fs::create_dir_all(&dest)?;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
            parts.clear();
            count += 1;
            continue;
        }

        let declared = entry.size();
        if declared > MAX_SINGLE_FILE || declared > max_uncompressed {
            return Err(UpdateError::new(format!(
                "update package entry {raw_name:?} is too large"
            )));
        }
        total = total
            .checked_add(declared)
            .filter(|t| *t <= max_uncompressed)
            .ok_or_else(|| UpdateError::new("update package expands beyond the allowed size"))?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let mut out = opts.open(&dest).map_err(|e| {
            UpdateError::new(format!("could not create extracted file {raw_name:?}: {e}"))
        })?;
        let mut written = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| UpdateError::new(format!("could not read archive entry: {e}")))?;
            if n == 0 {
                break;
            }
            written += n as u64;
            if written > declared || total_with_extra(total - declared, written) > max_uncompressed
            {
                return Err(UpdateError::new(
                    "update package expands beyond its declared size",
                ));
            }
            out.write_all(&buf[..n])?;
        }
        if written != declared {
            return Err(UpdateError::new(format!(
                "update package entry {raw_name:?} size does not match its header"
            )));
        }
        out.sync_all()?;
        drop(out);
        let executable = unix_mode.is_some_and(|m| m & 0o111 != 0);
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(&dest, fs::Permissions::from_mode(mode))?;
        count += 1;
    }

    let bundle_dir = dest_root.join("Singctl.app");
    if !bundle_dir.is_dir() {
        return Err(UpdateError::new(
            "update package did not extract a Singctl.app directory",
        ));
    }
    let info = bundle_dir.join("Contents").join("Info.plist");
    match fs::symlink_metadata(&info) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        _ => {
            return Err(UpdateError::new(
                "update package Singctl.app is missing Contents/Info.plist",
            ));
        }
    }
    Ok(ExtractedBundle {
        dest_root: dest_root.to_path_buf(),
        bundle_dir,
        total_uncompressed: total,
        entries: count,
    })
}

fn total_with_extra(base_without_entry: u64, extra: u64) -> u64 {
    base_without_entry.saturating_add(extra)
}
