mod support;

use std::path::Path;
use std::process::Command;

fn run_script(script: &str, args: &[&str]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packaging")
        .join(script);
    let out = Command::new("bash")
        .arg(&path)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", path.display()));
    assert!(
        out.status.success(),
        "{} failed: stdout={} stderr={}",
        script,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_script_fail(script: &str, args: &[&str]) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packaging")
        .join(script);
    let out = Command::new("bash").arg(&path).args(args).output().unwrap();
    assert!(!out.status.success(), "{script} unexpectedly succeeded");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn source_bin(tmp: &support::TempDir) -> std::path::PathBuf {
    let src = tmp.join("source-singctl");
    std::fs::write(&src, b"#!/bin/sh\necho synthetic-packaging\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
    src
}

#[test]
fn packaging_templates_match_generated_layout_contract() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging");
    let plist = std::fs::read_to_string(dir.join("macos/Info.plist.template")).unwrap();
    assert!(plist.contains("<string>__VERSION__</string>"));
    assert!(plist.contains("com.singctl.proxy"));
    assert!(plist.contains("SingctlManaged"));
    let plist2 =
        std::fs::read_to_string(dir.join("macos/com.singctl.proxy.plist.template")).unwrap();
    assert!(plist2.contains("<!-- singctl user agent (managed); do not edit -->"));
    assert!(plist2.contains("<string>--daemon</string>"));
    assert!(plist2.contains("__CONFIG_DIR__"));
    let unit =
        std::fs::read_to_string(dir.join("linux/com.singctl.proxy.service.template")).unwrap();
    assert!(unit.contains("# singctl user unit (managed); do not edit"));
    assert!(unit.contains("ExecStart=__BIN__ --daemon"));
    assert!(unit.contains("SINGCTL_CONFIG_DIR=__CONFIG_DIR__"));
    let desktop = std::fs::read_to_string(dir.join("linux/singctl.desktop.template")).unwrap();
    assert!(desktop.contains("Exec=__BIN__ gui"));
    assert!(desktop.contains("X-Singctl-Managed=true"));
    let rules = std::fs::read_to_string(dir.join("singctl-proxy-rules.example.ini")).unwrap();
    let cfg = singctl_platform::sysproxy::parse_ini(rules.as_bytes()).unwrap();
    assert_eq!(cfg.mode, singctl_platform::sysproxy::Mode::Off);
}

#[test]
fn shell_packaging_scripts_install_uninstall_in_temp_root_only() {
    let tmp = support::TempDir::new("shell-packaging");
    let src = source_bin(&tmp);

    // macOS layout
    let root_m = tmp.join("root-macos");
    let cfg_m = root_m.join(".config/singctl");
    std::fs::create_dir_all(&cfg_m).unwrap();
    std::fs::write(cfg_m.join("profile.txt"), "synthetic-profile").unwrap();
    run_script(
        "install-macos.sh",
        &[
            "--root",
            root_m.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
            "--version",
            "1.18.0-dev.0",
        ],
    );
    let canon_m = std::fs::canonicalize(&root_m).unwrap();
    let app_exe = root_m.join("Applications/Singctl.app/Contents/MacOS/singctl");
    let link = root_m.join(".local/bin/singctl");
    assert_eq!(
        std::fs::read(&app_exe).unwrap(),
        std::fs::read(&src).unwrap()
    );
    assert!(std::fs::symlink_metadata(&app_exe).unwrap().is_file());
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        canon_m.join("Applications/Singctl.app/Contents/MacOS/singctl")
    );
    assert!(
        std::fs::read_to_string(root_m.join("Applications/Singctl.app/Contents/Info.plist"))
            .unwrap()
            .contains("1.18.0-dev.0")
    );
    // Modify installed file: script uninstall must refuse and keep files.
    let manifest = cfg_m.join("install-shell-manifest.tsv");
    assert!(manifest.exists());
    std::fs::write(&app_exe, b"tampered").unwrap();
    let err = run_script_fail(
        "install-macos.sh",
        &["--root", root_m.to_str().unwrap(), "--uninstall"],
    );
    assert!(err.contains("was modified"), "{err}");
    assert!(app_exe.exists() && link.exists() && manifest.exists());
    // Reinstall over modified managed content also refuses preserving edit.
    let err = run_script_fail(
        "install-macos.sh",
        &[
            "--root",
            root_m.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
        ],
    );
    assert!(err.contains("modified since install"), "{err}");
    assert_eq!(std::fs::read(&app_exe).unwrap(), b"tampered");
    // Restore exact installed bytes; clean uninstall preserves user profile.
    std::fs::write(&app_exe, std::fs::read(&src).unwrap()).unwrap();
    run_script(
        "install-macos.sh",
        &["--root", root_m.to_str().unwrap(), "--uninstall"],
    );
    assert!(!root_m.join("Applications/Singctl.app").exists());
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(!manifest.exists());
    assert_eq!(
        std::fs::read_to_string(cfg_m.join("profile.txt")).unwrap(),
        "synthetic-profile"
    );

    // Linux layout
    let root_l = tmp.join("root-linux");
    let cfg_l = root_l.join(".config/singctl");
    std::fs::create_dir_all(&cfg_l).unwrap();
    std::fs::write(cfg_l.join("profile.txt"), "lin-profile").unwrap();
    run_script(
        "install-linux.sh",
        &[
            "--root",
            root_l.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
        ],
    );
    let canon_l = std::fs::canonicalize(&root_l).unwrap();
    let bin = root_l.join(".local/bin/singctl");
    let canon_bin = canon_l.join(".local/bin/singctl");
    let desktop = root_l.join(".local/share/applications/singctl.desktop");
    let unit = root_l.join(".config/systemd/user/com.singctl.proxy.service");
    assert_eq!(std::fs::read(&bin).unwrap(), std::fs::read(&src).unwrap());
    let desktop_text = std::fs::read_to_string(&desktop).unwrap();
    assert!(desktop_text.contains(&format!("Exec={} gui", canon_bin.display())));
    let unit_text = std::fs::read_to_string(&unit).unwrap();
    assert!(unit_text.contains(&format!("ExecStart={} --daemon", canon_bin.display())));
    assert!(!unit_text.contains("--vpn"));
    // Reinstall over existing files works; uninstall removes all three.
    run_script(
        "install-linux.sh",
        &[
            "--root",
            root_l.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
        ],
    );
    run_script(
        "install-linux.sh",
        &["--root", root_l.to_str().unwrap(), "--uninstall"],
    );
    assert!(!bin.exists() && !desktop.exists() && !unit.exists());
    assert_eq!(
        std::fs::read_to_string(cfg_l.join("profile.txt")).unwrap(),
        "lin-profile"
    );
    // Uninstall with no manifest fails closed.
    let err = run_script_fail(
        "install-linux.sh",
        &["--root", root_l.to_str().unwrap(), "--uninstall"],
    );
    assert!(err.contains("no shell install manifest"), "{err}");
    // Symlinked root is rejected.
    let real = tmp.join("real-root");
    std::fs::create_dir_all(&real).unwrap();
    let link_root = tmp.join("symlink-root");
    std::os::unix::fs::symlink(&real, &link_root).unwrap();
    let err = run_script_fail(
        "install-linux.sh",
        &[
            "--root",
            link_root.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
        ],
    );
    assert!(err.contains("symlinked path component"), "{err}");
}

#[test]
fn shell_packaging_scripts_reject_symlinked_parents_and_verify_extension_bundle() {
    let tmp = support::TempDir::new("shell-pkg-safe");
    let src = source_bin(&tmp);
    // Syntax check both scripts.
    for s in ["install-macos.sh", "install-linux.sh"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("packaging")
            .join(s);
        let out = Command::new("bash").arg("-n").arg(&path).output().unwrap();
        assert!(
            out.status.success(),
            "bash -n {s} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Symlinked .local parent refused before any copy and outside stays empty.
    let root = tmp.join("root-sym");
    std::fs::create_dir_all(&root).unwrap();
    let outside = tmp.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".local")).unwrap();
    let err = run_script_fail(
        "install-linux.sh",
        &[
            "--root",
            root.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
        ],
    );
    assert!(err.contains("symlink"), "{err}");
    assert!(outside.read_dir().unwrap().next().is_none());

    // Optional prebuilt system extension bundle is staged and checksummed.
    let root_m = tmp.join("root-ext");
    std::fs::create_dir_all(&root_m).unwrap();
    let cfg_m = root_m.join(".config/singctl");
    std::fs::create_dir_all(&cfg_m).unwrap();
    std::fs::write(cfg_m.join("profile.txt"), "ext-profile").unwrap();
    let bundle = tmp.join("com.singctl.proxy.netext.systemextension");
    std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
    let ext_exe = bundle.join("Contents/MacOS/singctl-netext");
    std::fs::write(&ext_exe, b"synthetic-ext-bundled").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&ext_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        bundle.join("Contents/Info.plist"),
        singctl_platform::neetext::netext_info_plist("1.18.0-dev.0", Some("TEAM123456")).unwrap(),
    )
    .unwrap();
    run_script(
        "install-macos.sh",
        &[
            "--root",
            root_m.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
            "--extension-bundle",
            bundle.to_str().unwrap(),
        ],
    );
    let installed_ext = root_m
        .join("Applications/Singctl.app/Contents/Library/SystemExtensions")
        .join("com.singctl.proxy.netext.systemextension");
    singctl_platform::neetext::verify_system_extension_bundle(&installed_ext).unwrap();
    assert_eq!(
        std::fs::read(installed_ext.join("Contents/MacOS/singctl-netext")).unwrap(),
        b"synthetic-ext-bundled"
    );
    let manifest = std::fs::read_to_string(cfg_m.join("install-shell-manifest.tsv")).unwrap();
    assert!(manifest.contains("extfile\t"), "{manifest}");

    // Tampering with an embedded extension file blocks uninstall/upgrade.
    std::fs::write(
        installed_ext.join("Contents/MacOS/singctl-netext"),
        b"tampered",
    )
    .unwrap();
    let err = run_script_fail(
        "install-macos.sh",
        &["--root", root_m.to_str().unwrap(), "--uninstall"],
    );
    assert!(err.contains("modified since install"), "{err}");
    assert!(installed_ext.exists());
    std::fs::write(
        installed_ext.join("Contents/MacOS/singctl-netext"),
        b"synthetic-ext-bundled",
    )
    .unwrap();
    run_script(
        "install-macos.sh",
        &["--root", root_m.to_str().unwrap(), "--uninstall"],
    );
    assert!(!root_m.join("Applications/Singctl.app").exists());
    assert_eq!(
        std::fs::read_to_string(cfg_m.join("profile.txt")).unwrap(),
        "ext-profile"
    );

    // Invalid extension bundle (wrong principal) rejected before install.
    let bad_bundle = tmp
        .join("bad")
        .join("com.singctl.proxy.netext.systemextension");
    std::fs::create_dir_all(bad_bundle.join("Contents/MacOS")).unwrap();
    let bad_exe = bad_bundle.join("Contents/MacOS/singctl-netext");
    std::fs::write(&bad_exe, b"x").unwrap();
    std::fs::set_permissions(&bad_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        bad_bundle.join("Contents/Info.plist"),
        singctl_platform::neetext::netext_info_plist("1.18.0-dev.0", None)
            .unwrap()
            .replace("SingctlTransparentProxyProvider", "WrongPrincipal"),
    )
    .unwrap();
    let root2 = tmp.join("root2");
    std::fs::create_dir_all(&root2).unwrap();
    let err = run_script_fail(
        "install-macos.sh",
        &[
            "--root",
            root2.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
            "--extension-bundle",
            bad_bundle.to_str().unwrap(),
        ],
    );
    assert!(err.contains("principal"), "{err}");
}

