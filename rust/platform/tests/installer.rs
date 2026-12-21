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

    // Foreign existing CLI file gets backed up/replaced by install; rollback
    // restores the foreign file byte-for-byte.
    let foreign_root = tmp.join("foreign-root");
    std::fs::create_dir_all(foreign_root.join(".local/bin")).unwrap();
    std::fs::write(foreign_root.join(".local/bin/singctl"), b"foreign-old").unwrap();
    let inst = Installer::new(&foreign_root, &config, &src, TargetOs::Linux, "1.0.0");
    let tx = inst.begin().unwrap();
    assert_ne!(
        std::fs::read(foreign_root.join(".local/bin/singctl")).unwrap(),
        b"foreign-old"
    );
    tx.rollback().unwrap();
    assert_eq!(
        std::fs::read(foreign_root.join(".local/bin/singctl")).unwrap(),
        b"foreign-old"
    );

    // Helper content builders are deterministic.
    let plist = mac_info_plist("1.18.0-dev.0").unwrap();
    assert!(plist.contains("<string>1.18.0-dev.0</string>"));
    let desktop = linux_desktop_entry(Path::new("/home/u/.local/bin/singctl")).unwrap();
    assert!(desktop.contains("Exec=/home/u/.local/bin/singctl gui"));
    let quoted = linux_desktop_entry(Path::new("/home/u/my apps/singctl")).unwrap();
    assert!(quoted.contains("Exec=\"/home/u/my apps/singctl\" gui"));
}
