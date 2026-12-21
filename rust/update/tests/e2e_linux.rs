mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use singctl_update::state::{UpdateLock, UpdatePaths};
use support::*;

fn install_old_binary(env: &TestEnv, mode: &str) -> std::path::PathBuf {
    let bin_dir = env.install_root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("singctl");
    fs::write(&bin, helper_binary(OLD_VERSION, mode)).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn publish_new_linux(env: &TestEnv, mode: &str) -> PublishedRelease {
    let bin = helper_binary(NEW_VERSION, mode);
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact("singctl-2.0.0-linux.bin", bin)],
        "Release notes for 2.0.0",
        env.clock.now(),
    )
}

fn version_output(path: &std::path::Path) -> String {
    let out = std::process::Command::new(path)
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn op_dirs(bin_dir: &std::path::Path) -> Vec<String> {
    fs::read_dir(bin_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(".singctl-update-op-"))
        .collect()
}

#[test]
fn linux_install_replaces_binary_and_cleans_temp_and_preserves_config() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    env.write_config_file("profile.txt", "synthetic-profile-value");
    env.write_config_file("sysproxy.ini", "[sysproxy]\nstate=manual\n");
    env.write_config_file("autostart-mode.txt", "proxy");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);

    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    assert_eq!(check.token, published.token);
    assert_eq!(env.server.package_requests(), 0);

    let result = singctl_update::install(opts.clone(), &published.token);
    assert_eq!(result.status, "installed", "{}", result.message);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(NEW_VERSION, "good"));
    assert!(version_output(&bin).contains(NEW_VERSION));
    assert_eq!(env.server.package_requests(), 1);
    assert!(op_dirs(bin.parent().unwrap()).is_empty());
    assert!(
        !env.config_dir
            .join("update")
            .join("operation.json")
            .exists()
    );
    assert_eq!(
        fs::read_to_string(env.config_dir.join("profile.txt")).unwrap(),
        "synthetic-profile-value"
    );
    assert_eq!(
        fs::read_to_string(env.config_dir.join("sysproxy.ini")).unwrap(),
        "[sysproxy]\nstate=manual\n"
    );
    assert_eq!(
        fs::read_to_string(env.config_dir.join("autostart-mode.txt")).unwrap(),
        "proxy"
    );
    let state = env.read_state();
    assert!(state["offer"].is_null());
    assert!(state["deferred_until"].is_null());
    let meta = fs::symlink_metadata(&bin).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o755);
}

#[test]
fn linux_install_requires_matching_confirmation_token_before_download() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );

    let wrong = singctl_update::install(opts.clone(), "u1-wrong-token");
    assert_eq!(wrong.status, "error");
    assert!(wrong.message.contains("confirmation token"));
    assert_eq!(env.server.package_requests(), 0);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));

    let no_offer = {
        let mut o = opts.clone();
        o.state_dir = Some(env.dir.path().join("other-config"));
        o.install_target = Some(bin.clone());
        singctl_update::install(o, &published.token)
    };
    assert_eq!(no_offer.status, "error");
    assert!(no_offer.message.contains("no pending update offer"));
    assert_eq!(env.server.package_requests(), 0);

    let ok = singctl_update::install(opts, &published.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
    assert_eq!(env.server.package_requests(), 1);
}

#[test]
fn linux_running_service_is_stopped_and_restarted_in_previous_mode() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    let old_pid = start_helper_service(&env.config_dir, &bin, OLD_VERSION, "proxy");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );

    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "installed", "{}", result.message);
    let status = query_status_raw(&env.config_dir).expect("service must be running");
    assert_eq!(status["mode"], "proxy");
    assert_eq!(status["version"], NEW_VERSION);
    assert_ne!(status["pid"].as_u64().unwrap() as u32, old_pid);
    stop_helper_service(&env.config_dir);
}

#[test]
fn linux_previously_stopped_service_stays_stopped() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    assert!(query_status_raw(&env.config_dir).is_none());
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );
    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "installed", "{}", result.message);
    assert!(query_status_raw(&env.config_dir).is_none());
    assert!(version_output(&bin).contains(NEW_VERSION));
}