#[test]
fn packaging_templates_validate_with_startup_verifiers_when_substituted() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging");
    let bin = Path::new("/home/test user/.local/bin/singctl");
    let config = Path::new("/home/test user/.config/singctl");
    let mac_t =
        std::fs::read_to_string(dir.join("macos/com.singctl.proxy.plist.template")).unwrap();
    let mac = mac_t
        .replace("__BIN__", &bin.to_string_lossy())
        .replace("__CONFIG_DIR__", &config.to_string_lossy())
        .replace("__LOG__", "/home/test user/.config/singctl/daemon.log");
    singctl_platform::startup::verify_mac_launch_agent_content(&mac, bin, config).unwrap();
    let linux_t =
        std::fs::read_to_string(dir.join("linux/com.singctl.proxy.service.template")).unwrap();
    let linux = linux_t
        .replace("__BIN__", &format!("\"{}\"", bin.display()))
        .replace("__CONFIG_DIR__", &format!("\"{}\"", config.display()));
    singctl_platform::startup::verify_linux_unit_content(&linux, bin, config).unwrap();
    let desktop_t = std::fs::read_to_string(dir.join("linux/singctl.desktop.template")).unwrap();
    let desktop = desktop_t.replace("__BIN__", &format!("\"{}\"", bin.display()));
    singctl_platform::installer::verify_linux_desktop_content(&desktop, bin).unwrap();
    let info_t = std::fs::read_to_string(dir.join("macos/Info.plist.template")).unwrap();
    let info = info_t.replace("__VERSION__", "1.18.0-dev.0");
    let value = plist::Value::from_reader(std::io::Cursor::new(info.as_bytes())).unwrap();
    let d = value.as_dictionary().unwrap();
    assert_eq!(
        d.get("CFBundleIdentifier").unwrap().as_string(),
        Some("com.singctl.proxy")
    );
    assert!(
        d.get("NSSystemExtensionUsageDescription")
            .and_then(|v| v.as_string())
            .is_some()
    );
    assert_eq!(
        d.get("SingctlManaged").and_then(|v| v.as_boolean()),
        Some(true)
    );
}

