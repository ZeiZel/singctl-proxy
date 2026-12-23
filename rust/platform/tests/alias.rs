mod support;

use singctl_platform::files::{
    atomic_write, ensure_private_dir, read_limited, reject_symlink_ancestors,
};
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
fn canonical_temp_alias(prefix: &str) -> Option<(support::TempDir, PathBuf)> {
    let tmp = support::TempDir::new(prefix);
    let canon = tmp.path().to_path_buf();
    let rest = canon.strip_prefix("/private/var").ok()?;
    Some((tmp, Path::new("/var").join(rest)))
}

#[test]
fn non_alias_symlink_components_stay_rejected() {
    let tmp = support::TempDir::new("alias-reject");
    let target = tmp.join("real-dir");
    std::fs::create_dir_all(&target).unwrap();
    let link = tmp.join("var");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let err = reject_symlink_ancestors(&link).unwrap_err();
    assert!(err.contains("symlinked path component"), "{err}");
    let nested = link.join("child");
    let err = reject_symlink_ancestors(&nested).unwrap_err();
    assert!(err.contains("symlinked path component"), "{err}");
    let link_tmp = tmp.join("tmp");
    std::os::unix::fs::symlink(&target, &link_tmp).unwrap();
    assert!(reject_symlink_ancestors(&link_tmp).is_err());
    // A file symlink itself is still rejected by leaf checks/atomic_write.
    let file_link = tmp.join("file-link");
    std::fs::write(tmp.join("file"), b"x").unwrap();
    std::os::unix::fs::symlink(tmp.join("file"), &file_link).unwrap();
    assert!(atomic_write(&file_link, b"y", 0o600).is_err());
    assert!(read_limited(&file_link, 100).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_verified_var_and_tmp_aliases_are_allowed() {
    // Read-only checks for the real Apple root aliases.
    reject_symlink_ancestors(Path::new("/var")).unwrap();
    reject_symlink_ancestors(Path::new("/tmp")).unwrap();
    reject_symlink_ancestors(Path::new("/tmp/singctl-r7-nonexistent-probe")).unwrap();

    // TempDir lives under /private/var/folders; its /var/folders/... alias
    // must pass all state-file operations used by Platform/installer.
    let Some((tmp, alias_root)) = canonical_temp_alias("alias-var") else {
        // Host temp dir not under /private/var (unusual): still covered by
        // read-only /var and /tmp checks above.
        return;
    };
    let canon_root = tmp.path().to_path_buf();
    let alias_cfg = alias_root.join("config-state");
    ensure_private_dir(&alias_cfg).unwrap();
    atomic_write(&alias_cfg.join("state.json"), b"{\"ok\":true}", 0o600).unwrap();
    assert_eq!(
        read_limited(&canon_root.join("config-state/state.json"), 100)
            .unwrap()
            .unwrap(),
        b"{\"ok\":true}"
    );
    assert!(alias_cfg.join("state.json").exists());
    // Global Platform state honors SINGCTL_CONFIG_DIR under /var/folders alias.
    let ini = singctl_platform::handle("SYSPROXY-CONFIG", "", &alias_cfg).unwrap();
    assert!(ini.starts_with("[settings]\nmode = off\n"));
    assert_eq!(
        singctl_platform::handle("APP-LIST-PROXIED", "", &alias_cfg).unwrap(),
        "[]"
    );

    // Installer with /var/folders alias root/config works only for the
    // verified alias and still canonicalizes to /private/var internally.
    let src = tmp.join("source-bin");
    std::fs::write(&src, b"alias-binary").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
    let inst = singctl_platform::installer::Installer::new(
        &alias_root,
        alias_root.join("config-state"),
        &src,
        singctl_platform::netstate::TargetOs::Linux,
        "1.18.0-dev.0",
    );
    inst.install().unwrap();
    assert_eq!(
        std::fs::read(canon_root.join(".local/bin/singctl")).unwrap(),
        b"alias-binary"
    );
    inst.uninstall().unwrap();
    assert!(!canon_root.join(".local/bin/singctl").exists());

    // A verified alias name created under a temp parent is still rejected
    // (only root-level /var and /tmp are special).
    let local_var = tmp.join("var");
    std::fs::create_dir_all(tmp.join("some-target")).unwrap();
    std::os::unix::fs::symlink(tmp.join("some-target"), &local_var).unwrap();
    assert!(reject_symlink_ancestors(&local_var.join("config")).is_err());
}
