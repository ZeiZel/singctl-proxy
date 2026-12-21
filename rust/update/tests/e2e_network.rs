mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use singctl_update::reply::{ActionResult, CheckReply};
use singctl_update::runtime::RuntimeOptions;
use singctl_update::sign::trusted_key_from_build;
use singctl_update::sign::{encode_b64, generate_signing_key};
use support::*;

fn install_old(env: &TestEnv) -> std::path::PathBuf {
    let bin_dir = env.install_root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("singctl");
    fs::write(&bin, helper_binary(OLD_VERSION, "good")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn publish(env: &TestEnv, mode: &str) -> PublishedRelease {
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0-linux.bin",
            helper_binary(NEW_VERSION, mode),
        )],
        "Release notes for 2.0.0",
        env.clock.now(),
    )
}

#[test]
fn json_reply_shapes_match_shared_contract() {
    let env = TestEnv::new();
    publish(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts, false);
    let value = serde_json::to_value(&check).unwrap();
    let keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(|s| s.as_str())
        .collect();
    assert_eq!(keys.len(), 8);
    for key in [
        "status", "version", "current", "size", "notes", "url", "token", "message",
    ] {
        assert!(value.get(key).is_some(), "missing key {key}");
    }
    assert!(value["size"].is_u64());
    let action = ActionResult::error("x");
    let av = serde_json::to_value(&action).unwrap();
    assert!(av.get("status").is_some() && av.get("message").is_some());
    let deserialized: CheckReply = serde_json::from_value(value).unwrap();
    assert_eq!(deserialized.status, "available");
}

#[test]
fn unconfigured_signer_fails_closed_with_specific_message() {
    let err = trusted_key_from_build(None).unwrap_err();
    assert!(
        err.0
            .contains("no trusted update public key is configured in this build")
    );
    let err = trusted_key_from_build(Some("   ")).unwrap_err();
    assert!(err.0.contains("trusted update public key"));
    let err = trusted_key_from_build(Some("not-base64!!")).unwrap_err();
    assert!(err.0.contains("trusted update public key"));
    let err = trusted_key_from_build(Some(&encode_b64(&[1u8; 31]))).unwrap_err();
    assert!(err.0.contains("32 raw Ed25519 bytes"));

    if option_env!("SINGCTL_UPDATE_PUBLIC_KEY").is_none() {
        let env = TestEnv::new();
        let mut opts = RuntimeOptions::production();
        opts.state_dir = Some(env.state_dir.clone());
        opts.current_version = Some(OLD_VERSION.to_string());
        let reply = singctl_update::check(opts.clone(), false);
        assert_eq!(reply.status, "error");
        assert!(
            reply
                .message
                .contains("no trusted update public key is configured in this build"),
            "{}",
            reply.message
        );
        let install = singctl_update::install(opts, "u1-anything");
        assert_eq!(install.status, "error");
        assert!(install.message.contains("no trusted update public key"));
    }
}

#[test]
fn offline_and_server_errors_are_errors_not_current() {
    let env = TestEnv::new();
    install_old(&env);
    publish(&env, "good");
    let (mut opts, _) = env.linux_options(OLD_VERSION);
    env.server.update_state(|s| s.release_fail_count = 10);
    let failed = singctl_update::check(opts.clone(), false);
    assert_eq!(failed.status, "error");
    assert!(failed.message.contains("HTTP 503"), "{}", failed.message);
    assert_eq!(env.server.request_count("/releases/latest"), 3);

    // Connection refused (closed loopback port) must not look like "current".
    opts.policy.api_url =
        "https://127.0.0.1:1/repos/ZeiZel/singctl-proxy/releases/latest".to_string();
    opts.policy.connect_timeout = Duration::from_millis(200);
    opts.policy.request_timeout = Duration::from_millis(500);
    let offline = singctl_update::check(opts.clone(), false);
    assert_eq!(offline.status, "error");
    assert!(!offline.message.is_empty());
    let auto_offline = singctl_update::check(opts.clone(), true);
    assert_eq!(auto_offline.status, "error");

    // Restore server: retries can recover after transient 503s.
    env.server.update_state(|s| s.release_fail_count = 2);
    let (fresh_opts, _) = env.linux_options(OLD_VERSION);
    let recovered = singctl_update::check(fresh_opts, false);
    assert_eq!(recovered.status, "available", "{}", recovered.message);
    assert_eq!(env.server.request_count("/releases/latest"), 6);
}

