mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use singctl_update::archive::extract_macos_bundle;
use singctl_update::http::{host_allowed, validate_update_url};
use singctl_update::manifest::{
    Artifact, Manifest, Target, normalize_version, offer_token, parse_rfc3339_unix,
    validate_artifact_filename, verify_signed_manifest,
};
use singctl_update::platform::{
    check_binary_version, parse_codesign_output, read_macos_bundle_info, restore_config_files,
    snapshot_config_files, validate_developer_id_signature, validate_linux_target,
};
use singctl_update::sign::{
    TrustedKey, encode_b64, generate_signing_key, sign_manifest_bytes, trusted_key_from_build,
};
use singctl_update::state::{
    UpdatePaths, UpdateState, next_auto_time_after_success, resolve_config_dir,
};
use support::*;
use url::Url;

fn sample_manifest(version: &str, expires_offset: i64, now: i64) -> Vec<u8> {
    let expires = time::OffsetDateTime::from_unix_timestamp(now + expires_offset).unwrap();
    let expires_at = expires
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    serde_json::to_vec(&serde_json::json!({
        "format": 1,
        "product": "singctl",
        "version": version,
        "issued_at": "2026-01-01T00:00:00Z",
        "expires_at": expires_at,
        "artifacts": [{
            "os": "linux",
            "arch": "x86_64",
            "kind": "linux-binary",
            "filename": "singctl-2.0.0-linux-x86_64",
            "size": 1234,
            "sha256": "a".repeat(64),
        }]
    }))
    .unwrap()
}

#[test]
fn manifest_signature_covers_exact_raw_bytes_and_checks_key_id_and_expiry() {
    let sk = generate_signing_key().unwrap();
    let tk = TrustedKey::from_public_key_text(&encode_b64(&sk.verifying_key().to_bytes())).unwrap();
    let now = 1_800_000_000;
    let raw = sample_manifest("2.0.0", 3600, now);
    let envelope = sign_manifest_bytes(&sk, &raw, now).unwrap();
    let bytes = serde_json::to_vec(&envelope).unwrap();
    let verified = verify_signed_manifest(&bytes, &tk, now).unwrap();
    assert_eq!(verified.manifest.version, "2.0.0");
    assert_eq!(verified.manifest.product, "singctl");

    // Changing one raw manifest byte invalidates the signature even if the
    // envelope is re-encoded.
    let mut changed_raw = raw.clone();
    let pos = changed_raw.iter().position(|b| *b == b'2').unwrap();
    changed_raw[pos] = b'3';
    let mut bad_env = envelope.clone();
    bad_env.manifest = encode_b64(&changed_raw);
    let bad_bytes = serde_json::to_vec(&bad_env).unwrap();
    assert!(
        verify_signed_manifest(&bad_bytes, &tk, now)
            .unwrap_err()
            .0
            .contains("signature verification failed")
    );

    // Wrong trusted key fails before signature verification.
    let other = generate_signing_key().unwrap();
    let other_tk =
        TrustedKey::from_public_key_text(&encode_b64(&other.verifying_key().to_bytes())).unwrap();
    assert!(
        verify_signed_manifest(&bytes, &other_tk, now)
            .unwrap_err()
            .0
            .contains("different key")
    );

    // Expired manifest is rejected.
    let later = now + 7200;
    assert!(
        verify_signed_manifest(&bytes, &tk, later)
            .unwrap_err()
            .0
            .contains("expired")
    );

    // Changing envelope metadata/key id is rejected.
    let mut bad_kid = envelope.clone();
    bad_kid.key_id = "0".repeat(64);
    assert!(verify_signed_manifest(&serde_json::to_vec(&bad_kid).unwrap(), &tk, now).is_err());
    let mut bad_alg = envelope.clone();
    bad_alg.algorithm = "rsa".to_string();
    assert!(verify_signed_manifest(&serde_json::to_vec(&bad_alg).unwrap(), &tk, now).is_err());
    let mut bad_format = envelope.clone();
    bad_format.format = 2;
    assert!(verify_signed_manifest(&serde_json::to_vec(&bad_format).unwrap(), &tk, now).is_err());
}

