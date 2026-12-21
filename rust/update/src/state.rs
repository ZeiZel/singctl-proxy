//! Update cache, consent tokens and exclusive locking in
//! `$SINGCTL_CONFIG_DIR` (default `~/.config/singctl`).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdateError};
use crate::github::{Offer, Policy, ReleaseInfo};

pub const STATE_SCHEMA: u32 = 1;
pub const STATE_FILE: &str = "update-state.json";
pub const LOCK_FILE: &str = "lock";
pub const JOURNAL_FILE: &str = "operation.json";
const MAX_STATE_BYTES: u64 = 2 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions and only reads process credentials.
    unsafe { libc::geteuid() }
}

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf)
        .map_err(|e| UpdateError::new(format!("could not obtain OS randomness: {e}")))?;
    Ok(crate::sign::hex_encode(&buf))
}

pub fn unique_suffix() -> String {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let rand_part = random_hex(8).unwrap_or_else(|_| format!("{n:016x}"));
    format!("{}-{}-{}", std::process::id(), n, rand_part)
}

/// Resolve the config/state directory from an explicit override, then
/// `SINGCTL_CONFIG_DIR`, then `$HOME/.config/singctl`.
pub fn resolve_config_dir(
    explicit: Option<&Path>,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf> {
    let raw = if let Some(path) = explicit {
        path.to_path_buf()
    } else if let Some(value) = getenv("SINGCTL_CONFIG_DIR")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        PathBuf::from(value)
    } else {
        let home = getenv("HOME")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| UpdateError::new("cannot resolve config directory: HOME is not set"))?;
        PathBuf::from(home).join(".config").join("singctl")
    };
    if raw.is_relative() {
        let cwd = std::env::current_dir()
            .map_err(|e| UpdateError::new(format!("cannot resolve current directory: {e}")))?;
        Ok(cwd.join(raw))
    } else {
        Ok(raw)
    }
}

pub fn resolve_config_dir_from_env() -> Result<PathBuf> {
    resolve_config_dir(None, &|key| std::env::var(key).ok())
}

#[derive(Debug, Clone)]
pub struct UpdatePaths {
    pub config_dir: PathBuf,
    pub update_dir: PathBuf,
}

impl UpdatePaths {
    pub fn new(config_dir: PathBuf) -> Self {
        let update_dir = config_dir.join("update");
        Self {
            config_dir,
            update_dir,
        }
    }

    pub fn state_file(&self) -> PathBuf {
        self.update_dir.join(STATE_FILE)
    }

    pub fn lock_file(&self) -> PathBuf {
        self.update_dir.join(LOCK_FILE)
    }

    pub fn journal_file(&self) -> PathBuf {
        self.update_dir.join(JOURNAL_FILE)
    }

    pub fn ensure(&self) -> Result<()> {
        ensure_private_dir(&self.config_dir, &[0o700, 0o755, 0o750])?;
        ensure_private_dir(&self.update_dir, &[0o700])?;
        fs::set_permissions(&self.update_dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path, allowed_modes: &[u32]) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(UpdateError::new(format!(
                    "refusing symlinked state directory {}",
                    dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(UpdateError::new(format!(
                    "state path {} is not a directory",
                    dir.display()
                )));
            }
            if meta.uid() != current_euid() {
                return Err(UpdateError::new(format!(
                    "state directory {} is owned by another user",
                    dir.display()
                )));
            }
            let mode = meta.mode() & 0o777;
            if mode & 0o022 != 0 {
                return Err(UpdateError::new(format!(
                    "state directory {} is writable by group or others (mode {:o})",
                    dir.display(),
                    mode
                )));
            }
            if !allowed_modes.contains(&mode) && dir.ends_with("update") {
                // The update subdirectory is always normalised to 0700.
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir).map_err(|e| {
                UpdateError::new(format!(
                    "could not create state directory {}: {e}",
                    dir.display()
                ))
            })?;
            // Directory permissions are subject to umask; enforce them.
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(UpdateError::new(format!(
                        "state directory {} appeared as a non-directory",
                        dir.display()
                    )));
                }
                Ok(meta) => {
                    if meta.uid() != current_euid() {
                        return Err(UpdateError::new(format!(
                            "state directory {} is owned by another user",
                            dir.display()
                        )));
                    }
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
                }
                Err(e) => {
                    return Err(UpdateError::new(format!(
                        "could not inspect state directory {}: {e}",
                        dir.display()
                    )));
                }
            }
            Ok(())
        }
        Err(err) => Err(UpdateError::new(format!(
            "could not inspect state directory {}: {err}",
            dir.display()
        ))),
    }
}

/// Exclusive advisory lock on `<config>/update/lock`.
pub struct UpdateLock {
    file: File,
}