#[test]
fn rate_limit_retry_after_defers_auto_checks_and_persists_backoff() {
    let env = TestEnv::new();
    install_old(&env);
    publish(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    env.server.update_state(|s| {
        s.release_status = 429;
        s.release_headers = vec![("Retry-After".to_string(), "120".to_string())];
    });
    let start = env.clock.now();
    let deferred = singctl_update::check(opts.clone(), true);
    assert_eq!(deferred.status, "deferred", "{}", deferred.message);
    assert!(
        deferred.message.contains("rate limit"),
        "{}",
        deferred.message
    );
    let state = env.read_state();
    assert_eq!(state["backoff_until"].as_i64().unwrap(), start + 120);
    let requests = env.server.request_count("/releases/latest");
    assert_eq!(requests, 1);

    let still = singctl_update::check(opts.clone(), true);
    assert_eq!(still.status, "deferred");
    assert_eq!(env.server.request_count("/releases/latest"), requests);

    env.clock.advance(121);
    env.server.update_state(|s| {
        s.release_status = 200;
        s.release_headers.clear();
    });
    let available = singctl_update::check(opts, true);
    assert_eq!(available.status, "available", "{}", available.message);
    assert!(env.read_state()["backoff_until"].is_null());
}

#[test]
fn forbidden_403_handling_distinguishes_rate_limit_from_plain_denial() {
    let env = TestEnv::new();
    install_old(&env);
    publish(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);

    env.server.update_state(|s| {
        s.release_status = 403;
        s.release_headers = vec![
            ("x-ratelimit-remaining".to_string(), "0".to_string()),
            (
                "x-ratelimit-reset".to_string(),
                (env.clock.now() + 300).to_string(),
            ),
        ];
    });
    let limited = singctl_update::check(opts.clone(), true);
    assert_eq!(limited.status, "deferred", "{}", limited.message);
    assert_eq!(
        env.read_state()["backoff_until"].as_i64().unwrap(),
        env.clock.now() + 300
    );

    env.server.update_state(|s| {
        s.release_headers.clear();
        s.release_status = 403;
    });
    let manual = singctl_update::check(opts.clone(), false);
    assert_eq!(manual.status, "error");
    assert!(manual.message.contains("403"), "{}", manual.message);
    assert_eq!(env.server.request_count("/releases/latest"), 2);

    env.server.update_state(|s| s.release_status = 404);
    let not_found = singctl_update::check(opts, false);
    assert_eq!(not_found.status, "error");
    assert!(
        not_found.message.contains("no published release"),
        "{}",
        not_found.message
    );
    assert_eq!(env.server.request_count("/releases/latest"), 3);
}

#[test]
fn retry_after_within_inline_cap_retries_and_succeeds() {
    let env = TestEnv::new();
    install_old(&env);
    publish(&env, "good");
    let (mut opts, _) = env.linux_options(OLD_VERSION);
    opts.policy.inline_retry_cap = Duration::from_secs(3);
    env.server.update_state(|s| s.rate_limit_first = 1);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "available", "{}", reply.message);
    assert_eq!(env.server.request_count("/releases/latest"), 2);

    // When the rate limit outlives the retry budget it becomes a deferred
    // automatic check rather than an endless retry loop.
    env.server.update_state(|s| {
        s.rate_limit_first = 10;
    });
    let env2 = TestEnv::new();
    install_old(&env2);
    publish(&env2, "good");
    let (mut opts2, _) = env2.linux_options(OLD_VERSION);
    opts2.policy.inline_retry_cap = Duration::from_millis(10);
    env2.server.update_state(|s| s.rate_limit_first = 10);
    let limited = singctl_update::check(opts2, true);
    assert_eq!(limited.status, "deferred");
    assert_eq!(env2.server.request_count("/releases/latest"), 1);
}

