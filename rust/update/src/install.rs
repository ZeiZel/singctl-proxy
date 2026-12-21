//! Consent-gated download, staging, atomic replacement, verification, rollback
//! and crash recovery for `singctl update install`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::extract_macos_bundle;
use crate::error::{Result, UpdateError};
use crate::github::{
    CheckOutcome, Offer, ReleaseInfo, build_offer, fetch_latest_release, fetch_verified_manifest,
    package_asset_url,
};
use crate::http::HttpsClient;
use crate::manifest::{Artifact, VerifiedManifest, normalize_version};
use crate::platform::{
    BundleInfo, InstallUnit, ServiceStartSpec, ServiceStatus, SignatureIdentity, SnapshotEntry,
    check_binary_version, compare_identities, detect_install_unit, ensure_free_space,
    query_service, read_macos_bundle_info, restore_config_files, snapshot_config_files,
    start_and_verify_service, stop_service, validate_bundle_matches_version, validate_linux_target,
    validate_macos_bundle_target,
};
use crate::reply::ActionResult;
use crate::runtime::Ctx;
use crate::sign::hex_encode;
use crate::state::{
    UpdateLock, UpdateState, atomic_write_private, current_euid, next_auto_time_after_success,
    random_hex,
};

const JOURNAL_SCHEMA: u32 = 1;
const OP_DIR_PREFIX: &str = ".singctl-update-op-";
const MAX_JOURNAL_BYTES: u64 = 1024 * 1024;
const CANCEL_MESSAGE: &str = "Update cancelled before installation; previous version kept";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    schema: u32,
    stage: String,
    op_dir: PathBuf,
    target: PathBuf,
    unit_kind: String,
    old_version: String,
    new_version: String,
    token: String,
    backup_unit: PathBuf,
    staged_unit: PathBuf,
    config_backup_dir: PathBuf,
    snapshot: Vec<SnapshotEntry>,
    service_was_running: bool,
    previous_mode: Option<String>,
    previous_pid: Option<u32>,
    previous_identity: Option<SignatureIdentity>,
}

struct Staged {
    op_dir: PathBuf,
    staged_unit: PathBuf,
    backup_unit: PathBuf,
    config_backup_dir: PathBuf,
}

fn make_op_dir(parent: &Path) -> Result<PathBuf> {
    for _ in 0..8 {
        let name = format!("{OP_DIR_PREFIX}{}", random_hex(12)?);
        let path = parent.join(name);
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&path) {
            Ok(()) => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(UpdateError::new(format!(
                    "could not create update staging directory in {}: {e}",
                    parent.display()
                )));
            }
        }
    }
    Err(UpdateError::new(
        "could not create a unique update staging directory",
    ))
}