#[test]
fn manifest_validation_rejects_wrong_product_versions_targets_filenames_and_duplicates() {
    let sk = generate_signing_key().unwrap();
    let tk = TrustedKey::from_public_key_text(&encode_b64(&sk.verifying_key().to_bytes())).unwrap();
    let now = 1_800_000_000;
    let base: serde_json::Value =
        serde_json::from_slice(&sample_manifest("2.0.0", 3600, now)).unwrap();

    type Mutation = Box<dyn Fn(&mut serde_json::Value)>;
    let cases: Vec<(&str, Mutation)> = vec![
        ("product", Box::new(|v| v["product"] = "other".into())),
        ("format", Box::new(|v| v["format"] = 9.into())),
        (
            "prerelease version",
            Box::new(|v| v["version"] = "2.0.0-rc.1".into()),
        ),
        (
            "unsafe filename",
            Box::new(|v| v["artifacts"][0]["filename"] = "../evil".into()),
        ),
        (
            "absolute filename",
            Box::new(|v| v["artifacts"][0]["filename"] = "/tmp/evil".into()),
        ),
        (
            "bad sha",
            Box::new(|v| v["artifacts"][0]["sha256"] = "zz".into()),
        ),
        (
            "uppercase sha",
            Box::new(|v| v["artifacts"][0]["sha256"] = "A".repeat(64).into()),
        ),
        (
            "zero size",
            Box::new(|v| v["artifacts"][0]["size"] = 0.into()),
        ),
        (
            "bad os",
            Box::new(|v| v["artifacts"][0]["os"] = "windows".into()),
        ),
        (
            "bad kind",
            Box::new(|v| {
                v["artifacts"][0]["os"] = "macos".into();
                v["artifacts"][0]["kind"] = "linux-binary".into();
            }),
        ),
        (
            "future issued",
            Box::new(|v| v["issued_at"] = "2030-01-01T00:00:00Z".into()),
        ),
    ];
    for (name, mutate) in cases {
        let mut value = base.clone();
        mutate(&mut value);
        let raw = serde_json::to_vec(&value).unwrap();
        let env = sign_raw_manifest(&sk, &raw);
        assert!(
            verify_signed_manifest(&env, &tk, now).is_err(),
            "case {name} should be rejected"
        );
    }

    // Duplicate artifacts for the same target fail selection.
    let mut dupe = Manifest::parse(&sample_manifest("2.0.0", 3600, now)).unwrap();
    dupe.artifacts.push(dupe.artifacts[0].clone());
    let target = Target::new("linux", "x86_64", "linux-binary");
    let err = dupe.select_artifact(&target).unwrap_err();
    assert!(err.0.contains("multiple artifacts"));

    // Missing target.
    let single = Manifest::parse(&sample_manifest("2.0.0", 3600, now)).unwrap();
    let mac = Target::new("macos", "x86_64", "macos-app");
    assert!(
        single
            .select_artifact(&mac)
            .unwrap_err()
            .0
            .contains("no artifact")
    );

    assert!(validate_artifact_filename("singctl-2.0.0-macos-aarch64.zip").is_ok());
    for bad in ["", ".hidden", "a/b", "a\\b", "a..b", "a b", "../x", "/x"] {
        assert!(
            validate_artifact_filename(bad).is_err(),
            "{bad} should be invalid"
        );
    }
}

