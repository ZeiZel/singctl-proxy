mod support;

use singctl_platform::neetext::{
    EXTENSION_BUNDLE_NAME, EXTENSION_ID, EXTENSION_PROVIDER_PRINCIPAL, ExtensionConfig,
    bundle_content_digest, netext_entitlements_plist, netext_info_plist,
    verify_system_extension_bundle,
};
use std::os::unix::fs::PermissionsExt;

fn make_bundle(root: &std::path::Path, version: &str, team: Option<&str>) -> std::path::PathBuf {
    let bundle = root.join(EXTENSION_BUNDLE_NAME);
    std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
    std::fs::write(
        bundle.join("Contents/MacOS/singctl-netext"),
        b"synthetic-extension",
    )
    .unwrap();
    std::fs::set_permissions(
        bundle.join("Contents/MacOS/singctl-netext"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(
        bundle.join("Contents/Info.plist"),
        netext_info_plist(version, team).unwrap(),
    )
    .unwrap();
    bundle
}

#[test]
fn netext_info_plist_follows_legacy_contract_and_validates() {
    let plist = netext_info_plist("1.18.0-dev.0", Some("TEAM123456")).unwrap();
    let value = plist::Value::from_reader(std::io::Cursor::new(plist.as_bytes())).unwrap();
    let dict = value.as_dictionary().unwrap();
    assert_eq!(
        dict.get("CFBundleIdentifier").unwrap().as_string(),
        Some(EXTENSION_ID)
    );
    assert_eq!(
        dict.get("CFBundlePackageType").unwrap().as_string(),
        Some("SYSX")
    );
    assert_eq!(
        dict.get("CFBundleExecutable").unwrap().as_string(),
        Some("singctl-netext")
    );
    let ne = dict
        .get("NetworkExtension")
        .unwrap()
        .as_dictionary()
        .unwrap();
    assert_eq!(
        ne.get("NEMachServiceName").unwrap().as_string(),
        Some("TEAM123456.com.singctl.proxy.netext")
    );
    let classes = ne
        .get("NEProviderClasses")
        .unwrap()
        .as_dictionary()
        .unwrap();
    assert_eq!(
        classes
            .get("com.apple.networkextension.app-proxy")
            .unwrap()
            .as_string(),
        Some(EXTENSION_PROVIDER_PRINCIPAL)
    );
    assert!(
        netext_info_plist("1.18.0-dev.0", None)
            .unwrap()
            .contains("<string>com.singctl.proxy.netext</string>")
    );
    assert!(netext_info_plist("bad version", None).is_err());
    assert!(netext_info_plist("bad<version", None).is_err());
    assert!(netext_info_plist("1.0.0", Some("bad team")).is_err());
    assert!(netext_info_plist("1.0.0", Some("TEAM-123")).is_err());
    let ent = netext_entitlements_plist();
    let ev = plist::Value::from_reader(std::io::Cursor::new(ent.as_bytes())).unwrap();
    let ed = ev.as_dictionary().unwrap();
    let groups = ed
        .get("com.apple.security.application-groups")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(groups[0].as_string(), Some("group.com.singctl.proxy"));
    let ne = ed
        .get("com.apple.developer.networking.networkextension")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        ne[0].as_string(),
        Some("app-proxy-provider-systemextension")
    );
}

#[test]
fn extension_bundle_verification_and_digest_synthetic() {
    let tmp = support::TempDir::new("netext-bundle");
    let bundle = make_bundle(tmp.path(), "1.18.0-dev.0", Some("TEAM123456"));
    let info = verify_system_extension_bundle(&bundle).unwrap();
    assert_eq!(info.identifier, EXTENSION_ID);
    assert_eq!(info.short_version, "1.18.0-dev.0");
    assert_eq!(info.bundle_version, "1.18.0-dev.0");
    assert_eq!(info.executable, "singctl-netext");
    assert_eq!(info.principal_class, EXTENSION_PROVIDER_PRINCIPAL);
    assert_eq!(
        info.mach_service_name,
        "TEAM123456.com.singctl.proxy.netext"
    );
    let digest1 = bundle_content_digest(&bundle).unwrap();
    assert_eq!(digest1, info.digest);
    // Any byte change changes the digest.
    std::fs::write(bundle.join("Contents/Resources.txt"), b"extra").unwrap();
    let digest2 = bundle_content_digest(&bundle).unwrap();
    assert_ne!(digest1, digest2);
    std::fs::remove_file(bundle.join("Contents/Resources.txt")).unwrap();
    assert_eq!(bundle_content_digest(&bundle).unwrap(), digest1);

    // Symlink inside bundle rejected.
    std::os::unix::fs::symlink("/etc/passwd", bundle.join("Contents/bad")).unwrap();
    assert!(verify_system_extension_bundle(&bundle).is_err());
    std::fs::remove_file(bundle.join("Contents/bad")).unwrap();

    // Wrong provider principal rejected.
    let wrong = netext_info_plist("1.18.0-dev.0", Some("TEAM123456"))
        .unwrap()
        .replace(EXTENSION_PROVIDER_PRINCIPAL, "LegacyPrincipal");
    std::fs::write(bundle.join("Contents/Info.plist"), wrong).unwrap();
    let err = verify_system_extension_bundle(&bundle).unwrap_err();
    assert!(err.contains("provider class"), "{err}");

    // Non-executable extension binary rejected.
    let bundle2 = make_bundle(&tmp.join("other"), "1.18.0-dev.0", None);
    std::fs::set_permissions(
        bundle2.join("Contents/MacOS/singctl-netext"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let err = verify_system_extension_bundle(&bundle2).unwrap_err();
    assert!(err.contains("not executable"), "{err}");

    // Wrong directory name rejected.
    let wrong_name = tmp.join("Wrong.systemextension");
    std::fs::create_dir_all(wrong_name.join("Contents/MacOS")).unwrap();
    let err = verify_system_extension_bundle(&wrong_name).unwrap_err();
    assert!(err.contains("must be named"), "{err}");

    // Symlinked bundle root rejected.
    let link_bundle = tmp.join("link");
    std::os::unix::fs::symlink(&bundle, &link_bundle).unwrap();
    assert!(verify_system_extension_bundle(&link_bundle).is_err());
}

#[test]
fn extension_config_validation_rejects_bad_targets_and_endpoint() {
    let good = ExtensionConfig {
        targets: vec!["com.example.Editor".into()],
        socks_host: "127.0.0.1".into(),
        socks_port: 1080,
    }
    .validate()
    .unwrap();
    assert_eq!(good.socks_port, 1080);
    for bad in [
        ExtensionConfig {
            targets: vec!["".into()],
            socks_host: "127.0.0.1".into(),
            socks_port: 1080,
        },
        ExtensionConfig {
            targets: vec!["com.example App".into()],
            socks_host: "127.0.0.1".into(),
            socks_port: 1080,
        },
        ExtensionConfig {
            targets: vec!["com.example/../x".into()],
            socks_host: "127.0.0.1".into(),
            socks_port: 1080,
        },
        ExtensionConfig {
            targets: vec!["com.example.App".into()],
            socks_host: " ".into(),
            socks_port: 1080,
        },
        ExtensionConfig {
            targets: vec!["com.example.App".into()],
            socks_host: "127.0.0.1".into(),
            socks_port: 0,
        },
    ] {
        assert!(bad.validate().is_err());
    }
}

#[test]
fn activation_status_is_explicit_and_does_not_claim_approval() {
    // Never submit a live activation request in tests; only inspect initial
    // safe status (unless another test in this binary requested activation,
    // which none does). It must not report activated.
    let status = singctl_platform::macos_native::activation_status();
    assert_eq!(status.extension_id, EXTENSION_ID);
    assert_ne!(status.phase, "activated");
    assert!(!status.label.is_empty());
}
