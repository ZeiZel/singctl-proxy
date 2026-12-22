mod support;

use singctl_platform::installer::{Installer, UnitKind, linux_desktop_entry, mac_info_plist};
use singctl_platform::netstate::TargetOs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn write_binary(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup() -> (
    support::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = support::TempDir::new("installer");
    let root = tmp.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let config_dir = root.join(".config/singctl");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Synthetic personal profile that uninstall must preserve.
    std::fs::write(config_dir.join("profile.txt"), "synthetic-profile\n").unwrap();
    std::fs::write(config_dir.join("subscriptions.json"), "[]").unwrap();
    let source = tmp.join("singctl-source");
    write_binary(&source, b"#!/bin/sh\necho synthetic-1.18.0-dev.0\n");
    (tmp, root, config_dir, source)
}

#[test]
fn mac_install_layout_verify_and_uninstall_preserves_profiles() {
    let (_tmp, root, config_dir, source) = setup();
    let inst = Installer::new(&root, &config_dir, &source, TargetOs::MacOs, "1.18.0-dev.0");
    let report = inst.install().unwrap();
    assert_eq!(report.os, TargetOs::MacOs);
    assert_eq!(report.version, "1.18.0-dev.0");
    assert_eq!(report.units.len(), 2);
    assert_eq!(report.units[0].kind, UnitKind::AppDir);
    assert_eq!(report.units[1].kind, UnitKind::Symlink);

    let canon_root = std::fs::canonicalize(&root).unwrap();
    let app = root.join("Applications/Singctl.app");
    let exe = app.join("Contents/MacOS/singctl");
    let link = root.join(".local/bin/singctl");
    let expected_link_target = canon_root.join("Applications/Singctl.app/Contents/MacOS/singctl");
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        std::fs::read(&source).unwrap()
    );
    assert_eq!(
        std::fs::metadata(&exe).unwrap().permissions().mode() & 0o111,
        0o111
    );
    let plist = std::fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
    assert!(plist.contains("<string>com.singctl.proxy</string>"));
    assert!(plist.contains("<string>1.18.0-dev.0</string>"));
    assert!(plist.contains("SingctlManaged"));
    assert!(plist.contains("SINGCTL_GUI_LAUNCH"));
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), expected_link_target);
    let state = config_dir.join("install-state.json");
    assert!(state.exists());
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // No leftover staging/backup/journal directories.
    for entry in std::fs::read_dir(&root).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".singctl-"), "leftover {name}");
    }
    assert!(!config_dir.join("install-journal.json").exists());

    // Uninstall only removes installed artifacts, leaves profiles and config.
    let report = inst.uninstall().unwrap();
    assert!(report.state_removed);
    assert_eq!(report.removed.len(), 2);
    assert!(!app.exists());
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(!state.exists());
    assert_eq!(
        std::fs::read_to_string(config_dir.join("profile.txt")).unwrap(),
        "synthetic-profile\n"
    );
    assert!(config_dir.join("subscriptions.json").exists());
    assert!(inst.uninstall().is_err());
}