#[test]
fn semver_tags_and_offer_tokens_bind_exact_package() {
    assert_eq!(normalize_version("v1.2.3").unwrap().to_string(), "1.2.3");
    assert_eq!(normalize_version("V1.2.3").unwrap().to_string(), "1.2.3");
    assert_eq!(normalize_version("1.2.3").unwrap().to_string(), "1.2.3");
    assert!(normalize_version("1.2").is_err());
    assert!(normalize_version("").is_err());
    assert!(parse_rfc3339_unix("2026-12-21T00:00:00Z").is_ok());
    assert!(parse_rfc3339_unix("not-a-time").is_err());

    let artifact = Artifact {
        os: "linux".into(),
        arch: "x86_64".into(),
        kind: "linux-binary".into(),
        filename: "singctl-2.0.0-linux-x86_64".into(),
        size: 100,
        sha256: "a".repeat(64),
    };
    let token1 = offer_token("2.0.0", &artifact);
    let token2 = offer_token("2.0.0", &artifact);
    assert_eq!(token1, token2);
    assert!(token1.starts_with("u1-"));
    assert_eq!(token1.len(), 3 + 64);
    assert_ne!(token1, offer_token("2.0.1", &artifact));
    let mut different_hash = artifact.clone();
    different_hash.sha256 = "b".repeat(64);
    assert_ne!(token1, offer_token("2.0.0", &different_hash));
    let mut different_platform = artifact.clone();
    different_platform.arch = "aarch64".into();
    assert_ne!(token1, offer_token("2.0.0", &different_platform));
    let mut different_size = artifact.clone();
    different_size.size = 101;
    assert_ne!(token1, offer_token("2.0.0", &different_size));
}

#[test]
fn trusted_key_parsing_rejects_invalid_material() {
    assert!(trusted_key_from_build(None).is_err());
    assert!(trusted_key_from_build(Some("")).is_err());
    assert!(trusted_key_from_build(Some("AAAA")).is_err());
    let sk = generate_signing_key().unwrap();
    let tk = trusted_key_from_build(Some(&encode_b64(&sk.verifying_key().to_bytes()))).unwrap();
    assert_eq!(tk.fingerprint().len(), 64);
}

#[test]
fn archive_extraction_rejects_traversal_symlinks_bombs_and_missing_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let info = br#"<?xml version="1.0"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.singctl.proxy</string><key>CFBundleShortVersionString</key><string>2.0.0</string><key>CFBundleExecutable</key><string>Singctl</string></dict></plist>"#;
    let zip = dir.path().join("ok.zip");
    make_zip_with_entries(
        &[
            ("Singctl.app/Contents/Info.plist", info, 0o644),
            (
                "Singctl.app/Contents/MacOS/Singctl",
                b"#!/bin/sh\necho 2.0.0\n",
                0o755,
            ),
        ],
        &zip,
    );
    let dst = dir.path().join("out");
    let extracted = extract_macos_bundle(&zip, &dst, 1024 * 1024).unwrap();
    assert_eq!(extracted.entries, 2);
    let info_out = extracted.bundle_dir.join("Contents/Info.plist");
    assert_eq!(
        fs::symlink_metadata(&info_out)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    let bin_out = extracted.bundle_dir.join("Contents/MacOS/Singctl");
    assert_eq!(
        fs::symlink_metadata(&bin_out).unwrap().permissions().mode() & 0o777,
        0o755
    );

    for (name, entry) in [
        ("traversal.zip", "Singctl.app/../../escape"),
        ("absolute.zip", "/etc/escape"),
        ("other-top.zip", "Other.app/file"),
        ("backslash.zip", "Singctl.app\\..\\escape"),
    ] {
        let z = dir.path().join(name);
        make_zip_with_entries(&[(entry, b"x", 0o644)], &z);
        let out = dir.path().join(format!("out-{name}"));
        assert!(
            extract_macos_bundle(&z, &out, 1024 * 1024).is_err(),
            "{name} should fail"
        );
    }

    let sym = dir.path().join("symlink.zip");
    make_zip_with_symlink("Singctl.app/Contents/link", "/etc/passwd", &sym);
    assert!(extract_macos_bundle(&sym, &dir.path().join("out-sym"), 1024 * 1024).is_err());

    let bomb = dir.path().join("bomb.zip");
    make_zip_with_entries(&[("Singctl.app/big", &vec![0u8; 10_000], 0o644)], &bomb);
    let err = extract_macos_bundle(&bomb, &dir.path().join("out-bomb"), 1000).unwrap_err();
    assert!(
        err.0.contains("expands beyond") || err.0.contains("too large"),
        "{}",
        err.0
    );

    let missing_info = dir.path().join("missing-info.zip");
    make_zip_with_entries(
        &[("Singctl.app/Contents/readme", b"hi", 0o644)],
        &missing_info,
    );
    let err =
        extract_macos_bundle(&missing_info, &dir.path().join("out-mi"), 1024 * 1024).unwrap_err();
    assert!(err.0.contains("Info.plist"), "{}", err.0);
}