fn verify_op_dir(ctx: &Ctx, op_dir: &Path, target_path: &Path) -> Result<()> {
    let parent = target_path
        .parent()
        .ok_or_else(|| UpdateError::new("installation target has no parent directory"))?;
    if op_dir.parent() != Some(parent) {
        return Err(UpdateError::new(
            "operation directory is not on the installation filesystem",
        ));
    }
    let name = op_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.starts_with(OP_DIR_PREFIX) {
        return Err(UpdateError::new(
            "operation directory does not have the expected private name",
        ));
    }
    let meta = fs::symlink_metadata(op_dir).map_err(|e| {
        UpdateError::new(format!(
            "could not inspect operation directory {}: {e}",
            op_dir.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(UpdateError::new("operation path is not a real directory"));
    }
    if meta.uid() != current_euid() {
        return Err(UpdateError::new(
            "operation directory is owned by another user",
        ));
    }
    let _ = ctx;
    Ok(())
}

fn cleanup_op_dir(ctx: &Ctx, op_dir: &Path, target_path: &Path) -> Result<()> {
    match verify_op_dir(ctx, op_dir, target_path) {
        Ok(()) => {}
        Err(err) => {
            if fs::symlink_metadata(op_dir).is_err() {
                return Ok(());
            }
            return Err(err);
        }
    }
    fs::remove_dir_all(op_dir).map_err(|e| {
        UpdateError::new(format!(
            "could not remove update temporary directory {}: {e}",
            op_dir.display()
        ))
    })?;
    if let Some(parent) = op_dir.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn write_journal(ctx: &Ctx, journal: &Journal) -> Result<()> {
    let data = serde_json::to_vec_pretty(journal)
        .map_err(|e| UpdateError::new(format!("could not encode update journal: {e}")))?;
    atomic_write_private(&ctx.paths.update_dir, &ctx.paths.journal_file(), &data)
}

fn load_journal(ctx: &Ctx) -> Result<Option<Journal>> {
    let path = ctx.paths.journal_file();
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(UpdateError::new(format!(
                "could not inspect update operation journal: {err}"
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != current_euid() {
        return Err(UpdateError::new(
            "update operation journal is not a regular user-owned file",
        ));
    }
    if meta.len() > MAX_JOURNAL_BYTES {
        return Err(UpdateError::new("update operation journal is too large"));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|e| UpdateError::new(format!("could not read update journal: {e}")))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let journal: Journal = serde_json::from_slice(&data).map_err(|e| {
        UpdateError::new(format!(
            "update operation journal is corrupt ({e}); file preserved at {}",
            path.display()
        ))
    })?;
    if journal.schema != JOURNAL_SCHEMA {
        return Err(UpdateError::new(
            "update operation journal has an unsupported schema",
        ));
    }
    Ok(Some(journal))
}

fn clear_journal(ctx: &Ctx) -> Result<()> {
    let path = ctx.paths.journal_file();
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() || meta.uid() != current_euid() {
                return Err(UpdateError::new(
                    "refusing to remove unsafe update journal path",
                ));
            }
            fs::remove_file(&path)
                .map_err(|e| UpdateError::new(format!("could not clear update journal: {e}")))?;
            if let Ok(dir) = File::open(&ctx.paths.update_dir) {
                let _ = dir.sync_all();
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(UpdateError::new(format!(
                "could not inspect journal: {err}"
            )));
        }
    }
    Ok(())
}

fn validate_journal(ctx: &Ctx, journal: &Journal) -> Result<InstallUnit> {
    let expected = detect_install_unit(
        &ctx.target,
        ctx.opts.install_target.as_deref(),
        &std::env::current_exe()
            .map_err(|e| UpdateError::new(format!("cannot resolve current executable: {e}")))?,
    )?;
    if expected.target_path() != journal.target.as_path() {
        return Err(UpdateError::new(format!(
            "interrupted update journal targets {} but the current installation is {}; refusing automatic recovery",
            journal.target.display(),
            expected.target_path().display()
        )));
    }
    if expected.kind_str() != journal.unit_kind {
        return Err(UpdateError::new(
            "interrupted update journal install kind does not match this platform",
        ));
    }
    verify_op_dir(ctx, &journal.op_dir, &journal.target)?;
    for path in [
        &journal.backup_unit,
        &journal.staged_unit,
        &journal.config_backup_dir,
    ] {
        if !path.starts_with(&journal.op_dir)
            || path.components().any(|c| matches!(c, Component::ParentDir))
        {
            return Err(UpdateError::new(
                "update journal references a path outside its operation directory",
            ));
        }
    }
    for entry in &journal.snapshot {
        if !crate::platform::SNAPSHOT_FILES.contains(&entry.name.as_str()) {
            return Err(UpdateError::new(
                "update journal references an unknown configuration file",
            ));
        }
    }
    if !matches!(
        journal.stage.as_str(),
        "prepared"
            | "stopping"
            | "stopped"
            | "moving_old"
            | "old_moved"
            | "replaced"
            | "verified"
            | "rolling_back"
            | "old_restored"
            | "committed"
    ) {
        return Err(UpdateError::new(format!(
            "update journal has an unknown stage {:?}",
            journal.stage
        )));
    }
    Ok(expected)
}

fn cleanup_orphan_op_dirs(ctx: &Ctx, target_path: &Path) -> Result<()> {
    let Some(parent) = target_path.parent() else {
        return Ok(());
    };
    let entries = match fs::read_dir(parent) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(OP_DIR_PREFIX) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && !meta.file_type().is_symlink() && meta.uid() == current_euid() {
                let _ = cleanup_op_dir(ctx, &path, target_path);
            }
        }
    }
    Ok(())
}

fn unit_executable(unit: &InstallUnit) -> Result<PathBuf> {
    match unit {
        InstallUnit::MacApp { bundle_root } => {
            Ok(read_macos_bundle_info(bundle_root)?.executable_path)
        }
        InstallUnit::LinuxBinary { binary_path } => Ok(binary_path.clone()),
    }
}

fn path_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                total = total.saturating_add(path_size(&entry.path()));
            }
        }
        return total;
    }
    0
}