#[test]
fn linux_install_layout_verify_and_uninstall() {
    let (_tmp, root, config_dir, source) = setup();
    let inst = Installer::new(&root, &config_dir, &source, TargetOs::Linux, "1.18.0-dev.0");
    let report = inst.install().unwrap();
    assert_eq!(report.os, TargetOs::Linux);
    assert_eq!(report.units.len(), 3);
    let canon_root = std::fs::canonicalize(&root).unwrap();
    let bin = root.join(".local/bin/singctl");
    let canon_bin = canon_root.join(".local/bin/singctl");
    assert_eq!(
        std::fs::read(&bin).unwrap(),
        std::fs::read(&source).unwrap()
    );
    assert_eq!(
        std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let desktop =
        std::fs::read_to_string(root.join(".local/share/applications/singctl.desktop")).unwrap();
    assert!(desktop.contains("X-Singctl-Managed=true"));
    assert!(desktop.contains(&format!("Exec={} gui", canon_bin.display())));
    assert!(desktop.contains("Terminal=false"));
    let unit = std::fs::read_to_string(root.join(".config/systemd/user/com.singctl.proxy.service"))
        .unwrap();
    assert!(unit.contains("# singctl user unit (managed); do not edit"));
    assert!(unit.contains(&format!("ExecStart={} --daemon", canon_bin.display())));
    assert!(unit.contains(&format!(
        "Environment=SINGCTL_CONFIG_DIR={}",
        config_dir.display()
    )));
    assert!(unit.contains("WantedBy=default.target"));
    // unit is installed but not enabled as a symlink
    let wants = root.join(".config/systemd/user/default.target.wants/com.singctl.proxy.service");
    assert!(!wants.exists());
    assert!(config_dir.join("install-state.json").exists());
    let report = inst.uninstall().unwrap();
    assert_eq!(report.removed.len(), 3);
    assert!(!bin.exists());
    assert!(
        !root
            .join(".local/share/applications/singctl.desktop")
            .exists()
    );
    assert!(
        !root
            .join(".config/systemd/user/com.singctl.proxy.service")
            .exists()
    );
    assert!(config_dir.join("profile.txt").exists());
}

#[test]
fn begin_rollback_restores_previous_install_and_commit_removes_backup() {
    let (_tmp, root, config_dir, source1) = setup();
    let inst1 = Installer::new(
        &root,
        &config_dir,
        &source1,
        TargetOs::MacOs,
        "1.18.0-dev.0",
    );
    inst1.install().unwrap();
    let exe = root.join("Applications/Singctl.app/Contents/MacOS/singctl");
    let state_path = config_dir.join("install-state.json");
    let state_v1 = std::fs::read(&state_path).unwrap();
    let exe_v1 = std::fs::read(&exe).unwrap();

    let source2 = root.parent().unwrap().join("singctl-source-v2");
    write_binary(&source2, b"#!/bin/sh\necho synthetic-v2\n");
    let inst2 = Installer::new(&root, &config_dir, &source2, TargetOs::MacOs, "1.18.1");
    let tx = inst2.begin().unwrap();
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        std::fs::read(&source2).unwrap()
    );
    assert!(config_dir.join("install-journal.json").exists());
    // Second transaction while lock held must fail.
    let err = inst2.begin().unwrap_err();
    assert!(err.contains("holds the lock"), "{err}");
    tx.rollback().unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), exe_v1);
    assert_eq!(std::fs::read(&state_path).unwrap(), state_v1);
    assert!(!config_dir.join("install-journal.json").exists());
    for entry in std::fs::read_dir(&root).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".singctl-"), "leftover {name}");
    }

    // Successful commit removes backups/journal and leaves the new version.
    let tx = inst2.begin().unwrap();
    let report = tx.commit().unwrap();
    assert_eq!(report.version, "1.18.1");
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        std::fs::read(&source2).unwrap()
    );
    assert!(config_dir.join("install-state.json").exists());
    assert!(!config_dir.join("install-journal.json").exists());
    for entry in std::fs::read_dir(&root).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".singctl-"), "leftover {name}");
    }
}

