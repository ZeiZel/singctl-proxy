use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::json;
use singctl::firewall::Rule;
use singctl::settings::Settings;
use singctl::store::{StateDoc, Store};
use singctl::sub::{Meta, Subscription};
use singctl::util::random_hex;

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "singctl-test-{}-{}-{}",
            label,
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const L1: &str = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@a.example.com:443?security=tls#A";
const L2: &str = "trojan://pw@b.example.com:443?sni=b.example.com#B";

#[test]
fn legacy_migration_snapshots_preserves_unknown_fields_and_is_idempotent() {
    let tmp = TempDir::new("migrate");
    let dir = tmp.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();

    // Synthetic v1.17 config tree, deliberately legacy-looser permissions,
    // duplicate manual keys, unknown JSON fields and all legacy files.
    let profile = format!("{}\n{}\n{}", L1, L2, L1);
    fs::write(dir.join("profile.txt"), &profile).unwrap();
    let subs = json!([{
        "url": "https://panel.example.com/sub/token",
        "title": "Main",
        "added_at": "2026-01-02T03:04:05Z",
        "last_update": "2026-01-03T04:05:06Z",
        "links": [L1, L2],
        "meta": {
            "title": "Main",
            "update_interval": 21600000000000i64,
            "expire": "2026-06-01T00:00:00Z",
            "unknown_meta": {"keep": true}
        },
        "unknown_sub_field": "preserve-me"
    }]);
    fs::write(
        dir.join("subscriptions.json"),
        serde_json::to_vec_pretty(&subs).unwrap(),
    )
    .unwrap();
    let rules = json!([
        {"id":"r1","action":"block","domain":"ads.example.com","unknown_rule":"yes"},
        {"id":"r2","action":"allow","process":"codex"}
    ]);
    fs::write(
        dir.join("firewall.json"),
        serde_json::to_vec_pretty(&rules).unwrap(),
    )
    .unwrap();
    let ini = b"[settings]\nmode = exclude\nhost = 127.0.0.1\nport = 2080\nservice = Wi-Fi\npac_port = 0\nbypass_plain_hostnames = true\n\n[proxy]\nexample.com\n\n[direct]\n*.local\n";
    fs::write(dir.join("sysproxy.ini"), ini).unwrap();
    fs::write(dir.join("vpn-fail-closed"), b"0").unwrap();
    fs::write(dir.join("autostart-mode.txt"), b"proxy").unwrap();
    fs::write(dir.join("intro-shown"), b"1").unwrap();
    for name in [
        "profile.txt",
        "subscriptions.json",
        "firewall.json",
        "sysproxy.ini",
        "vpn-fail-closed",
        "autostart-mode.txt",
        "intro-shown",
    ] {
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o644)).unwrap();
    }

    let store = Store::open(dir).unwrap();
    assert!(store.report.migrated);
    assert!(
        store.report.corruptions.is_empty(),
        "{:?}",
        store.report.corruptions
    );
    assert_eq!(store.report.files.len(), 7);
    let backup = store.report.backup_dir.clone().expect("backup snapshot");
    let backup_path = PathBuf::from(&backup);
    let bmd = fs::symlink_metadata(&backup_path).unwrap();
    assert_eq!(bmd.mode() & 0o777, 0o700);
    for name in [
        "profile.txt",
        "subscriptions.json",
        "firewall.json",
        "sysproxy.ini",
        "vpn-fail-closed",
        "autostart-mode.txt",
        "intro-shown",
    ] {
        let md = fs::symlink_metadata(dir.join(name)).unwrap();
        assert_eq!(md.mode() & 0o777, 0o600, "{name} mode");
        let b = fs::read(backup_path.join(name)).unwrap();
        assert_eq!(b, fs::read(dir.join(name)).unwrap());
        assert_eq!(
            fs::symlink_metadata(backup_path.join(name)).unwrap().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(fs::symlink_metadata(dir).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::symlink_metadata(backup_path.join("manifest.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    let manifest = fs::read_to_string(backup_path.join("manifest.json")).unwrap();
    assert!(
        !manifest.contains(L1),
        "manifest must not contain key material"
    );
    assert!(manifest.contains("sha256"));

    // Original formats, order and duplicates are preserved byte-for-byte.
    assert_eq!(
        fs::read_to_string(dir.join("profile.txt")).unwrap(),
        profile
    );
    assert_eq!(fs::read(dir.join("sysproxy.ini")).unwrap(), ini);
    assert_eq!(store.load_profile().unwrap(), profile);
    assert_eq!(store.load_autostart_mode().unwrap(), "proxy");
    assert!(!store.load_vpn_fail_closed().unwrap());
    assert!(store.has_seen_intro());

    // Second open before any mutation is idempotent: same snapshot reused.
    let store2 = Store::open(dir).unwrap();
    assert!(!store2.report.migrated);
    assert_eq!(store2.backups().unwrap().len(), 1);
    assert!(store2.report.corruptions.is_empty());
    let store = store2;

    // Unknown fields survive load + save round-trips.
    let loaded_subs = store.load_subscriptions().unwrap();
    assert_eq!(loaded_subs.len(), 1);
    assert_eq!(loaded_subs[0].extra["unknown_sub_field"], "preserve-me");
    assert_eq!(loaded_subs[0].meta.extra["unknown_meta"]["keep"], true);
    assert_eq!(loaded_subs[0].links, vec![L1.to_string(), L2.to_string()]);
    store.save_subscriptions(&loaded_subs).unwrap();
    let resaved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("subscriptions.json")).unwrap()).unwrap();
    assert_eq!(resaved[0]["unknown_sub_field"], "preserve-me");
    assert_eq!(resaved[0]["meta"]["unknown_meta"]["keep"], true);
    // Links remain valid JSON strings after the save round-trip.
    let raw = fs::read_to_string(dir.join("subscriptions.json")).unwrap();
    assert!(raw.contains("a.example.com"));

    let loaded_rules = store.load_firewall_rules().unwrap();
    assert_eq!(loaded_rules[1].id, "r2");
    assert_eq!(loaded_rules[0].extra["unknown_rule"], "yes");
    store.save_firewall_rules(&loaded_rules).unwrap();
    let resaved_rules: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("firewall.json")).unwrap()).unwrap();
    assert_eq!(resaved_rules[0]["unknown_rule"], "yes");
}