#[test]
fn linux_startup_failure_rolls_back_and_restores_service_and_config() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    env.write_config_file("profile.txt", "ORIGINAL-PROFILE");
    env.write_config_file("autostart-mode.txt", "proxy");
    let old_pid = start_helper_service(&env.config_dir, &bin, OLD_VERSION, "proxy");
    let published = publish_new_linux(&env, "corrupt_config_fail_daemon");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );

    let result = singctl_update::install(opts, &published.token);
    assert_eq!(result.status, "error");
    assert!(
        result.message.contains("previous version 1.0.0 restored"),
        "{}",
        result.message
    );
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    assert_eq!(
        fs::read_to_string(env.config_dir.join("profile.txt")).unwrap(),
        "ORIGINAL-PROFILE"
    );
    let status = query_status_raw(&env.config_dir).expect("old service must be restarted");
    assert_eq!(status["version"], OLD_VERSION);
    assert_eq!(status["mode"], "proxy");
    assert_ne!(status["pid"].as_u64().unwrap() as u32, old_pid);
    assert!(op_dirs(bin.parent().unwrap()).is_empty());
    stop_helper_service(&env.config_dir);
}

#[test]
fn linux_wrong_status_version_rolls_back_previous_vpn_mode() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    start_helper_service(&env.config_dir, &bin, OLD_VERSION, "vpn");
    publish_new_linux(&env, "wrong_status_version");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(result.message.contains("restored"), "{}", result.message);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    let status = query_status_raw(&env.config_dir).expect("old service must run");
    assert_eq!(status["version"], OLD_VERSION);
    assert_eq!(status["mode"], "vpn");
    stop_helper_service(&env.config_dir);
}

#[test]
fn linux_ignored_mode_response_rolls_back() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    start_helper_service(&env.config_dir, &bin, OLD_VERSION, "proxy");
    publish_new_linux(&env, "ignore_mode");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(result.message.contains("restored"), "{}", result.message);
    let status = query_status_raw(&env.config_dir).expect("old service must run");
    assert_eq!(status["version"], OLD_VERSION);
    assert_eq!(status["mode"], "proxy");
    stop_helper_service(&env.config_dir);
}

#[test]
fn linux_interrupted_replace_recovers_on_next_check() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    start_helper_service(&env.config_dir, &bin, OLD_VERSION, "proxy");
    env.write_config_file("profile.txt", "ORIGINAL-PROFILE");
    let published = publish_new_linux(&env, "good");
    let (mut opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    opts.test_faults.crash_after_replace = true;
    let crashed = singctl_update::install(opts.clone(), &published.token);
    assert_eq!(crashed.status, "error");
    assert!(crashed.message.contains("simulated abrupt interruption"));
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(NEW_VERSION, "good"));
    assert!(
        env.config_dir
            .join("update")
            .join("operation.json")
            .exists()
    );
    assert!(query_status_raw(&env.config_dir).is_none());

    // Next invocation recovers: restores old binary, config and service mode.
    opts.test_faults.crash_after_replace = false;
    let after = singctl_update::check(opts.clone(), false);
    assert_eq!(after.status, "available", "{}", after.message);
    assert!(
        after.message.contains("recovered an interrupted update"),
        "{}",
        after.message
    );
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    assert_eq!(
        fs::read_to_string(env.config_dir.join("profile.txt")).unwrap(),
        "ORIGINAL-PROFILE"
    );
    assert!(
        !env.config_dir
            .join("update")
            .join("operation.json")
            .exists()
    );
    let status = query_status_raw(&env.config_dir).expect("old service must be restarted");
    assert_eq!(status["version"], OLD_VERSION);
    assert_eq!(status["mode"], "proxy");
    stop_helper_service(&env.config_dir);
}

#[test]
fn linux_download_truncation_fails_without_replacing_and_retry_works() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );
    let package_len = helper_binary(NEW_VERSION, "good").len();
    env.server
        .update_state(|s| s.truncate_package_at = Some(package_len / 2));
    let failed = singctl_update::install(opts.clone(), &published.token);
    assert_eq!(failed.status, "error");
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    assert!(op_dirs(bin.parent().unwrap()).is_empty());
    assert!(
        !env.config_dir
            .join("update")
            .join("operation.json")
            .exists()
    );

    env.server.update_state(|s| s.truncate_package_at = None);
    let ok = singctl_update::install(opts, &published.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(NEW_VERSION, "good"));
}