#[test]
fn uninstall_refuses_modified_or_foreign_files_and_leaves_everything() {
    let (_tmp, root, config_dir, source) = setup();
    let inst = Installer::new(&root, &config_dir, &source, TargetOs::Linux, "1.18.0-dev.0");
    inst.install().unwrap();
    let desktop = root.join(".local/share/applications/singctl.desktop");
    let orig = std::fs::read_to_string(&desktop).unwrap();
    std::fs::write(&desktop, format!("{orig}# appended\n")).unwrap();
    let err = inst.uninstall().unwrap_err();
    assert!(err.contains("modified since install"), "{err}");
    assert!(root.join(".local/bin/singctl").exists());
    assert!(config_dir.join("install-state.json").exists());
    // Restore exact file, then tamper the binary instead.
    std::fs::write(&desktop, orig).unwrap();
    std::fs::write(root.join(".local/bin/singctl"), b"foreign binary").unwrap();
    let err = inst.uninstall().unwrap_err();
    assert!(err.contains("modified since install"), "{err}");
    assert!(desktop.exists());
    assert!(config_dir.join("install-state.json").exists());

    // Symlink CLI replaced by a regular file: uninstall refuses.
    let (_tmp2, root2, config2, source2) = setup();
    let inst2 = Installer::new(&root2, &config2, &source2, TargetOs::MacOs, "1.18.0-dev.0");
    inst2.install().unwrap();
    let link = root2.join(".local/bin/singctl");
    std::fs::remove_file(&link).unwrap();
    std::fs::write(&link, "foreign").unwrap();
    let err = inst2.uninstall().unwrap_err();
    assert!(err.contains("not a symlink"), "{err}");
    assert!(root2.join("Applications/Singctl.app").exists());

    // State with wrong root is refused.
    let state_path = config2.join("install-state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    state["root"] = serde_json::Value::String("/some/other/root".to_string());
    std::fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let err = inst2.uninstall().unwrap_err();
    assert!(err.contains("does not match target root"), "{err}");
}

#[test]
fn validation_rejects_bad_source_root_version_and_components() {
    let tmp = support::TempDir::new("installer-bad");
    let root = tmp.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let config = tmp.join("config");
    let src = tmp.join("src");
    write_binary(&src, b"bin");

    let bad_version = Installer::new(&root, &config, &src, TargetOs::Linux, "bad\nversion");
    assert!(
        bad_version
            .install()
            .unwrap_err()
            .contains("invalid version")
    );

    let symlink_src = tmp.join("link-src");
    std::os::unix::fs::symlink(&src, &symlink_src).unwrap();
    let inst = Installer::new(&root, &config, &symlink_src, TargetOs::Linux, "1.0.0");
    assert!(inst.install().unwrap_err().contains("symlinked source"));

    let non_exec = tmp.join("nonexec");
    std::fs::write(&non_exec, b"x").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    let inst = Installer::new(&root, &config, &non_exec, TargetOs::Linux, "1.0.0");
    assert!(inst.install().unwrap_err().contains("not executable"));

    let real_root = tmp.join("real-root");
    std::fs::create_dir_all(&real_root).unwrap();
    let link_root = tmp.join("link-root");
    std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
    let inst = Installer::new(&link_root, &config, &src, TargetOs::Linux, "1.0.0");
    assert!(
        inst.install()
            .unwrap_err()
            .contains("symlinked target root")
    );

    let rel_root = Path::new("relative-root");
    let inst = Installer::new(rel_root, &config, &src, TargetOs::Linux, "1.0.0");
    assert!(inst.install().unwrap_err().contains("absolute"));

    // Foreign existing CLI file is preserved: install refuses rather than
    // overwriting unmanaged content.
    let foreign_root = tmp.join("foreign-root");
    std::fs::create_dir_all(foreign_root.join(".local/bin")).unwrap();
    std::fs::write(foreign_root.join(".local/bin/singctl"), b"foreign-old").unwrap();
    let inst = Installer::new(&foreign_root, &config, &src, TargetOs::Linux, "1.0.0");
    let err = inst.begin().unwrap_err();
    assert!(
        err.contains("refusing to replace existing unmanaged path"),
        "{err}"
    );
    assert_eq!(
        std::fs::read(foreign_root.join(".local/bin/singctl")).unwrap(),
        b"foreign-old"
    );
    assert!(!config.join("install-state.json").exists());

    // Helper content builders are deterministic.
    let plist = mac_info_plist("1.18.0-dev.0").unwrap();
    assert!(plist.contains("<string>1.18.0-dev.0</string>"));
    let desktop = linux_desktop_entry(Path::new("/home/u/.local/bin/singctl")).unwrap();
    assert!(desktop.contains("Exec=/home/u/.local/bin/singctl gui"));
    let quoted = linux_desktop_entry(Path::new("/home/u/my apps/singctl")).unwrap();
    assert!(quoted.contains("Exec=\"/home/u/my apps/singctl\" gui"));
}

#[test]
fn system_extension_executable_staging_verify_and_tamper_refusal() {
    use singctl_platform::neetext::{EXTENSION_BUNDLE_NAME, verify_system_extension_bundle};
    let (_tmp, root, config_dir, source) = setup();
    let ext = root.parent().unwrap().join("singctl-netext");
    write_binary(&ext, b"synthetic-netext-binary");
    let inst = Installer::new(&root, &config_dir, &source, TargetOs::MacOs, "1.18.0-dev.0")
        .with_system_extension_executable(&ext, Some("TEAM123456".to_string()));
    let report = inst.install().unwrap();
    assert!(report.units[0].extension_sha256.is_some());
    let app = root.join("Applications/Singctl.app");
    let ext_dir = app
        .join("Contents/Library/SystemExtensions")
        .join(EXTENSION_BUNDLE_NAME);
    let ext_exe = ext_dir.join("Contents/MacOS/singctl-netext");
    assert_eq!(
        std::fs::read(&ext_exe).unwrap(),
        std::fs::read(&ext).unwrap()
    );
    assert_eq!(
        std::fs::metadata(&ext_exe).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let plist = std::fs::read_to_string(ext_dir.join("Contents/Info.plist")).unwrap();
    assert!(plist.contains("<string>com.singctl.proxy.netext</string>"));
    assert!(plist.contains("<string>SYSX</string>"));
    assert!(plist.contains("TEAM123456.com.singctl.proxy.netext"));
    assert!(plist.contains("com.apple.networkextension.app-proxy"));
    assert!(plist.contains("SingctlTransparentProxyProvider"));
    let info = verify_system_extension_bundle(&ext_dir).unwrap();
    assert_eq!(info.short_version, "1.18.0-dev.0");
    assert_eq!(
        report.units[0].extension_sha256.as_deref(),
        Some(info.digest.as_str())
    );
    // Host Info.plist carries the usage description and managed marker.
    let host_plist = std::fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
    assert!(host_plist.contains("NSSystemExtensionUsageDescription"));
    // Tampering with the extension executable is detected on uninstall and
    // preserves the whole install for inspection.
    let original = std::fs::read(&ext_exe).unwrap();
    std::fs::write(&ext_exe, b"tampered-extension").unwrap();
    let err = inst.uninstall().unwrap_err();
    assert!(
        err.contains("modified since install") || err.contains("not valid"),
        "{err}"
    );
    assert!(app.exists());
    assert!(config_dir.join("install-state.json").exists());
    std::fs::write(&ext_exe, &original).unwrap();
    let uninstalled = inst.uninstall().unwrap();
    assert_eq!(uninstalled.removed.len(), 2);
    assert!(!app.exists());
    assert!(!ext_dir.exists());
}

#[test]
fn system_extension_prebuilt_bundle_copy_and_rollback() {
    use singctl_platform::neetext::{
        EXTENSION_BUNDLE_NAME, netext_info_plist, verify_system_extension_bundle,
    };
    let (_tmp, root, config_dir, source) = setup();
    let tmp = root.parent().unwrap();
    let bundle = tmp.join(EXTENSION_BUNDLE_NAME);
    std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
    std::fs::create_dir_all(bundle.join("Contents/_CodeSignature")).unwrap();
    let exe = bundle.join("Contents/MacOS/singctl-netext");
    write_binary(&exe, b"v1-extension");
    std::fs::write(
        bundle.join("Contents/Info.plist"),
        netext_info_plist("1.18.0-dev.0", Some("TEAM123456")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        bundle.join("Contents/_CodeSignature/CodeResources"),
        b"synthetic-sig",
    )
    .unwrap();
    let info_v1 = verify_system_extension_bundle(&bundle).unwrap();

    let inst1 = Installer::new(&root, &config_dir, &source, TargetOs::MacOs, "1.18.0-dev.0")
        .with_system_extension_bundle(&bundle);
    inst1.install().unwrap();
    let installed_ext = root
        .join("Applications/Singctl.app/Contents/Library/SystemExtensions")
        .join(EXTENSION_BUNDLE_NAME);
    assert_eq!(
        std::fs::read(installed_ext.join("Contents/_CodeSignature/CodeResources")).unwrap(),
        b"synthetic-sig"
    );
    assert_eq!(
        verify_system_extension_bundle(&installed_ext)
            .unwrap()
            .digest,
        info_v1.digest
    );

    // v2 with different extension and binary; rollback restores v1 cleanly.
    let source2 = tmp.join("source-v2");
    write_binary(&source2, b"v2-binary");
    let bundle2 = tmp.join("bundle2");
    std::fs::create_dir_all(bundle2.join(EXTENSION_BUNDLE_NAME).join("Contents/MacOS")).unwrap();
    let exe2 = bundle2
        .join(EXTENSION_BUNDLE_NAME)
        .join("Contents/MacOS/singctl-netext");
    write_binary(&exe2, b"v2-extension");
    std::fs::write(
        bundle2
            .join(EXTENSION_BUNDLE_NAME)
            .join("Contents/Info.plist"),
        netext_info_plist("1.18.1", Some("TEAM123456")).unwrap(),
    )
    .unwrap();
    let inst2 = Installer::new(&root, &config_dir, &source2, TargetOs::MacOs, "1.18.1")
        .with_system_extension_bundle(bundle2.join(EXTENSION_BUNDLE_NAME));
    let tx = inst2.begin().unwrap();
    assert_eq!(
        std::fs::read(installed_ext.join("Contents/MacOS/singctl-netext")).unwrap(),
        b"v2-extension"
    );
    tx.rollback().unwrap();
    assert_eq!(
        std::fs::read(installed_ext.join("Contents/MacOS/singctl-netext")).unwrap(),
        b"v1-extension"
    );
    assert_eq!(
        verify_system_extension_bundle(&installed_ext)
            .unwrap()
            .digest,
        info_v1.digest
    );

    // Symlink inside extension source is rejected before any copy.
    let bad_bundle = tmp.join("bad").join(EXTENSION_BUNDLE_NAME);
    std::fs::create_dir_all(bad_bundle.join("Contents/MacOS")).unwrap();
    write_binary(&bad_bundle.join("Contents/MacOS/singctl-netext"), b"x");
    std::fs::write(
        bad_bundle.join("Contents/Info.plist"),
        netext_info_plist("1.18.0-dev.0", Some("TEAM123456")).unwrap(),
    )
    .unwrap();
    std::os::unix::fs::symlink("/etc/passwd", bad_bundle.join("Contents/link")).unwrap();
    let bad = Installer::new(&root, &config_dir, &source, TargetOs::MacOs, "1.18.0-dev.0")
        .with_system_extension_bundle(&bad_bundle);
    let err = bad.begin().unwrap_err();
    assert!(err.contains("symlink") || err.contains("regular"), "{err}");
    // Wrong bundle directory name rejected.
    let wrong_name = tmp.join("WrongName.systemextension");
    std::fs::create_dir_all(wrong_name.join("Contents/MacOS")).unwrap();
    let bad2 = Installer::new(&root, &config_dir, &source, TargetOs::MacOs, "1.18.0-dev.0")
        .with_system_extension_bundle(&wrong_name);
    assert!(bad2.begin().is_err());
    // Extension on Linux fails closed.
    let (_t2, lroot, lcfg, lsrc) = setup();
    let linst = Installer::new(&lroot, &lcfg, &lsrc, TargetOs::Linux, "1.18.0-dev.0")
        .with_system_extension_executable(&exe, Some("TEAM123456".to_string()));
    let err = linst.begin().unwrap_err();
    assert!(err.contains("only for macOS"), "{err}");
}

#[test]
fn preserving_user_edits_refuses_upgrade_and_install_over_foreign() {
    let (_tmp, root, config_dir, source) = setup();
    let inst1 = Installer::new(&root, &config_dir, &source, TargetOs::Linux, "1.18.0-dev.0");
    inst1.install().unwrap();
    let desktop = root.join(".local/share/applications/singctl.desktop");
    let original = std::fs::read_to_string(&desktop).unwrap();
    // User edits installed desktop entry (preserving marker).
    let edited = format!("{original}# user edit\n");
    std::fs::write(&desktop, &edited).unwrap();
    let source2 = root.parent().unwrap().join("source-next");
    write_binary(&source2, b"next-binary");
    let inst2 = Installer::new(&root, &config_dir, &source2, TargetOs::Linux, "1.18.1");
    let err = inst2.begin().unwrap_err();
    assert!(err.contains("modified since install"), "{err}");
    assert_eq!(std::fs::read_to_string(&desktop).unwrap(), edited);
    assert_eq!(
        std::fs::read(root.join(".local/bin/singctl")).unwrap(),
        std::fs::read(&source).unwrap()
    );
    assert!(
        std::fs::read_to_string(config_dir.join("install-state.json"))
            .unwrap()
            .contains("1.18.0-dev.0")
    );
    // Uninstall also refuses, leaving all files and state intact.
    let err = inst1.uninstall().unwrap_err();
    assert!(err.contains("modified since install"), "{err}");
    assert!(desktop.exists());
    assert!(config_dir.join("install-state.json").exists());
    // Restore edit; upgrade now succeeds and replaces managed content.
    std::fs::write(&desktop, original).unwrap();
    inst2.install().unwrap();
    assert_eq!(
        std::fs::read(root.join(".local/bin/singctl")).unwrap(),
        std::fs::read(&source2).unwrap()
    );
}

#[test]
fn symlinked_parent_directories_and_wrong_locations_fail_before_touching() {
    let tmp = support::TempDir::new("installer-symlink");
    let root = tmp.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let config = root.join(".config/singctl");
    std::fs::create_dir_all(&config).unwrap();
    let src = tmp.join("src");
    write_binary(&src, b"binary");
    let outside = tmp.join("outside");
    std::fs::create_dir_all(&outside).unwrap();

    // Symlinked install parent .local -> outside must be rejected before copy.
    std::os::unix::fs::symlink(&outside, root.join(".local")).unwrap();
    let inst = Installer::new(&root, &config, &src, TargetOs::Linux, "1.18.0-dev.0");
    let err = inst.begin().unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert!(outside.read_dir().unwrap().next().is_none());

    // Symlinked config_dir parent .config/singctl replacement rejected.
    let root2 = tmp.join("root2");
    std::fs::create_dir_all(&root2).unwrap();
    std::os::unix::fs::symlink(&outside, root2.join(".config")).unwrap();
    let cfg2 = root2.join(".config/singctl");
    let inst2 = Installer::new(&root2, &cfg2, &src, TargetOs::Linux, "1.18.0-dev.0");
    let err = inst2.begin().unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert!(outside.read_dir().unwrap().next().is_none());

    // Symlinked ancestor of target root rejected.
    let real_parent = tmp.join("real-parent");
    std::fs::create_dir_all(real_parent.join("root")).unwrap();
    let link_parent = tmp.join("link-parent");
    std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
    let inst3 = Installer::new(
        link_parent.join("root"),
        config,
        &src,
        TargetOs::Linux,
        "1.18.0-dev.0",
    );
    let err = inst3.begin().unwrap_err();
    assert!(err.contains("symlink"), "{err}");

    // After a real install, replacing .local/bin with a symlinked directory
    // makes uninstall refuse before touching outside targets.
    let good_root = tmp.join("good-root");
    std::fs::create_dir_all(&good_root).unwrap();
    let good_cfg = good_root.join(".config/singctl");
    std::fs::create_dir_all(&good_cfg).unwrap();
    let good = Installer::new(&good_root, &good_cfg, &src, TargetOs::Linux, "1.18.0-dev.0");
    good.install().unwrap();
    std::fs::remove_dir_all(good_root.join(".local")).unwrap();
    std::os::unix::fs::symlink(&outside, good_root.join(".local")).unwrap();
    let err = good.uninstall().unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert!(outside.read_dir().unwrap().next().is_none());
    assert!(good_cfg.join("install-state.json").exists());
}