impl UpdateLock {
    pub fn try_acquire(paths: &UpdatePaths) -> Result<Option<Self>> {
        paths.ensure()?;
        let path = paths.lock_file();
        reject_unsafe_existing(&path, true)?;
        let mut opts = OpenOptions::new();
        opts.read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = opts
            .open(&path)
            .map_err(|e| UpdateError::new(format!("could not open update lock: {e}")))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != current_euid() {
            return Err(UpdateError::new(
                "update lock file is not a regular user-owned file",
            ));
        }
        if meta.mode() & 0o077 != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(UpdateError::new(format!(
                "could not lock update state: {e}"
            ))),
        }
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

fn reject_unsafe_existing(path: &Path, must_be_regular: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(UpdateError::new(format!(
                    "refusing symlinked update state file {}",
                    path.display()
                )));
            }
            if must_be_regular && !meta.is_file() {
                return Err(UpdateError::new(format!(
                    "update state path {} is not a regular file",
                    path.display()
                )));
            }
            if meta.uid() != current_euid() {
                return Err(UpdateError::new(format!(
                    "update state file {} is owned by another user",
                    path.display()
                )));
            }
            if meta.is_file() && meta.mode() & 0o077 != 0 {
                return Err(UpdateError::new(format!(
                    "update state file {} has unsafe permissions (mode {:o})",
                    path.display(),
                    meta.mode() & 0o777
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(UpdateError::new(format!(
            "could not inspect {}: {err}",
            path.display()
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateState {
    pub schema: u32,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub cached_release: Option<ReleaseInfo>,
    #[serde(default)]
    pub offer: Option<Offer>,
    #[serde(default)]
    pub offer_checked_at: Option<i64>,
    #[serde(default)]
    pub last_check_at: Option<i64>,
    #[serde(default)]
    pub next_auto_check_at: Option<i64>,
    #[serde(default)]
    pub deferred_until: Option<i64>,
    #[serde(default)]
    pub skipped_version: Option<String>,
    #[serde(default)]
    pub backoff_until: Option<i64>,
    #[serde(default)]
    pub backoff_message: Option<String>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            schema: STATE_SCHEMA,
            etag: None,
            cached_release: None,
            offer: None,
            offer_checked_at: None,
            last_check_at: None,
            next_auto_check_at: None,
            deferred_until: None,
            skipped_version: None,
            backoff_until: None,
            backoff_message: None,
        }
    }
}

impl UpdateState {
    pub fn load(paths: &UpdatePaths) -> Result<Self> {
        let path = paths.state_file();
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(UpdateError::new(format!(
                        "refusing symlinked update state file {}",
                        path.display()
                    )));
                }
                if !meta.is_file() || meta.uid() != current_euid() {
                    return Err(UpdateError::new(format!(
                        "update state file {} is not a regular user-owned file",
                        path.display()
                    )));
                }
                if meta.len() > MAX_STATE_BYTES {
                    return Err(UpdateError::new(format!(
                        "update state file {} is too large",
                        path.display()
                    )));
                }
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&path)
                    .map_err(|e| {
                        UpdateError::new(format!(
                            "could not read update state {}: {e}",
                            path.display()
                        ))
                    })?;
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                let state: UpdateState = serde_json::from_slice(&data).map_err(|e| {
                    UpdateError::new(format!(
                        "update state file {} is corrupt ({e}); the original file is preserved for recovery",
                        path.display()
                    ))
                })?;
                if state.schema != STATE_SCHEMA {
                    return Err(UpdateError::new(format!(
                        "update state file {} has unsupported schema {}",
                        path.display(),
                        state.schema
                    )));
                }
                Ok(state)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(UpdateError::new(format!(
                "could not inspect update state {}: {err}",
                path.display()
            ))),
        }
    }

    pub fn save(&self, paths: &UpdatePaths) -> Result<()> {
        paths.ensure()?;
        let path = paths.state_file();
        reject_unsafe_existing(&path, true)?;
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| UpdateError::new(format!("could not encode update state: {e}")))?;
        atomic_write_private(&paths.update_dir, &path, &data)
    }
}

/// Write `data` to `dir/<name>` atomically with mode 0600, refusing symlinks.
pub fn atomic_write_private(dir: &Path, target: &Path, data: &[u8]) -> Result<()> {
    let tmp_name = format!(".tmp-{}", unique_suffix());
    let tmp_path = dir.join(tmp_name);
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = opts.open(&tmp_path).map_err(|e| {
        UpdateError::new(format!(
            "could not create temporary state file in {}: {e}",
            dir.display()
        ))
    })?;
    let write_result = (|| -> Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        if let Ok(meta) = fs::symlink_metadata(target) {
            if meta.file_type().is_symlink() {
                return Err(UpdateError::new(format!(
                    "refusing to replace symlinked state file {}",
                    target.display()
                )));
            }
        }
        fs::rename(&tmp_path, target).map_err(|e| {
            UpdateError::new(format!("could not replace {}: {e}", target.display()))
        })?;
        if let Ok(dir_file) = File::open(dir) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Compute the next automatic check time: 24 hours plus a small random shift
/// within +/- `auto_jitter_secs`, unless the caller supplies a fixed shift.
pub fn next_auto_time_after_success(
    now_unix: i64,
    policy: &Policy,
    jitter_override: Option<i64>,
) -> Result<i64> {
    let jitter = match jitter_override {
        Some(value) => value,
        None => {
            let mut buf = [0u8; 8];
            getrandom::getrandom(&mut buf)
                .map_err(|e| UpdateError::new(format!("could not obtain OS randomness: {e}")))?;
            let raw = u64::from_le_bytes(buf);
            let span = (policy.auto_jitter_secs.max(0) as u64) * 2 + 1;
            (raw % span) as i64 - policy.auto_jitter_secs
        }
    };
    let jitter = jitter.clamp(
        -policy.auto_jitter_secs.abs(),
        policy.auto_jitter_secs.abs(),
    );
    Ok(now_unix + policy.auto_interval_secs + jitter)
}

/// Recover or remove leftover atomic-write temp files in the update dir.
pub fn cleanup_stale_temp_files(paths: &UpdatePaths) {
    let Ok(entries) = fs::read_dir(&paths.update_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(".tmp-") || name.starts_with(".journal-") {
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.is_file() && meta.uid() == current_euid() {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}