#[test]
fn linux_corrupted_package_hash_is_rejected_and_discarded() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    env.server.update_state(|s| {
        let asset = s.assets.get_mut("/assets/singctl-2.0.0-linux.bin").unwrap();
        let last = asset.len() - 1;
        asset[last] ^= 0x55;
    });
    let failed = singctl_update::install(opts.clone(), &check.token);
    assert_eq!(failed.status, "error");
    assert!(failed.message.contains("SHA-256"), "{}", failed.message);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    assert!(op_dirs(bin.parent().unwrap()).is_empty());

    publish_new_linux(&env, "good");
    let recheck = singctl_update::check(opts.clone(), false);
    assert_eq!(recheck.status, "available");
    let ok = singctl_update::install(opts, &recheck.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
}

#[test]
fn linux_insufficient_space_fails_before_download_or_replace() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    env.space.available.store(1024, Ordering::SeqCst);
    let failed = singctl_update::install(opts.clone(), &check.token);
    assert_eq!(failed.status, "error");
    assert!(
        failed.message.contains("insufficient free disk space"),
        "{}",
        failed.message
    );
    assert_eq!(env.server.package_requests(), 0);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    assert!(op_dirs(bin.parent().unwrap()).is_empty());

    env.space.available.store(i64::MAX, Ordering::SeqCst);
    let ok = singctl_update::install(opts, &check.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
}

#[test]
fn linux_redirect_hosts_are_restricted_and_allowed_redirects_work() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );
    env.server
        .update_state(|s| s.redirect_package_disallowed = true);
    let failed = singctl_update::install(opts.clone(), &published.token);
    assert_eq!(failed.status, "error");
    assert!(
        failed.message.contains("not an allowed GitHub host"),
        "{}",
        failed.message
    );
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    assert!(op_dirs(bin.parent().unwrap()).is_empty());

    env.server.update_state(|s| {
        s.redirect_package_disallowed = false;
        s.redirect_package_allowed = true;
    });
    let ok = singctl_update::install(opts, &published.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(NEW_VERSION, "good"));
}

#[test]
fn linux_chunked_package_download_is_accepted() {
    let env = TestEnv::new();
    install_old_binary(&env, "good");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    assert_eq!(
        singctl_update::check(opts.clone(), false).status,
        "available"
    );
    env.server.update_state(|s| s.chunked_package = true);
    let ok = singctl_update::install(opts, &published.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
    assert_eq!(env.server.package_requests(), 1);
}

#[test]
fn linux_cancel_before_replacement_preserves_service_and_binary() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    start_helper_service(&env.config_dir, &bin, OLD_VERSION, "proxy");
    publish_new_linux(&env, "good");
    let (mut opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    let cancel = Arc::new(AtomicBool::new(true));
    opts.cancel = Some(cancel);
    let result = singctl_update::install(opts, &check.token);
    assert_eq!(result.status, "error");
    assert!(
        result.message.contains("cancelled before installation"),
        "{}",
        result.message
    );
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
    let status = query_status_raw(&env.config_dir).expect("old service must still run");
    assert_eq!(status["version"], OLD_VERSION);
    assert_eq!(status["mode"], "proxy");
    assert!(op_dirs(bin.parent().unwrap()).is_empty());
    stop_helper_service(&env.config_dir);
}

#[test]
fn linux_auto_check_lock_blocks_concurrent_network_check() {
    let env = TestEnv::new();
    install_old_binary(&env, "good");
    publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    env.server.update_state(|s| s.release_delay_ms = 400);
    let first_opts = opts.clone();
    let handle = std::thread::spawn(move || singctl_update::check(first_opts, true));
    std::thread::sleep(Duration::from_millis(80));
    let second = singctl_update::check(opts, true);
    assert_eq!(second.status, "deferred");
    assert!(
        second.message.contains("already in progress"),
        "{}",
        second.message
    );
    let first = handle.join().unwrap();
    assert_eq!(first.status, "available", "{}", first.message);
    assert_eq!(env.server.request_count("/releases/latest"), 1);
    let lock_meta = fs::symlink_metadata(env.state_dir.join("update").join("lock")).unwrap();
    assert_eq!(lock_meta.permissions().mode() & 0o777, 0o600);
    let dir_meta = fs::symlink_metadata(env.state_dir.join("update")).unwrap();
    assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
}

#[test]
fn linux_update_lock_blocks_later_skip_install_until_released() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let paths = UpdatePaths::new(env.state_dir.clone());
    let lock = UpdateLock::try_acquire(&paths).unwrap().expect("lock free");
    assert!(UpdateLock::try_acquire(&paths).unwrap().is_none());
    let later = singctl_update::later(opts.clone(), &check.token);
    assert_eq!(later.status, "error");
    assert!(later.message.contains("already in progress"));
    let install = singctl_update::install(opts.clone(), &check.token);
    assert_eq!(install.status, "error");
    assert!(install.message.contains("already in progress"));
    drop(lock);
    let ok = singctl_update::install(opts, &check.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
    assert_eq!(env.server.package_requests(), 1);
    assert!(fs::read(&bin).unwrap() == helper_binary(NEW_VERSION, "good"));
    let _ = published;
}

#[test]
fn linux_auto_check_throttles_and_uses_etag_304() {
    let env = TestEnv::new();
    install_old_binary(&env, "good");
    env.server.publish_release_with_ttl(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0-linux.bin",
            helper_binary(NEW_VERSION, "good"),
        )],
        "Release notes for 2.0.0",
        env.clock.now(),
        3 * 24 * 60 * 60,
    );
    let (opts, _) = env.linux_options(OLD_VERSION);
    let manual = singctl_update::check(opts.clone(), false);
    assert_eq!(manual.status, "available");
    assert_eq!(env.server.request_count("/releases/latest"), 1);

    let cached = singctl_update::check(opts.clone(), true);
    assert_eq!(cached.status, "available");
    assert_eq!(cached.token, manual.token);
    assert_eq!(env.server.request_count("/releases/latest"), 1);

    env.clock.advance(24 * 60 * 60);
    let due = singctl_update::check(opts.clone(), true);
    assert_eq!(due.status, "available", "{}", due.message);
    assert_eq!(due.token, manual.token);
    assert_eq!(env.server.request_count("/releases/latest"), 2);
    let state = env.server.state.lock().unwrap();
    assert!(!state.if_none_match_seen.is_empty(), "ETag must be sent");
    assert_eq!(state.manifest_requests, 2, "manifest fetched again on 304");
}