fn publish_then_tamper_manifest(
    env: &TestEnv,
    transform: impl FnOnce(&mut serde_json::Value, &mut Vec<u8>),
) -> PublishedRelease {
    let published = publish(env, "good");
    env.server.update_state(|s| {
        let mut envelope: serde_json::Value = serde_json::from_slice(
            s.assets
                .get("/assets/singctl-update-manifest.json")
                .unwrap(),
        )
        .unwrap();
        let mut raw = published.manifest_raw.clone();
        transform(&mut envelope, &mut raw);
        let bytes = serde_json::to_vec(&envelope).unwrap();
        s.assets.insert(
            "/assets/singctl-update-manifest.json".to_string(),
            bytes.clone(),
        );
        let mut release: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        for asset in release["assets"].as_array_mut().unwrap() {
            if asset["name"] == "singctl-update-manifest.json" {
                asset["size"] = serde_json::Value::from(bytes.len());
            }
        }
        s.release_json = release.to_string();
    });
    published
}

#[test]
fn bad_signature_and_wrong_key_and_expired_manifest_are_rejected() {
    // Bad signature: flip signature bytes but keep envelope well-formed.
    let env = TestEnv::new();
    install_old(&env);
    publish_then_tamper_manifest(&env, |envelope, _raw| {
        let sig = envelope["signature"].as_str().unwrap().to_string();
        let mut bytes = singctl_update::sign::decode_b64(&sig).unwrap();
        bytes[0] ^= 0xff;
        envelope["signature"] = serde_json::Value::String(encode_b64(&bytes));
    });
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts.clone(), false);
    assert_eq!(reply.status, "error");
    assert!(
        reply.message.contains("signature verification failed"),
        "{}",
        reply.message
    );
    assert_eq!(env.server.package_requests(), 0);
    assert!(env.read_state()["offer"].is_null());

    // Wrong signing key: valid signature from a different key.
    let env = TestEnv::new();
    install_old(&env);
    let other_key = generate_signing_key().unwrap();
    env.server.publish_release(
        &other_key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0-linux.bin",
            helper_binary(NEW_VERSION, "good"),
        )],
        "notes",
        env.clock.now(),
    );
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "error");
    assert!(reply.message.contains("different key"), "{}", reply.message);
    assert_eq!(env.server.package_requests(), 0);

    // Expired manifest.
    let env = TestEnv::new();
    install_old(&env);
    let expired_publish_at = env.clock.now() - 7200;
    env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact(
            "singctl-2.0.0-linux.bin",
            helper_binary(NEW_VERSION, "good"),
        )],
        "notes",
        expired_publish_at,
    );
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "error");
    assert!(reply.message.contains("expired"), "{}", reply.message);
    assert_eq!(env.server.package_requests(), 0);

    // Malformed envelope.
    let env = TestEnv::new();
    install_old(&env);
    let published = publish(&env, "good");
    env.server.update_state(|s| {
        let bytes = b"{not-json".to_vec();
        s.assets.insert(
            "/assets/singctl-update-manifest.json".to_string(),
            bytes.clone(),
        );
        let mut release: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        for asset in release["assets"].as_array_mut().unwrap() {
            if asset["name"] == "singctl-update-manifest.json" {
                asset["size"] = serde_json::Value::from(bytes.len());
            }
        }
        s.release_json = release.to_string();
    });
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "error");
    assert!(
        reply.message.contains("malformed signed manifest"),
        "{}",
        reply.message
    );
    let _ = published;
}

#[test]
fn missing_manifest_explains_unavailability_and_never_downloads_package() {
    let env = TestEnv::new();
    install_old(&env);
    publish(&env, "good");
    env.server.update_state(|s| {
        let mut release: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        release["assets"] = serde_json::Value::Array(
            release["assets"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|a| a["name"] != "singctl-update-manifest.json")
                .cloned()
                .collect(),
        );
        s.release_json = release.to_string();
    });
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "error");
    assert!(
        reply.message.contains("signed Rust update manifest")
            && reply.message.contains("unavailable"),
        "{}",
        reply.message
    );
    assert_eq!(env.server.package_requests(), 0);
}

