mod support;

use std::fs;
use std::path::{Path, PathBuf};

use singctl_update::manifest::Target;
use singctl_update::platform::{
    RealMacSignatureVerifier, SignatureVerifier, read_macos_bundle_info,
};
use support::*;

fn old_bundle(env: &TestEnv, mode: &str, team: &str, identifier: &str, signed: bool) -> PathBuf {
    let bundle = env.install_root.join("Singctl.app");
    create_bundle(&bundle, OLD_VERSION, mode, team, identifier, signed);
    bundle
}

fn make_new_bundle_zip(
    env: &TestEnv,
    version: &str,
    mode: &str,
    team: &str,
    identifier: &str,
    signed: bool,
) -> Vec<u8> {
    let build_dir = env
        .dir
        .path()
        .join(format!("build-{}", unique_build_suffix()));
    let bundle = build_dir.join("Singctl.app");
    create_bundle(&bundle, version, mode, team, identifier, signed);
    let zip_path = build_dir.join("bundle.zip");
    zip_bundle(&bundle, &zip_path);
    fs::read(&zip_path).unwrap()
}

fn unique_build_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn publish_mac(
    env: &TestEnv,
    version: &str,
    mode: &str,
    team: &str,
    identifier: &str,
    signed: bool,
) -> PublishedRelease {
    let bytes = make_new_bundle_zip(env, version, mode, team, identifier, signed);
    let filename = format!("singctl-{version}-macos-{}.zip", host_arch());
    env.server.publish_release(
        &env.key,
        version,
        vec![mac_artifact(&filename, bytes)],
        "macOS release notes",
        env.clock.now(),
    )
}

fn op_dirs(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(".singctl-update-op-"))
        .collect()
}

#[test]
fn macos_install_replaces_whole_bundle_and_verifies_identity() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let published = publish_mac(&env, NEW_VERSION, "good", TEAM_ID, BUNDLE_ID, true);
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available", "{}", check.message);
    assert_eq!(check.token, published.token);
    assert_eq!(env.server.package_requests(), 0);

    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "installed", "{}", result.message);
    let info = read_macos_bundle_info(&bundle).unwrap();
    assert_eq!(info.version, NEW_VERSION);
    assert_eq!(info.identifier, BUNDLE_ID);
    let out = std::process::Command::new(&info.executable_path)
        .arg("--version")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains(NEW_VERSION));
    assert_eq!(env.server.package_requests(), 1);
    assert!(op_dirs(bundle.parent().unwrap()).is_empty());
    assert!(
        !env.config_dir
            .join("update")
            .join("operation.json")
            .exists()
    );
    assert!(env.read_state()["offer"].is_null());
    let meta = fs::symlink_metadata(&info.executable_path).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(meta.permissions().mode() & 0o777, 0o755);
}

#[test]
fn macos_bundle_service_restart_and_rollback_on_daemon_failure() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let old_info = read_macos_bundle_info(&bundle).unwrap();
    env.write_config_file("profile.txt", "ORIGINAL-PROFILE");
    env.write_config_file("autostart-mode.txt", "proxy");
    let old_pid = start_helper_service(
        &env.config_dir,
        &old_info.executable_path,
        OLD_VERSION,
        "proxy",
    );
    let published = publish_mac(
        &env,
        NEW_VERSION,
        "corrupt_config_fail_daemon",
        TEAM_ID,
        BUNDLE_ID,
        true,
    );
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available", "{}", check.message);

    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "error");
    assert!(
        result.message.contains("previous version 1.0.0 restored"),
        "{}",
        result.message
    );
    let info = read_macos_bundle_info(&bundle).unwrap();
    assert_eq!(info.version, OLD_VERSION);
    assert_eq!(
        fs::read_to_string(env.config_dir.join("profile.txt")).unwrap(),
        "ORIGINAL-PROFILE"
    );
    let status = query_status_raw(&env.config_dir).expect("old service must run");
    assert_eq!(status["version"], OLD_VERSION);
    assert_eq!(status["mode"], "proxy");
    assert_ne!(status["pid"].as_u64().unwrap() as u32, old_pid);
    stop_helper_service(&env.config_dir);
}

#[test]
fn macos_wrong_team_id_is_rejected_before_replacement() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let published = publish_mac(&env, NEW_VERSION, "good", "OTHERTEAM9", BUNDLE_ID, true);
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "error");
    assert!(result.message.contains("Team ID"), "{}", result.message);
    let info = read_macos_bundle_info(&bundle).unwrap();
    assert_eq!(info.version, OLD_VERSION);
    assert!(op_dirs(bundle.parent().unwrap()).is_empty());
    assert!(
        !env.config_dir
            .join("update")
            .join("operation.json")
            .exists()
    );
}

#[test]
fn macos_wrong_bundle_identifier_is_rejected() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let published = publish_mac(&env, NEW_VERSION, "good", TEAM_ID, "com.evil.singctl", true);
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(result.message.contains("identifier"), "{}", result.message);
    assert_eq!(
        read_macos_bundle_info(&bundle).unwrap().version,
        OLD_VERSION
    );
    let _ = published;
}