#[test]
fn later_and_skip_and_manual_override_flow() {
    let env = TestEnv::new();
    install_old_binary(&env, "good");
    let published = env.server.publish_release_with_ttl(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0-linux.bin",
            helper_binary(NEW_VERSION, "good"),
        )],
        "Release notes for 2.0.0",
        env.clock.now(),
        3 * 24 * 60 * 60,
    );
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    let start = env.clock.now();

    let wrong = singctl_update::later(opts.clone(), "u1-not-the-token");
    assert_eq!(wrong.status, "error");
    assert!(wrong.message.contains("confirmation token"));

    let later = singctl_update::later(opts.clone(), &check.token);
    assert_eq!(later.status, "deferred", "{}", later.message);
    let state = env.read_state();
    assert_eq!(state["deferred_until"].as_i64().unwrap(), start + 86400);
    assert_eq!(state["offer"]["token"], check.token);

    let auto = singctl_update::check(opts.clone(), true);
    assert_eq!(auto.status, "deferred");
    assert_eq!(env.server.request_count("/releases/latest"), 1);

    let manual = singctl_update::check(opts.clone(), false);
    assert_eq!(manual.status, "available");
    assert_eq!(manual.token, check.token);
    assert_eq!(env.server.request_count("/releases/latest"), 2);
    assert!(env.read_state()["deferred_until"].is_null());

    let wrong_skip = singctl_update::skip(opts.clone(), "u1-wrong");
    assert_eq!(wrong_skip.status, "error");
    let skip = singctl_update::skip(opts.clone(), &check.token);
    assert_eq!(skip.status, "deferred");
    let state = env.read_state();
    assert_eq!(state["skipped_version"], NEW_VERSION);
    assert!(state["offer"].is_null());

    let auto_skipped = singctl_update::check(opts.clone(), true);
    assert_eq!(auto_skipped.status, "deferred");
    assert!(
        auto_skipped.message.contains("skipped"),
        "{}",
        auto_skipped.message
    );

    env.clock.advance(24 * 60 * 60);
    let auto_due = singctl_update::check(opts.clone(), true);
    assert_eq!(auto_due.status, "deferred");
    assert!(auto_due.message.contains("skipped"), "{}", auto_due.message);
    assert!(env.read_state()["offer"].is_null());
    let api_calls = env.server.request_count("/releases/latest");
    assert_eq!(api_calls, 3);

    let stale_install = singctl_update::install(opts.clone(), &check.token);
    assert_eq!(stale_install.status, "error");
    assert!(stale_install.message.contains("no pending update offer"));

    let manual_again = singctl_update::check(opts.clone(), false);
    assert_eq!(manual_again.status, "available");
    assert_eq!(manual_again.token, published.token);
    assert!(env.read_state()["skipped_version"].is_null());
    let ok = singctl_update::install(opts, &manual_again.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
}