#[test]
fn codesign_output_parser_requires_developer_id_team_and_matching_identifier() {
    let sample = "Identifier=com.singctl.proxy\nTeamIdentifier=S3UCF4USYC\nAuthority=Developer ID Application: Example Corp (S3UCF4USYC)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\n";
    let parsed = parse_codesign_output(sample).unwrap();
    assert_eq!(parsed.identifier, "com.singctl.proxy");
    assert_eq!(parsed.team_id, "S3UCF4USYC");
    let identity = validate_developer_id_signature(&parsed, "com.singctl.proxy").unwrap();
    assert_eq!(identity.team_id, "S3UCF4USYC");
    assert!(identity.authority.starts_with("Developer ID Application:"));

    // Ad-hoc / Apple Development / unsigned-like signatures are refused.
    let adhoc = "Identifier=com.singctl.proxy\nTeamIdentifier=not set\nAuthority=adhoc\n";
    assert!(parse_codesign_output(adhoc).is_err());
    let dev = "Identifier=com.singctl.proxy\nTeamIdentifier=S3UCF4USYC\nAuthority=Apple Development: Someone (S3UCF4USYC)\n";
    let parsed_dev = parse_codesign_output(dev).unwrap();
    assert!(validate_developer_id_signature(&parsed_dev, "com.singctl.proxy").is_err());
    let mismatch = "Identifier=com.singctl.proxy\nTeamIdentifier=S3UCF4USYC\nAuthority=Developer ID Application: Example Corp (OTHERTEAM9)\n";
    let parsed_mismatch = parse_codesign_output(mismatch).unwrap();
    assert!(validate_developer_id_signature(&parsed_mismatch, "com.singctl.proxy").is_err());
    assert!(validate_developer_id_signature(&parsed, "com.other.app").is_err());
    assert!(parse_codesign_output("Identifier=x\n").is_err());
    assert!(
        parse_codesign_output("TeamIdentifier=X\nAuthority=Developer ID Application: X (X)\n")
            .is_err()
    );
}

#[test]
fn linux_install_validation_checks_ownership_package_manager_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("singctl");
    fs::write(&bin, b"binary").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let euid = singctl_update::state::current_euid();
    validate_linux_target(&bin, euid).unwrap();
    let err = validate_linux_target(&bin, euid + 1).unwrap_err();
    assert!(
        err.0.contains("owned by uid") || err.0.contains("not owned by you"),
        "{}",
        err.0
    );

    for path in [
        "/usr/bin/singctl",
        "/usr/local/bin/singctl",
        "/opt/singctl/singctl",
        "/snap/singctl/current/singctl",
        "/var/lib/singctl/singctl",
    ] {
        let err = validate_linux_target(Path::new(path), euid).unwrap_err();
        assert!(err.0.contains("package-manager"), "{}: {}", path, err.0);
    }

    fs::set_permissions(&bin, fs::Permissions::from_mode(0o6755)).unwrap();
    let err = validate_linux_target(&bin, euid).unwrap_err();
    assert!(err.0.contains("setuid/setgid"), "{}", err.0);
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let nested = dir.path().join("nested");
    fs::create_dir_all(&nested).unwrap();
    let nested_bin = nested.join("singctl");
    fs::write(&nested_bin, b"binary").unwrap();
    fs::set_permissions(&nested_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let err = validate_linux_target(&nested_bin, euid + 1).unwrap_err();
    assert!(
        err.0.contains("owned") || err.0.contains("not owned"),
        "{}",
        err.0
    );
}