#[test]
fn stage_netext_bundle_script_builds_verifiable_unsigned_bundle() {
    let tmp = support::TempDir::new("stage-netext");
    let bin = tmp.join("singctl-netext");
    std::fs::write(&bin, b"synthetic-netext-target").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dest = tmp.join("out");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/macos/stage-netext-bundle.sh");
    let out = Command::new("bash")
        .arg(&script)
        .args([
            "--binary",
            bin.to_str().unwrap(),
            "--dest",
            dest.to_str().unwrap(),
            "--version",
            "1.18.0-dev.0",
            "--team-id",
            "TEAM123456",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stage script failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bundle = dest.join("com.singctl.proxy.netext.systemextension");
    let info = singctl_platform::neetext::verify_system_extension_bundle(&bundle).unwrap();
    assert_eq!(info.short_version, "1.18.0-dev.0");
    assert_eq!(
        info.mach_service_name,
        "TEAM123456.com.singctl.proxy.netext"
    );
    assert_eq!(
        std::fs::read(bundle.join("Contents/MacOS/singctl-netext")).unwrap(),
        b"synthetic-netext-target"
    );
    assert!(dest.join("ProxyExtension.entitlements").exists());
    // Wrong version/team rejected.
    let out = Command::new("bash")
        .arg(&script)
        .args([
            "--binary",
            bin.to_str().unwrap(),
            "--dest",
            dest.to_str().unwrap(),
            "--version",
            "1.0.0",
            "--team-id",
            "bad team",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn shell_scripts_allow_only_verified_macos_root_aliases() {
    let lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/lib.sh");
    // Read-only alias checks (no filesystem writes outside temp fixtures).
    let script = format!(
        "set -euo pipefail; . '{}'; reject_symlink_components /tmp; reject_symlink_components /var",
        lib.display()
    );
    let out = Command::new("bash")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    if cfg!(target_os = "macos") {
        assert!(
            out.status.success(),
            "macOS root aliases must be allowed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Nested alias-named symlink under a temp fixture still rejected.
        let tmp = support::TempDir::new("shell-alias");
        let target = tmp.join("real");
        std::fs::create_dir_all(&target).unwrap();
        let fake_var = tmp.join("var");
        std::os::unix::fs::symlink(&target, &fake_var).unwrap();
        let script = format!(
            "set -euo pipefail; . '{}'; reject_symlink_components '{}'",
            lib.display(),
            fake_var.display()
        );
        let out = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("refusing symlinked path component"));

        // /var/folders/... alias temp fixture works with the shell installer.
        let canon = std::fs::canonicalize(tmp.path()).unwrap();
        if let Some(rest) = canon.to_str().and_then(|s| s.strip_prefix("/private/var")) {
            let alias_root = Path::new("/var").join(rest.trim_start_matches('/'));
            let src = support::TempDir::new("shell-alias-src");
            let src_bin = src.join("singctl");
            std::fs::write(&src_bin, b"alias-shell-binary").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            // /var alias path must be accepted; install root is the fixture.
            run_script(
                "install-linux.sh",
                &[
                    "--root",
                    alias_root.to_str().unwrap(),
                    "--source",
                    src_bin.to_str().unwrap(),
                ],
            );
            assert_eq!(
                std::fs::read(canon.join(".local/bin/singctl")).unwrap(),
                b"alias-shell-binary"
            );
            run_script(
                "install-linux.sh",
                &["--root", alias_root.to_str().unwrap(), "--uninstall"],
            );
            assert!(!canon.join(".local/bin/singctl").exists());
        }
        // A symlinked /var/folders parent created in temp is still rejected.
        let tmp2 = support::TempDir::new("shell-alias2");
        let real_target = tmp2.join("real");
        std::fs::create_dir_all(&real_target).unwrap();
        let link_parent = tmp2.join("link-parent");
        std::os::unix::fs::symlink(&real_target, &link_parent).unwrap();
        let script = format!(
            "set -euo pipefail; . '{}'; reject_symlink_components '{}'",
            lib.display(),
            link_parent.join("root").display()
        );
        let out = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert!(!out.status.success());
    } else {
        // Non-macOS must not special-case those names.
        let tmp = support::TempDir::new("shell-alias-nonmac");
        let target = tmp.join("real");
        std::fs::create_dir_all(&target).unwrap();
        let fake_tmp = tmp.join("tmp");
        std::os::unix::fs::symlink(&target, &fake_tmp).unwrap();
        let script = format!(
            "set -euo pipefail; . '{}'; reject_symlink_components '{}'",
            lib.display(),
            fake_tmp.display()
        );
        let out = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert!(!out.status.success());
    }
}