#[test]
fn offer_changes_when_hash_or_platform_changes_requiring_fresh_confirmation() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    let published = publish_new_linux(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");

    // Republish a different package for the same version: manifest hash and
    // offer token change; the old confirmation must be refused.
    let mut changed = helper_binary(NEW_VERSION, "good");
    changed.push(0);
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact("singctl-2.0.0-linux.bin", changed)],
        "changed package",
        env.clock.now(),
    );
    let stale = singctl_update::install(opts.clone(), &published.token);
    assert_eq!(stale.status, "error");
    assert!(
        stale.message.contains("changed since it was confirmed")
            || stale.message.contains("confirmation token"),
        "{}",
        stale.message
    );
    assert_eq!(env.server.package_requests(), 0);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));

    let fresh = singctl_update::check(opts.clone(), false);
    assert_eq!(fresh.status, "available");
    assert_ne!(fresh.token, published.token);
    let ok = singctl_update::install(opts, &fresh.token);
    assert_eq!(ok.status, "installed", "{}", ok.message);
}

#[test]
fn check_reports_current_for_same_older_draft_and_prerelease() {
    let env = TestEnv::new();
    let bin = install_old_binary(&env, "good");
    // Same version as current.
    env.server.publish_release(
        &env.key,
        OLD_VERSION,
        vec![linux_artifact(
            "singctl-1.0.0.bin",
            helper_binary(OLD_VERSION, "good"),
        )],
        "",
        env.clock.now(),
    );
    let (opts, _) = env.linux_options(OLD_VERSION);
    let same = singctl_update::check(opts.clone(), false);
    assert_eq!(same.status, "current", "{}", same.message);
    assert_eq!(env.server.package_requests(), 0);

    // Older version.
    env.server.publish_release(
        &env.key,
        "0.9.0",
        vec![linux_artifact(
            "singctl-0.9.0.bin",
            helper_binary(OLD_VERSION, "good"),
        )],
        "",
        env.clock.now(),
    );
    let older = singctl_update::check(opts.clone(), false);
    assert_eq!(older.status, "current", "{}", older.message);

    // Draft release is ignored.
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0.bin",
            helper_binary(NEW_VERSION, "good"),
        )],
        "",
        env.clock.now(),
    );
    env.server.update_state(|s| {
        let mut v: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        v["draft"] = serde_json::Value::Bool(true);
        s.release_json = v.to_string();
        s.release_etag = format!("\"etag-draft-{}\"", s.requests.len());
    });
    let draft = singctl_update::check(opts.clone(), false);
    assert_eq!(draft.status, "current", "{}", draft.message);
    assert!(draft.message.contains("draft"), "{}", draft.message);

    // Prerelease flag is ignored.
    env.server.update_state(|s| {
        let mut v: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        v["draft"] = serde_json::Value::Bool(false);
        v["prerelease"] = serde_json::Value::Bool(true);
        s.release_json = v.to_string();
        s.release_etag = format!("\"etag-pre-{}\"", s.requests.len());
    });
    let pre = singctl_update::check(opts.clone(), false);
    assert_eq!(pre.status, "current", "{}", pre.message);
    assert!(pre.message.contains("prerelease"), "{}", pre.message);

    // SemVer tag without leading v works.
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0.bin",
            helper_binary(NEW_VERSION, "good"),
        )],
        "",
        env.clock.now(),
    );
    env.server.update_state(|s| {
        let mut v: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        v["tag_name"] = serde_json::Value::String(NEW_VERSION.to_string());
        s.release_json = v.to_string();
        s.release_etag = format!("\"etag-nov-{}\"", s.requests.len());
    });
    let available = singctl_update::check(opts, false);
    assert_eq!(available.status, "available", "{}", available.message);
    assert_eq!(available.version, NEW_VERSION);
    assert!(fs::read(&bin).unwrap() == helper_binary(OLD_VERSION, "good"));
}