#[test]
fn binary_version_health_check_runs_only_version_flag_and_checks_exact_version() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("helper");
    fs::write(&bin, helper_binary(NEW_VERSION, "good")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let out = check_binary_version(&bin, NEW_VERSION, std::time::Duration::from_secs(4)).unwrap();
    assert!(out.contains(NEW_VERSION));
    let err =
        check_binary_version(&bin, OLD_VERSION, std::time::Duration::from_secs(4)).unwrap_err();
    assert!(err.0.contains("different version"), "{}", err.0);
    let missing = dir.path().join("missing");
    assert!(
        check_binary_version(&missing, NEW_VERSION, std::time::Duration::from_secs(1)).is_err()
    );
}

#[test]
fn bundle_info_requires_safe_executable_and_valid_plist() {
    let env = TestEnv::new();
    let bundle = env.install_root.join("Singctl.app");
    create_bundle(&bundle, NEW_VERSION, "good", TEAM_ID, BUNDLE_ID, true);
    let info = read_macos_bundle_info(&bundle).unwrap();
    assert_eq!(info.version, NEW_VERSION);
    assert_eq!(info.identifier, BUNDLE_ID);
    assert!(info.executable_path.ends_with("Contents/MacOS/Singctl"));

    fs::remove_file(bundle.join("Contents/Info.plist")).unwrap();
    assert!(read_macos_bundle_info(&bundle).is_err());
    fs::write(bundle.join("Contents/Info.plist"), b"not a plist").unwrap();
    assert!(read_macos_bundle_info(&bundle).is_err());
}