#[test]
fn manifest_version_and_target_mismatches_are_rejected() {
    // Manifest version differs from GitHub release version.
    let env = TestEnv::new();
    install_old(&env);
    let published = publish(&env, "good");
    let mut manifest: serde_json::Value = serde_json::from_slice(&published.manifest_raw).unwrap();
    manifest["version"] = serde_json::Value::String("2.0.1".to_string());
    let raw = serde_json::to_vec(&manifest).unwrap();
    let envelope = sign_raw_manifest(&env.key, &raw);
    env.server.update_state(|s| {
        s.assets.insert(
            "/assets/singctl-update-manifest.json".to_string(),
            envelope.clone(),
        );
        let mut release: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        for asset in release["assets"].as_array_mut().unwrap() {
            if asset["name"] == "singctl-update-manifest.json" {
                asset["size"] = serde_json::Value::from(envelope.len());
            }
        }
        s.release_json = release.to_string();
    });
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "error");
    assert!(
        reply
            .message
            .contains("does not match GitHub release version"),
        "{}",
        reply.message
    );
    assert_eq!(env.server.package_requests(), 0);

    // Manifest has no artifact for this target.
    let env = TestEnv::new();
    install_old(&env);
    let published = publish(&env, "good");
    let mut manifest: serde_json::Value = serde_json::from_slice(&published.manifest_raw).unwrap();
    let other_arch = if host_arch() == "aarch64" {
        "x86_64"
    } else {
        "aarch64"
    };
    manifest["artifacts"][0]["arch"] = serde_json::Value::String(other_arch.to_string());
    let raw = serde_json::to_vec(&manifest).unwrap();
    let envelope = sign_raw_manifest(&env.key, &raw);
    env.server.update_state(|s| {
        s.assets.insert(
            "/assets/singctl-update-manifest.json".to_string(),
            envelope.clone(),
        );
        let mut release: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        for asset in release["assets"].as_array_mut().unwrap() {
            if asset["name"] == "singctl-update-manifest.json" {
                asset["size"] = serde_json::Value::from(envelope.len());
            }
        }
        s.release_json = release.to_string();
    });
    let (opts, _) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    assert_eq!(reply.status, "error");
    assert!(
        reply.message.contains("no artifact for target"),
        "{}",
        reply.message
    );
    assert_eq!(env.server.package_requests(), 0);
}

#[test]
fn expired_offer_is_rejected_at_install_before_network_or_download() {
    let env = TestEnv::new();
    let bin = install_old(&env);
    publish(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    env.clock.advance(3601);
    let install = singctl_update::install(opts, &check.token);
    assert_eq!(install.status, "error");
    assert!(install.message.contains("expired"), "{}", install.message);
    assert_eq!(env.server.package_requests(), 0);
    assert_eq!(env.server.request_count("/releases/latest"), 1);
    assert_eq!(fs::read(&bin).unwrap(), helper_binary(OLD_VERSION, "good"));
}

#[test]
fn failed_manifest_check_clears_previous_offer() {
    let env = TestEnv::new();
    install_old(&env);
    let published = publish(&env, "good");
    let (opts, _) = env.linux_options(OLD_VERSION);
    let check = singctl_update::check(opts.clone(), false);
    assert_eq!(check.status, "available");
    env.server.update_state(|s| {
        s.assets.insert(
            "/assets/singctl-update-manifest.json".to_string(),
            b"{}".to_vec(),
        );
        let mut release: serde_json::Value = serde_json::from_str(&s.release_json).unwrap();
        for asset in release["assets"].as_array_mut().unwrap() {
            if asset["name"] == "singctl-update-manifest.json" {
                asset["size"] = serde_json::Value::from(2);
            }
        }
        s.release_json = release.to_string();
    });
    let broken = singctl_update::check(opts.clone(), false);
    assert_eq!(broken.status, "error");
    assert!(env.read_state()["offer"].is_null());
    let install = singctl_update::install(opts, &published.token);
    assert_eq!(install.status, "error");
    assert!(install.message.contains("no pending update offer"));
    assert_eq!(env.server.package_requests(), 0);
}

#[test]
fn unknown_cli_arguments_return_usage_exit_code() {
    let code = singctl_update::run_with(&["bogus".to_string()], RuntimeOptions::production());
    assert_eq!(code, 2);
    let code = singctl_update::run_with(
        &["install".to_string(), "--json".to_string()],
        RuntimeOptions::production(),
    );
    assert_eq!(code, 2);
}