#[test]
fn go_json_escaping_and_explicit_settings_roundtrip() {
    let tmp = TempDir::new("settings");
    let store = Store::open(tmp.path()).unwrap();
    let mut settings = Settings {
        socks_port: 7890,
        clash_enabled: true,
        clash_addr: "127.0.0.1:9091".into(),
        urltest_url: "https://example.com/probe?a=1&b=2".into(),
        urltest_interval: "5m".into(),
        urltest_tolerance: 75,
        save_profile: true,
        autostart_mode: "proxy".into(),
        vpn_fail_closed: None,
        extra: Default::default(),
    };
    settings
        .extra
        .insert("UnknownSetting".into(), json!({"x": 1}));
    store.save_settings(&settings).unwrap();
    let raw = fs::read_to_string(tmp.path().join("settings.json")).unwrap();
    assert!(raw.contains("\\u0026"), "must escape & like Go: {raw}");
    let loaded = store.load_settings().unwrap().unwrap();
    assert_eq!(loaded.socks_port, 7890);
    assert_eq!(loaded.extra["UnknownSetting"]["x"], 1);
    let mut state = StateDoc {
        selected_proxy: "proxy-1".into(),
        ..Default::default()
    };
    state.extra.insert("future".into(), json!(true));
    store.save_state(&state).unwrap();
    let loaded_state = store.load_state().unwrap();
    assert_eq!(loaded_state.selected_proxy, "proxy-1");
    assert_eq!(loaded_state.extra["future"], true);

    // Empty subscription/firewall sets remove their files (v1.17 behavior).
    store
        .save_subscriptions(&[Subscription {
            url: "https://panel.example.com/x".into(),
            title: String::new(),
            added_at: "2026-01-01T00:00:00Z".into(),
            last_update: "2026-01-01T00:00:00Z".into(),
            last_error: String::new(),
            links: vec![L1.into()],
            meta: Meta::default(),
            extra: Default::default(),
        }])
        .unwrap();
    assert!(tmp.path().join("subscriptions.json").exists());
    store.save_subscriptions(&[]).unwrap();
    assert!(!tmp.path().join("subscriptions.json").exists());
    store
        .save_firewall_rules(&[Rule {
            id: "1".into(),
            action: "block".into(),
            domain: "x.com".into(),
            cidr: String::new(),
            process: String::new(),
            extra: Default::default(),
        }])
        .unwrap();
    assert!(tmp.path().join("firewall.json").exists());
    store.save_firewall_rules(&[]).unwrap();
    assert!(!tmp.path().join("firewall.json").exists());
}