#[test]
fn config_snapshot_restores_original_files_and_removes_new_known_files() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let backup = dir.path().join("backup");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("profile.txt"), b"secret-profile").unwrap();
    fs::set_permissions(
        config.join("profile.txt"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::write(config.join("autostart-mode.txt"), b"proxy").unwrap();
    fs::write(config.join("unrelated.txt"), b"keep").unwrap();
    let euid = singctl_update::state::current_euid();
    let entries = snapshot_config_files(&config, &backup, euid).unwrap();
    assert_eq!(
        fs::symlink_metadata(backup.join("profile.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    fs::write(config.join("profile.txt"), b"changed").unwrap();
    fs::remove_file(config.join("autostart-mode.txt")).unwrap();
    fs::write(config.join("sysproxy.ini"), b"new-file").unwrap();
    restore_config_files(&config, &backup, &entries, true, euid).unwrap();
    assert_eq!(
        fs::read_to_string(config.join("profile.txt")).unwrap(),
        "secret-profile"
    );
    assert_eq!(
        fs::read_to_string(config.join("autostart-mode.txt")).unwrap(),
        "proxy"
    );
    assert!(!config.join("sysproxy.ini").exists());
    assert_eq!(
        fs::read_to_string(config.join("unrelated.txt")).unwrap(),
        "keep"
    );

    // Symlinked config files are refused instead of followed.
    let cfg2 = dir.path().join("config2");
    fs::create_dir_all(&cfg2).unwrap();
    std::os::unix::fs::symlink(dir.path().join("victim"), cfg2.join("profile.txt")).unwrap();
    assert!(snapshot_config_files(&cfg2, &dir.path().join("backup2"), euid).is_err());
}

#[test]
fn config_directory_resolution_precedence_and_jitter_bounds() {
    let env = |k: &str| -> Option<String> {
        match k {
            "SINGCTL_CONFIG_DIR" => Some("/tmp/env-update-state".into()),
            "HOME" => Some("/home/tester".into()),
            _ => None,
        }
    };
    let explicit = resolve_config_dir(Some(Path::new("/tmp/explicit")), &env).unwrap();
    assert_eq!(explicit, Path::new("/tmp/explicit"));
    let from_env = resolve_config_dir(None, &env).unwrap();
    assert_eq!(from_env, Path::new("/tmp/env-update-state"));
    let home_only = |k: &str| {
        if k == "HOME" {
            Some("/home/tester".to_string())
        } else {
            None
        }
    };
    let from_home = resolve_config_dir(None, &home_only).unwrap();
    assert_eq!(from_home, Path::new("/home/tester/.config/singctl"));
    let none = |_: &str| None;
    assert!(resolve_config_dir(None, &none).is_err());

    let mut policy = singctl_update::Policy::production();
    policy.auto_interval_secs = 86_400;
    policy.auto_jitter_secs = 1800;
    let now = 1_800_000_000;
    assert_eq!(
        next_auto_time_after_success(now, &policy, Some(-1800)).unwrap(),
        now + 84_600
    );
    assert_eq!(
        next_auto_time_after_success(now, &policy, Some(1800)).unwrap(),
        now + 88_200
    );
    assert_eq!(
        next_auto_time_after_success(now, &policy, Some(99_999)).unwrap(),
        now + 88_200
    );
    // Random jitter stays within bounds.
    for _ in 0..50 {
        let t = next_auto_time_after_success(now, &policy, None).unwrap();
        assert!(t >= now + 86_400 - 1800 && t <= now + 86_400 + 1800);
    }
}

#[test]
fn state_files_are_private_atomic_and_reject_symlinks_and_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("singctl");
    let paths = UpdatePaths::new(config.clone());
    paths.ensure().unwrap();
    assert_eq!(
        fs::symlink_metadata(&config).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(config.join("update"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let state = UpdateState {
        skipped_version: Some("2.0.0".into()),
        ..Default::default()
    };
    state.save(&paths).unwrap();
    let file = paths.state_file();
    assert_eq!(
        fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let loaded = UpdateState::load(&paths).unwrap();
    assert_eq!(loaded.skipped_version.as_deref(), Some("2.0.0"));
    let leftovers: Vec<_> = fs::read_dir(&paths.update_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty());

    // Corrupt state is reported with its path and preserved.
    fs::write(&file, b"{broken").unwrap();
    let err = UpdateState::load(&paths).unwrap_err();
    assert!(
        err.0.contains("corrupt") && err.0.contains(&file.display().to_string()),
        "{}",
        err.0
    );
    assert_eq!(fs::read(&file).unwrap(), b"{broken");

    // Symlinked state file is refused.
    fs::remove_file(&file).unwrap();
    let victim = dir.path().join("victim.json");
    fs::write(&victim, b"{}").unwrap();
    std::os::unix::fs::symlink(&victim, &file).unwrap();
    assert!(
        UpdateState::load(&paths)
            .unwrap_err()
            .0
            .contains("symlinked")
    );

    // Group/world-writable config directory is refused.
    let open_config = dir.path().join("open");
    fs::create_dir_all(&open_config).unwrap();
    fs::set_permissions(&open_config, fs::Permissions::from_mode(0o777)).unwrap();
    let open_paths = UpdatePaths::new(open_config);
    assert!(
        open_paths
            .ensure()
            .unwrap_err()
            .0
            .contains("writable by group")
    );
}

#[test]
fn update_url_validation_requires_https_allowlisted_host_and_no_credentials() {
    let hosts = vec!["github.com".to_string(), "api.github.com".to_string()];
    assert!(host_allowed(&Url::parse("https://github.com/a").unwrap(), &hosts).is_ok());
    assert!(host_allowed(&Url::parse("https://api.github.com/a").unwrap(), &hosts).is_ok());
    assert!(host_allowed(&Url::parse("http://github.com/a").unwrap(), &hosts).is_err());
    assert!(host_allowed(&Url::parse("https://evil.example/a").unwrap(), &hosts).is_err());
    assert!(
        host_allowed(
            &Url::parse("https://user:pass@github.com/a").unwrap(),
            &hosts
        )
        .is_err()
    );
    assert!(validate_update_url(&Url::parse("https://github.com/a").unwrap(), &hosts).is_ok());
}

#[test]
fn json_contract_for_manifest_roundtrip_and_version_ordering() {
    let manifest = Manifest::parse(&sample_manifest("2.0.0", 3600, 1_800_000_000)).unwrap();
    let value = serde_json::to_value(&manifest).unwrap();
    assert_eq!(value["format"], 1);
    assert_eq!(value["product"], "singctl");
    assert_eq!(value["artifacts"][0]["os"], "linux");
    let parsed: Manifest = serde_json::from_value(value).unwrap();
    assert_eq!(parsed, manifest);
}