fn artifact_from_offer(offer: &Offer) -> Artifact {
    Artifact {
        os: offer.target.os.clone(),
        arch: offer.target.arch.clone(),
        kind: offer.target.kind.clone(),
        filename: offer.filename.clone(),
        size: offer.size,
        sha256: offer.sha256.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn download_package(
    ctx: &Ctx,
    client: &HttpsClient,
    release: &ReleaseInfo,
    verified: &VerifiedManifest,
    artifact: &Artifact,
    dest: &Path,
) -> Result<()> {
    let policy = &ctx.opts.policy;
    let url = package_asset_url(release, &verified.manifest.version, artifact, policy)?;
    let mut response = client.get(
        &url,
        &[("Accept", "application/octet-stream")],
        &policy.allowed_hosts,
        policy.max_redirects,
    )?;
    if response.status != 200 {
        return Err(UpdateError::new(format!(
            "update package download failed with HTTP status {}",
            response.status
        )));
    }
    if let Some(length_raw) = response.headers.get("content-length") {
        let length: u64 = length_raw
            .trim()
            .parse()
            .map_err(|_| UpdateError::new("package response has an invalid Content-Length"))?;
        if length != artifact.size {
            return Err(UpdateError::new(format!(
                "package Content-Length {} does not match the signed size {}",
                length, artifact.size
            )));
        }
    }
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = opts
        .open(dest)
        .map_err(|e| UpdateError::new(format!("could not create staged package file: {e}")))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut last_progress = 0u64;
    let stream_result = {
        let mut sink = |chunk: &[u8]| -> Result<()> {
            if ctx.cancel_requested() {
                return Err(UpdateError::new(CANCEL_MESSAGE));
            }
            total += chunk.len() as u64;
            if total > artifact.size {
                return Err(UpdateError::new(format!(
                    "package download exceeds the signed size of {} bytes",
                    artifact.size
                )));
            }
            file.write_all(chunk)?;
            hasher.update(chunk);
            if total - last_progress >= 256 * 1024 || total == artifact.size {
                last_progress = total;
                ctx.progress(
                    "downloading",
                    "Downloading verified update package",
                    Some(total),
                    Some(artifact.size),
                );
            }
            Ok(())
        };
        response.stream_limited(artifact.size, &mut sink)
    };
    let stream_result = match stream_result {
        Ok(n) => n,
        Err(err) => {
            drop(file);
            let _ = fs::remove_file(dest);
            return Err(err);
        }
    };
    if stream_result != artifact.size {
        drop(file);
        let _ = fs::remove_file(dest);
        return Err(UpdateError::new(format!(
            "package download was {} bytes, expected {} bytes from the signed manifest",
            stream_result, artifact.size
        )));
    }
    file.sync_all()?;
    drop(file);
    let actual_hash = hex_encode(&hasher.finalize());
    if actual_hash != artifact.sha256 {
        let _ = fs::remove_file(dest);
        return Err(UpdateError::new(
            "downloaded package SHA-256 does not match the signed manifest; package discarded",
        ));
    }
    ctx.progress(
        "downloading",
        "Update package verified",
        Some(total),
        Some(artifact.size),
    );
    Ok(())
}

fn validate_existing_unit(
    ctx: &Ctx,
    unit: &InstallUnit,
) -> Result<(Option<BundleInfo>, Option<SignatureIdentity>, Option<u32>)> {
    match unit {
        InstallUnit::LinuxBinary { binary_path } => {
            validate_linux_target(binary_path, current_euid())?;
            let mode = fs::symlink_metadata(binary_path)?.mode() & 0o777;
            Ok((None, None, Some(mode)))
        }
        InstallUnit::MacApp { bundle_root } => {
            validate_macos_bundle_target(bundle_root, current_euid())?;
            let info = read_macos_bundle_info(bundle_root)?;
            validate_bundle_matches_version(&info, &ctx.current_label).map_err(|e| {
                UpdateError::new(format!(
                    "installed app bundle version does not match the running singctl: {}",
                    e.0
                ))
            })?;
            let identity = ctx
                .verifier
                .verify_bundle(bundle_root, &info)
                .map_err(|e| {
                    UpdateError::new(format!(
                        "installed app bundle cannot be verified for a trusted update: {}",
                        e.0
                    ))
                })?;
            Ok((Some(info), Some(identity), None))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_staging(
    ctx: &Ctx,
    client: &HttpsClient,
    release: &ReleaseInfo,
    verified: &VerifiedManifest,
    artifact: &Artifact,
    offer: &Offer,
    unit: &InstallUnit,
    existing_identity: Option<SignatureIdentity>,
    old_mode: Option<u32>,
) -> Result<Staged> {
    let target_path = unit.target_path();
    let parent = target_path
        .parent()
        .ok_or_else(|| UpdateError::new("installation target has no parent directory"))?;
    let existing_size = path_size(target_path);
    let max_uncompressed = artifact
        .size
        .saturating_mul(12)
        .clamp(64 * 1024 * 1024, 1024 * 1024 * 1024);
    let needed = artifact
        .size
        .saturating_add(max_uncompressed)
        .saturating_add(existing_size)
        .saturating_add(16 * 1024 * 1024);
    ensure_free_space(
        ctx.space.as_ref(),
        parent,
        needed,
        "the update download, staged copy and previous version backup",
    )?;

    let op_dir = make_op_dir(parent)?;
    let result = (|| -> Result<Staged> {
        let staged_dir = op_dir.join("staged");
        let backup_dir = op_dir.join("backup");
        let config_dir = op_dir.join("config");
        for dir in [&staged_dir, &backup_dir, &config_dir] {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700).create(dir).map_err(|e| {
                UpdateError::new(format!("could not create update staging directory: {e}"))
            })?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let package_path = op_dir.join(match unit {
            InstallUnit::MacApp { .. } => "package.zip",
            InstallUnit::LinuxBinary { .. } => "package.bin",
        });
        ctx.progress(
            "downloading",
            "Downloading verified update package",
            Some(0),
            Some(artifact.size),
        );
        download_package(ctx, client, release, verified, artifact, &package_path)?;
        if ctx.now() >= verified.expires_at_unix || ctx.now() >= offer.expires_at_unix {
            return Err(UpdateError::new(
                "update manifest expired during download; run update check again",
            ));
        }
        ctx.progress("staging", "Verifying and staging the update", None, None);
        match unit {
            InstallUnit::MacApp { .. } => {
                let extracted = extract_macos_bundle(&package_path, &staged_dir, max_uncompressed)?;
                let staged_bundle = extracted.bundle_dir;
                let info = read_macos_bundle_info(&staged_bundle)?;
                validate_bundle_matches_version(&info, &offer.version)?;
                let new_identity =
                    ctx.verifier
                        .verify_bundle(&staged_bundle, &info)
                        .map_err(|e| {
                            UpdateError::new(format!("new app bundle verification failed: {}", e.0))
                        })?;
                let old_identity = existing_identity.as_ref().ok_or_else(|| {
                    UpdateError::new("installed app bundle has no verified Developer ID identity")
                })?;
                compare_identities(old_identity, &new_identity)?;
                check_binary_version(
                    &info.executable_path,
                    &offer.version,
                    ctx.opts.binary_check_timeout,
                )
                .map_err(|e| {
                    UpdateError::new(format!("new app bundle health check failed: {}", e.0))
                })?;
                Ok(Staged {
                    op_dir: op_dir.clone(),
                    staged_unit: staged_bundle,
                    backup_unit: backup_dir.join("Singctl.app"),
                    config_backup_dir: config_dir,
                })
            }
            InstallUnit::LinuxBinary { .. } => {
                let staged_binary = staged_dir.join("singctl");
                fs::rename(&package_path, &staged_binary)?;
                let mode = old_mode.unwrap_or(0o755) & 0o777;
                fs::set_permissions(&staged_binary, fs::Permissions::from_mode(mode))?;
                if let Ok(file) = File::open(&staged_binary) {
                    let _ = file.sync_all();
                }
                check_binary_version(
                    &staged_binary,
                    &offer.version,
                    ctx.opts.binary_check_timeout,
                )
                .map_err(|e| {
                    UpdateError::new(format!("new singctl binary health check failed: {}", e.0))
                })?;
                Ok(Staged {
                    op_dir: op_dir.clone(),
                    staged_unit: staged_binary,
                    backup_unit: backup_dir.join("singctl.old"),
                    config_backup_dir: config_dir,
                })
            }
        }
    })();
    if result.is_err() {
        let _ = cleanup_op_dir(ctx, &op_dir, target_path);
    }
    result
}

pub(crate) fn install_confirmed(ctx: &Ctx, token: &str) -> ActionResult {
    let current = ctx.current_label.clone();
    let key = match ctx.key.clone() {
        Ok(key) => key,
        Err(err) => return ActionResult::error(err.0.clone()),
    };
    let client = match ctx.client.as_ref() {
        Ok(client) => client,
        Err(err) => return ActionResult::error(err.0.clone()),
    };
    let _lock = match UpdateLock::try_acquire(&ctx.paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return ActionResult::error(
                "another update check or installation is already in progress",
            );
        }
        Err(err) => return ActionResult::error(format!("could not lock update state: {}", err.0)),
    };
    if let Err(err) = recover_pending(ctx) {
        return ActionResult::error(format!(
            "could not recover a previously interrupted update: {}",
            err.0
        ));
    }
    let mut state = match UpdateState::load(&ctx.paths) {
        Ok(state) => state,
        Err(err) => return ActionResult::error(err.0),
    };
    let offer = match state.offer.clone() {
        Some(offer) => offer,
        None => {
            return ActionResult::error(
                "no pending update offer; run 'singctl update check --json' first",
            );
        }
    };
    if offer.token != token {
        return ActionResult::error(
            "confirmation token does not match the pending update offer; run update check and confirm the exact version again",
        );
    }
    if offer.target != ctx.target {
        return ActionResult::error(format!(
            "pending update offer targets {}, not this platform {}; run update check again",
            offer.target.label(),
            ctx.target.label()
        ));
    }
    let now = ctx.now();
    if now >= offer.expires_at_unix {
        return ActionResult::error("pending update offer has expired; run update check again");
    }
    let offer_version = match normalize_version(&offer.version) {
        Ok(v) => v,
        Err(err) => return ActionResult::error(err.0),
    };
    if offer_version <= ctx.current_version {
        return ActionResult::error(format!(
            "offered version {} is not newer than installed version {}; downgrades are forbidden",
            offer.version, current
        ));
    }

    // Revalidate freshness and the signed manifest before downloading anything.
    let etag = if state.cached_release.is_some() {
        state.etag.as_deref()
    } else {
        None
    };
    let fetched = match fetch_latest_release(client, &ctx.opts.policy, etag, now, &|d| ctx.sleep(d))
    {
        Ok(f) => f,
        Err(err) => {
            return ActionResult::error(format!(
                "could not revalidate the pending update with GitHub: {}",
                err.message
            ));
        }
    };
    let release = if fetched.not_modified {
        match state.cached_release.clone() {
            Some(r) => r,
            None => {
                return ActionResult::error(
                    "GitHub returned 304 for the update but no cached release metadata exists",
                );
            }
        }
    } else {
        state.cached_release = Some(fetched.release.clone());
        state.etag = fetched.etag.clone();
        fetched.release.clone()
    };
    let verified = match fetch_verified_manifest(client, &ctx.opts.policy, &release, &key, now) {
        Ok(v) => v,
        Err(err) => {
            return ActionResult::error(format!(
                "could not verify the signed update manifest: {}",
                err.0
            ));
        }
    };
    if now >= verified.expires_at_unix {
        return ActionResult::error("signed update manifest has expired; run update check again");
    }
    let fresh_offer = match build_offer(
        &release,
        &verified,
        &ctx.target,
        &ctx.current_version,
        &ctx.opts.policy,
    ) {
        Ok(CheckOutcome::Available(o)) => o,
        Ok(CheckOutcome::Current { .. }) => {
            return ActionResult::error(
                "the offered release is no longer newer than the installed version; run update check again",
            );
        }
        Ok(CheckOutcome::Ignored { reason }) => {
            return ActionResult::error(format!(
                "the offered release is no longer eligible ({reason}); run update check again"
            ));
        }
        Err(err) => return ActionResult::error(err.0),
    };
    if fresh_offer.version != offer.version
        || fresh_offer.token != offer.token
        || fresh_offer.target != offer.target
        || fresh_offer.filename != offer.filename
        || fresh_offer.sha256 != offer.sha256
        || fresh_offer.size != offer.size
        || fresh_offer.token != token
    {
        return ActionResult::error(
            "the update offer changed since it was confirmed (version, platform or package hash); run update check and confirm again",
        );
    }

    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return ActionResult::error(format!("cannot resolve current executable: {e}")),
    };
    let unit = match detect_install_unit(
        &ctx.target,
        ctx.opts.install_target.as_deref(),
        &current_exe,
    ) {
        Ok(unit) => unit,
        Err(err) => return ActionResult::error(format!("update not possible: {}", err.0)),
    };
    let (existing_info, existing_identity, old_mode) = match validate_existing_unit(ctx, &unit) {
        Ok(v) => v,
        Err(err) => return ActionResult::error(format!("update not possible: {}", err.0)),
    };
    let _ = existing_info;
    let artifact = match verified.manifest.select_artifact(&ctx.target) {
        Ok(a) => a.clone(),
        Err(err) => return ActionResult::error(err.0),
    };
    if artifact_from_offer(&fresh_offer) != artifact {
        return ActionResult::error(
            "verified artifact no longer matches the confirmed offer; run update check again",
        );
    }

    let staged = match prepare_staging(
        ctx,
        client,
        &release,
        &verified,
        &artifact,
        &fresh_offer,
        &unit,
        existing_identity.clone(),
        old_mode,
    ) {
        Ok(s) => s,
        Err(err) => return ActionResult::error(err.0),
    };

    let prev_service: Option<ServiceStatus> =
        match query_service(&ctx.config_dir, ctx.opts.service_command_timeout) {
            Ok(s) => s,
            Err(err) => {
                let _ = cleanup_op_dir(ctx, &staged.op_dir, unit.target_path());
                return ActionResult::error(format!(
                    "could not inspect the running service before update: {}",
                    err.0
                ));
            }
        };

    let snapshot =
        match snapshot_config_files(&ctx.config_dir, &staged.config_backup_dir, current_euid()) {
            Ok(s) => s,
            Err(err) => {
                let _ = cleanup_op_dir(ctx, &staged.op_dir, unit.target_path());
                return ActionResult::error(format!(
                    "could not snapshot configuration before update: {}",
                    err.0
                ));
            }
        };
    let old_version = ctx.current_label.clone();
    let mut journal = Journal {
        schema: JOURNAL_SCHEMA,
        stage: "prepared".to_string(),
        op_dir: staged.op_dir.clone(),
        target: unit.target_path().to_path_buf(),
        unit_kind: unit.kind_str().to_string(),
        old_version: old_version.clone(),
        new_version: fresh_offer.version.clone(),
        token: fresh_offer.token.clone(),
        backup_unit: staged.backup_unit.clone(),
        staged_unit: staged.staged_unit.clone(),
        config_backup_dir: staged.config_backup_dir.clone(),
        snapshot,
        service_was_running: prev_service.is_some(),
        previous_mode: prev_service.as_ref().map(|s| s.mode.clone()),
        previous_pid: prev_service.as_ref().and_then(|s| s.pid),
        previous_identity: existing_identity,
    };
    if let Err(err) = write_journal(ctx, &journal) {
        let _ = cleanup_op_dir(ctx, &staged.op_dir, unit.target_path());
        return ActionResult::error(format!("could not record update journal: {}", err.0));
    }

    let mut simulate_crash = false;
    let step_result: Result<ActionResult> = (|| {
        if ctx.now() >= fresh_offer.expires_at_unix {
            return Err(UpdateError::new(
                "signed update manifest expired before installation; run update check again",
            ));
        }
        if ctx.cancel_requested() {
            return Err(UpdateError::new(CANCEL_MESSAGE));
        }
        if journal.service_was_running {
            journal.stage = "stopping".to_string();
            write_journal(ctx, &journal)?;
            ctx.progress(
                "stopping_service",
                "Stopping the running singctl service",
                None,
                None,
            );
            let _ = stop_service(
                &ctx.config_dir,
                ctx.opts.service_timeout,
                ctx.opts.service_command_timeout,
            )
            .map_err(|e| UpdateError::new(format!("could not stop running service: {}", e.0)))?;
            journal.stage = "stopped".to_string();
            write_journal(ctx, &journal)?;
        }
        if ctx.cancel_requested() {
            return Err(UpdateError::new(CANCEL_MESSAGE));
        }
        ctx.progress("replacing", "Replacing the installed version", None, None);
        match &unit {
            InstallUnit::LinuxBinary { binary_path } => {
                fs::hard_link(binary_path, &journal.backup_unit).map_err(|e| {
                    UpdateError::new(format!("could not create the previous-version backup: {e}"))
                })?;
                journal.stage = "moving_old".to_string();
                write_journal(ctx, &journal)?;
                fs::rename(&journal.staged_unit, binary_path).map_err(|e| {
                    UpdateError::new(format!("could not replace the installed binary: {e}"))
                })?;
                journal.stage = "replaced".to_string();
                write_journal(ctx, &journal)?;
            }
            InstallUnit::MacApp { bundle_root } => {
                journal.stage = "moving_old".to_string();
                write_journal(ctx, &journal)?;
                fs::rename(bundle_root, &journal.backup_unit).map_err(|e| {
                    UpdateError::new(format!("could not move the previous app bundle aside: {e}"))
                })?;
                if let Err(e) = fs::rename(&journal.staged_unit, bundle_root) {
                    return Err(UpdateError::new(format!(
                        "could not install the new app bundle: {e}"
                    )));
                }
                journal.stage = "replaced".to_string();
                write_journal(ctx, &journal)?;
            }
        }
        if ctx.opts.test_faults.crash_after_replace {
            simulate_crash = true;
            return Err(UpdateError::new(
                "simulated abrupt interruption after replacement (test fault injection)",
            ));
        }

        ctx.progress(
            "verifying_new_version",
            "Verifying the new version and service",
            None,
            None,
        );
        let exec_path = match &unit {
            InstallUnit::MacApp { bundle_root } => {
                let info = read_macos_bundle_info(bundle_root)?;
                validate_bundle_matches_version(&info, &fresh_offer.version)?;
                let identity = ctx.verifier.verify_bundle(bundle_root, &info)?;
                if let Some(old) = &journal.previous_identity {
                    compare_identities(old, &identity)?;
                }
                check_binary_version(
                    &info.executable_path,
                    &fresh_offer.version,
                    ctx.opts.binary_check_timeout,
                )?;
                info.executable_path
            }
            InstallUnit::LinuxBinary { binary_path } => {
                check_binary_version(
                    binary_path,
                    &fresh_offer.version,
                    ctx.opts.binary_check_timeout,
                )?;
                binary_path.clone()
            }
        };
        if journal.service_was_running {
            let previous_mode = journal
                .previous_mode
                .clone()
                .unwrap_or_else(|| "off".to_string());
            ctx.progress(
                "restarting_service",
                "Restarting the singctl service and restoring its mode",
                None,
                None,
            );
            start_and_verify_service(&ServiceStartSpec {
                config_dir: &ctx.config_dir,
                executable: &exec_path,
                expected_version: &fresh_offer.version,
                previous_mode: &previous_mode,
                start_timeout: ctx.opts.service_timeout,
                command_timeout: ctx.opts.service_command_timeout,
            })
            .map_err(|e| {
                UpdateError::new(format!("new version service health check failed: {}", e.0))
            })?;
        }

        journal.stage = "verified".to_string();
        write_journal(ctx, &journal)?;

        let mut warnings = Vec::new();
        state.offer = None;
        state.offer_checked_at = None;
        state.deferred_until = None;
        state.skipped_version = None;
        state.backoff_until = None;
        state.backoff_message = None;
        state.cached_release = Some(release.clone());
        state.etag = fetched.etag.clone();
        match next_auto_time_after_success(ctx.now(), &ctx.opts.policy, ctx.opts.jitter_override) {
            Ok(next) => state.next_auto_check_at = Some(next),
            Err(err) => warnings.push(format!("could not schedule next check: {}", err.0)),
        }
        if let Err(err) = state.save(&ctx.paths) {
            warnings.push(format!("could not refresh cached update state: {}", err.0));
        }

        journal.stage = "committed".to_string();
        write_journal(ctx, &journal)?;
        if let Err(err) = cleanup_op_dir(ctx, &journal.op_dir, unit.target_path())
            .and_then(|_| clear_journal(ctx))
        {
            warnings.push(format!("cleanup incomplete: {}", err.0));
        }
        ctx.progress("complete", "Update installed", None, None);
        let mut message = format!(
            "Updated singctl from {} to {}.",
            journal.old_version, journal.new_version
        );
        if !warnings.is_empty() {
            message.push_str(" Warning: ");
            message.push_str(&warnings.join("; "));
        }
        Ok(ActionResult::installed(message))
    })();

    match step_result {
        Ok(reply) => reply,
        Err(err) => {
            if simulate_crash {
                // Simulate an abrupt process death: leave journal and backup in
                // place for recovery on the next invocation.
                return ActionResult::error(err.0);
            }
            match rollback_journal(ctx, &unit, &mut journal) {
                Ok(()) => ActionResult::error(format!(
                    "update failed: {}; previous version {} restored",
                    err.0, journal.old_version
                )),
                Err(rollback_err) => ActionResult::error(format!(
                    "update failed: {}; rollback failed: {}; backup preserved at {}",
                    err.0,
                    rollback_err.0,
                    journal.op_dir.display()
                )),
            }
        }
    }
}

/// Restore the previous installation, config snapshot and service state from a
/// journal. Safe to call repeatedly after a partial rollback.
fn rollback_journal(ctx: &Ctx, unit: &InstallUnit, journal: &mut Journal) -> Result<()> {
    let original_stage = journal.stage.clone();
    if original_stage == "prepared" {
        // Nothing was stopped or replaced yet.
        cleanup_op_dir(ctx, &journal.op_dir, unit.target_path())?;
        clear_journal(ctx)?;
        return Ok(());
    }
    let euid = current_euid();
    let files_already_restored = original_stage == "old_restored";
    if original_stage != "rolling_back" && original_stage != "old_restored" {
        journal.stage = "rolling_back".to_string();
        let _ = write_journal(ctx, journal);
    }
    let mut errors: Vec<String> = Vec::new();

    // Stop any newly started service first. The old service was stopped before
    // replacement, so a live service here belongs to the new version.
    if journal.service_was_running {
        match query_service(&ctx.config_dir, ctx.opts.service_command_timeout) {
            Ok(Some(_)) => {
                if let Err(err) = stop_service(
                    &ctx.config_dir,
                    ctx.opts.service_timeout,
                    ctx.opts.service_command_timeout,
                ) {
                    errors.push(format!("could not stop new service: {}", err.0));
                }
            }
            Ok(None) => {}
            Err(err) => errors.push(format!(
                "could not query service during rollback: {}",
                err.0
            )),
        }
    }

    if !files_already_restored {
        match unit {
            InstallUnit::MacApp { bundle_root } => {
                let backup_meta = fs::symlink_metadata(&journal.backup_unit);
                match backup_meta {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_dir() {
                            errors
                                .push("previous app bundle backup is not a directory".to_string());
                        } else {
                            if fs::symlink_metadata(bundle_root).is_ok() {
                                let aside = journal.op_dir.join("rollback-new");
                                if let Err(e) = fs::rename(bundle_root, &aside) {
                                    errors.push(format!(
                                        "could not move the new app bundle aside: {e}"
                                    ));
                                } else if let Err(e) = fs::rename(&journal.backup_unit, bundle_root)
                                {
                                    let _ = fs::rename(&aside, bundle_root);
                                    errors.push(format!(
                                        "could not restore the previous app bundle: {e}"
                                    ));
                                }
                            } else if let Err(e) = fs::rename(&journal.backup_unit, bundle_root) {
                                errors.push(format!(
                                    "could not restore the previous app bundle: {e}"
                                ));
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        // The old bundle was never moved away (or was already restored).
                        if fs::symlink_metadata(bundle_root).is_err() {
                            errors.push(
                                "previous app bundle backup and installed bundle are both missing"
                                    .to_string(),
                            );
                        }
                    }
                    Err(err) => errors.push(format!("could not inspect app bundle backup: {err}")),
                }
            }
            InstallUnit::LinuxBinary { binary_path } => {
                match fs::symlink_metadata(&journal.backup_unit) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_file() {
                            errors.push("previous binary backup is not a regular file".to_string());
                        } else if let Err(e) = fs::rename(&journal.backup_unit, binary_path) {
                            errors.push(format!(
                                "could not restore the previous singctl binary: {e}"
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        if fs::symlink_metadata(binary_path).is_err() {
                            errors.push(
                                "previous binary backup and installed binary are both missing"
                                    .to_string(),
                            );
                        }
                    }
                    Err(err) => errors.push(format!("could not inspect binary backup: {err}")),
                }
            }
        }
        if errors.is_empty() {
            journal.stage = "old_restored".to_string();
            let _ = write_journal(ctx, journal);
        }
    }

    if let Err(err) = restore_config_files(
        &ctx.config_dir,
        &journal.config_backup_dir,
        &journal.snapshot,
        true,
        euid,
    ) {
        errors.push(format!(
            "could not restore configuration snapshot: {}",
            err.0
        ));
    }

    if errors.is_empty() && journal.service_was_running {
        let previous_mode = journal
            .previous_mode
            .clone()
            .unwrap_or_else(|| "off".to_string());
        match unit_executable(unit) {
            Ok(exec_path) => {
                if let Err(err) = start_and_verify_service(&ServiceStartSpec {
                    config_dir: &ctx.config_dir,
                    executable: &exec_path,
                    expected_version: &journal.old_version,
                    previous_mode: &previous_mode,
                    start_timeout: ctx.opts.service_timeout,
                    command_timeout: ctx.opts.service_command_timeout,
                }) {
                    errors.push(format!("could not restart previous service: {}", err.0));
                }
            }
            Err(err) => errors.push(format!(
                "could not resolve previous service executable: {}",
                err.0
            )),
        }
    }

    if !errors.is_empty() {
        return Err(UpdateError::new(format!(
            "rollback incomplete: {}",
            errors.join("; ")
        )));
    }
    // Files and service are restored; a cleanup failure keeps the journal at
    // old_restored so recovery can finish cleanup.
    cleanup_op_dir(ctx, &journal.op_dir, unit.target_path())?;
    clear_journal(ctx)?;
    Ok(())
}

/// Recover an interrupted or failed-previous operation, if a journal exists.
/// Returns a note when recovery/cleanup was performed.
pub(crate) fn recover_pending(ctx: &Ctx) -> Result<Option<String>> {
    let Some(mut journal) = load_journal(ctx)? else {
        let current_exe = std::env::current_exe().ok();
        if let Some(exe) = current_exe {
            if let Ok(unit) =
                detect_install_unit(&ctx.target, ctx.opts.install_target.as_deref(), &exe)
            {
                let _ = cleanup_orphan_op_dirs(ctx, unit.target_path());
            }
        }
        return Ok(None);
    };
    let unit = validate_journal(ctx, &journal)?;
    if journal.stage == "committed" {
        cleanup_op_dir(ctx, &journal.op_dir, unit.target_path())?;
        clear_journal(ctx)?;
        return Ok(Some("cleaned committed update metadata".to_string()));
    }
    let old = journal.old_version.clone();
    let new = journal.new_version.clone();
    rollback_journal(ctx, &unit, &mut journal)?;
    Ok(Some(format!(
        "recovered an interrupted update: restored version {old} (interrupted install of {new})"
    )))
}