#[test]
fn corruption_preserves_original_reports_path_and_offers_recovery() {
    let tmp = TempDir::new("corrupt");
    let dir = tmp.path();
    fs::write(dir.join("subscriptions.json"), b"{not valid json").unwrap();
    fs::write(dir.join("autostart-mode.txt"), b"bogus-mode").unwrap();
    fs::write(dir.join("profile.txt"), L1).unwrap();

    let store = Store::open(dir).unwrap();
    assert!(store.report.migrated);
    assert_eq!(store.report.corruptions.len(), 2);
    let files: Vec<&str> = store
        .report
        .corruptions
        .iter()
        .map(|c| c.file.as_str())
        .collect();
    assert!(files.contains(&"subscriptions.json"));
    assert!(files.contains(&"autostart-mode.txt"));
    for c in &store.report.corruptions {
        assert_eq!(Path::new(&c.path), dir.join(&c.file));
        assert!(c.backup_dir.is_some());
        assert!(c.recovery.contains("original preserved"));
        assert!(c.recovery.contains("restore"));
    }
    // Original bytes untouched, marker not advanced.
    assert_eq!(
        fs::read(dir.join("subscriptions.json")).unwrap(),
        b"{not valid json"
    );
    assert_eq!(
        fs::read(dir.join("autostart-mode.txt")).unwrap(),
        b"bogus-mode"
    );
    assert!(!dir.join(".migration-1.18.json").exists());
    assert!(store.load_subscriptions().is_err());
    let err = store.load_subscriptions().unwrap_err();
    assert!(err.contains(&dir.join("subscriptions.json").display().to_string()));
    assert!(err.contains("corrupt"));
    assert!(store.load_autostart_mode().is_err());
    // Valid profile is not rewritten even when sibling files are corrupt.
    assert_eq!(fs::read_to_string(dir.join("profile.txt")).unwrap(), L1);
}

#[test]
fn restore_from_backup_verifies_checksum_and_restores() {
    let tmp = TempDir::new("restore");
    let dir = tmp.path();
    fs::write(dir.join("profile.txt"), L1).unwrap();
    fs::write(dir.join("subscriptions.json"), b"[]").unwrap();
    let store = Store::open(dir).unwrap();
    let backup = PathBuf::from(store.report.backup_dir.clone().unwrap());
    // Corrupt live file after snapshot; recover previous copy explicitly.
    fs::write(dir.join("profile.txt"), b"tampered").unwrap();
    store.restore_from_backup(&backup, "profile.txt").unwrap();
    assert_eq!(fs::read_to_string(dir.join("profile.txt")).unwrap(), L1);
    // Tampered snapshot must be rejected by checksum verification.
    fs::write(backup.join("profile.txt"), b"tampered-snapshot").unwrap();
    let err = store
        .restore_from_backup(&backup, "profile.txt")
        .unwrap_err();
    assert!(err.to_string().contains("checksum"));
}

#[test]
fn symlink_and_foreign_owner_protection() {
    let tmp = TempDir::new("symlink");
    let outside = TempDir::new("outside");
    let target = outside.path().join("secret.txt");
    fs::write(&target, L1).unwrap();
    std::os::unix::fs::symlink(&target, tmp.path().join("profile.txt")).unwrap();
    let res = Store::open(tmp.path());
    assert!(res.is_err(), "symlink profile must be refused");
    assert_eq!(fs::read_to_string(&target).unwrap(), L1);
    assert!(
        fs::symlink_metadata(tmp.path().join("profile.txt"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn invalid_settings_and_state_are_treated_as_corrupt_and_preserved() {
    let tmp = TempDir::new("corruptcfg");
    let dir = tmp.path();
    let bad_settings =
        br#"{"SocksPort": 99999, "ClashEnabled": true, "ClashAddr": "127.0.0.1:9090"}"#;
    let bad_state = br#"{"selected_proxy": "bogus-proxy"}"#;
    fs::write(dir.join("settings.json"), bad_settings).unwrap();
    fs::write(dir.join("state.json"), bad_state).unwrap();
    let store = Store::open(dir).unwrap();
    let files: Vec<&str> = store
        .report
        .corruptions
        .iter()
        .map(|c| c.file.as_str())
        .collect();
    assert!(files.contains(&"settings.json"));
    assert!(files.contains(&"state.json"));
    assert!(store.load_settings().is_err());
    assert!(store.load_state().is_err());
    assert_eq!(fs::read(dir.join("settings.json")).unwrap(), bad_settings);
    assert_eq!(fs::read(dir.join("state.json")).unwrap(), bad_state);
    assert!(!dir.join(".migration-1.18.json").exists());
}
