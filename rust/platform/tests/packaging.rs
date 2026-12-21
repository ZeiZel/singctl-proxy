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
    // Reinstall then clean uninstall preserves profile.
    run_script(
        "install-macos.sh",
        &[
            "--root",
            root_m.to_str().unwrap(),
            "--source",
            src.to_str().unwrap(),
        ],
    );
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
    assert!(err.contains("refusing symlinked root"), "{err}");
}