#[test]
fn macos_unsigned_new_bundle_is_rejected() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let published = publish_mac(&env, NEW_VERSION, "good", TEAM_ID, BUNDLE_ID, false);
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "error");
    assert!(
        result.message.contains("verification failed") || result.message.contains("unsigned"),
        "{}",
        result.message
    );
    assert_eq!(
        read_macos_bundle_info(&bundle).unwrap().version,
        OLD_VERSION
    );
}

#[test]
fn macos_wrong_bundle_version_is_rejected() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let bytes = make_new_bundle_zip(&env, "1.9.0", "good", TEAM_ID, BUNDLE_ID, true);
    let filename = "singctl-2.0.0-macos-wrongver.zip";
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![mac_artifact(filename, bytes)],
        "",
        env.clock.now(),
    );
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(
        result.message.contains("does not match update version"),
        "{}",
        result.message
    );
    assert_eq!(
        read_macos_bundle_info(&bundle).unwrap().version,
        OLD_VERSION
    );
}

#[test]
fn macos_existing_unsigned_bundle_is_rejected_before_download() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, false);
    let published = publish_mac(&env, NEW_VERSION, "good", TEAM_ID, BUNDLE_ID, true);
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "error");
    assert!(
        result
            .message
            .contains("installed app bundle cannot be verified"),
        "{}",
        result.message
    );
    assert_eq!(env.server.package_requests(), 0);
    assert_eq!(
        read_macos_bundle_info(&bundle).unwrap().version,
        OLD_VERSION
    );
}

#[test]
fn macos_archive_traversal_absolute_and_foreign_top_level_entries_are_rejected() {
    // Traversal entry.
    for (filename, entry_name) in [
        ("evil-traversal.zip", "Singctl.app/../../escaped.txt"),
        ("evil-absolute.zip", "/tmp/singctl-escaped.txt"),
        ("evil-other.zip", "Other.app/Contents/Info.plist"),
    ] {
        let env = TestEnv::new();
        let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
        let zip_path = env.dir.path().join(filename);
        make_zip_with_entries(&[(entry_name, b"escaped", 0o644)], &zip_path);
        let bytes = fs::read(&zip_path).unwrap();
        env.server.publish_release(
            &env.key,
            NEW_VERSION,
            vec![mac_artifact(filename, bytes)],
            "",
            env.clock.now(),
        );
        let opts = env.mac_options(&bundle, OLD_VERSION);
        let check = singctl_update::check(opts.clone(), false);
        assert_eq!(check.status, "available");
        let result = singctl_update::install(opts, &check.token);
        assert_eq!(
            result.status, "error",
            "entry {entry_name} should be rejected"
        );
        assert_eq!(
            read_macos_bundle_info(&bundle).unwrap().version,
            OLD_VERSION
        );
        assert!(!env.dir.path().join("escaped.txt").exists());
        assert!(!Path::new("/tmp/singctl-escaped.txt").exists());
        assert!(op_dirs(bundle.parent().unwrap()).is_empty());
    }
}

#[test]
fn macos_archive_symlink_entry_is_rejected() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let zip_path = env.dir.path().join("symlink.zip");
    make_zip_with_symlink("Singctl.app/Contents/link", "/etc/passwd", &zip_path);
    let bytes = fs::read(&zip_path).unwrap();
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![mac_artifact("symlink.zip", bytes)],
        "",
        env.clock.now(),
    );
    let opts = env.mac_options(&bundle, OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(
        result.message.contains("symlink") || result.message.contains("not a regular"),
        "{}",
        result.message
    );
    assert_eq!(
        read_macos_bundle_info(&bundle).unwrap().version,
        OLD_VERSION
    );
}

#[test]
fn macos_production_verifier_rejects_unsigned_bundle() {
    let env = TestEnv::new();
    let bundle = old_bundle(&env, "good", TEAM_ID, BUNDLE_ID, true);
    let info = read_macos_bundle_info(&bundle).unwrap();
    let verifier = RealMacSignatureVerifier;
    let err = verifier.verify_bundle(&bundle, &info).unwrap_err();
    assert!(!err.0.is_empty());
    if cfg!(target_os = "macos") {
        assert!(
            err.0.contains("code signature")
                || err.0.contains("codesign")
                || err.0.contains("not signed"),
            "{}",
            err.0
        );
    } else {
        assert!(err.0.contains("only available on macOS"));
    }
}

#[test]
fn macos_target_cannot_install_without_app_bundle() {
    let env = TestEnv::new();
    let plain_dir = env.install_root.join("plain");
    fs::create_dir_all(&plain_dir).unwrap();
    let target = Target::new("macos", host_arch(), "macos-app");
    publish_mac(&env, NEW_VERSION, "good", TEAM_ID, BUNDLE_ID, true);
    let opts = env.options(target, Some(plain_dir), OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(result.message.contains(".app"), "{}", result.message);
}
