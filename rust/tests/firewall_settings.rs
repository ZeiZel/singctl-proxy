use std::net::IpAddr;
use std::time::Duration;

use singctl::firewall::{Decision, Rule, domain_matches, evaluate};
use singctl::settings::{Settings, parse_go_duration, validate_host_port};

fn rule(id: &str, action: &str, domain: &str, cidr: &str, process: &str) -> Rule {
    Rule {
        id: id.into(),
        action: action.into(),
        domain: domain.into(),
        cidr: cidr.into(),
        process: process.into(),
        extra: Default::default(),
    }
}

#[test]
fn firewall_validation_and_matching() {
    assert!(rule("1", "block", "example.com", "", "").validate().is_ok());
    assert!(rule("2", "allow", "example.com", "", "").validate().is_ok());
    assert!(rule("3", "block", "", "10.0.0.0/8", "").validate().is_ok());
    assert!(
        rule("4", "block", "", "2001:db8::/32", "")
            .validate()
            .is_ok()
    );
    assert!(rule("5", "block", "", "", "codex").validate().is_ok());

    assert!(rule("1", "deny", "e.com", "", "").validate().is_err());
    assert!(rule("1", "block", "", "", "").validate().is_err());
    assert!(
        rule("1", "block", "a.com", "1.2.3.4/32", "")
            .validate()
            .is_err()
    );
    assert!(rule("1", "block", "", "not-a-cidr", "").validate().is_err());
    assert!(
        rule("1", "block", "", "10.0.0.0/33", "")
            .validate()
            .is_err()
    );
    assert_eq!(
        rule("1", "block", "ads.example.com", "", "").match_description(),
        "block domain ads.example.com"
    );

    assert!(domain_matches("example.com", "example.com"));
    assert!(domain_matches("example.com", "sub.example.com"));
    assert!(domain_matches("*.example.com", "a.b.example.com"));
    assert!(!domain_matches("example.com", "notexample.com"));
    assert!(!domain_matches("example.com", "example.com.evil"));

    let rules = vec![
        rule("1", "block", "ads.example.com", "", ""),
        rule("2", "allow", "", "10.0.0.0/8", ""),
        rule("3", "block", "", "", "tracker"),
    ];
    assert_eq!(
        evaluate(&rules, "x.ads.example.com", None, None),
        Decision::Block
    );
    assert_eq!(
        evaluate(
            &rules,
            "foo",
            Some("10.1.2.3".parse::<IpAddr>().unwrap()),
            None
        ),
        Decision::AllowDirect
    );
    assert_eq!(
        evaluate(
            &rules,
            "foo",
            Some("11.1.2.3".parse::<IpAddr>().unwrap()),
            None
        ),
        Decision::UnresolvedProcessBlock
    );
    // Order matters: first matching rule wins.
    let both = vec![
        rule("1", "allow", "example.com", "", ""),
        rule("2", "block", "example.com", "", ""),
    ];
    assert_eq!(
        evaluate(&both, "example.com", None, None),
        Decision::AllowDirect
    );
    assert_eq!(
        evaluate(&rules, "foo", None, Some("tracker")),
        Decision::Block
    );
    assert_eq!(
        evaluate(&rules, "foo", None, Some("other")),
        Decision::Proceed
    );
    // Unresolved process block must fail closed, not silently proceed.
    assert_eq!(
        evaluate(&rules, "foo", None, None),
        Decision::UnresolvedProcessBlock
    );
    // Process allow unresolved just stays proxied.
    let allow_proc = vec![rule("1", "allow", "", "", "codex")];
    assert_eq!(evaluate(&allow_proc, "foo", None, None), Decision::Proceed);
}

#[test]
fn settings_wire_format_and_validation() {
    let raw = r#"{
        "SocksPort": 7890,
        "ClashEnabled": true,
        "ClashAddr": "127.0.0.1:9091",
        "URLTestURL": "https://x.example/probe",
        "URLTestInterval": "5m",
        "URLTestTolerance": 75,
        "SaveProfile": true,
        "AutostartMode": "proxy",
        "VPNFailClosed": false,
        "Unknown": 42
    }"#;
    let s: Settings = serde_json::from_str(raw).unwrap();
    assert_eq!(s.socks_port, 7890);
    assert_eq!(s.clash_addr, "127.0.0.1:9091");
    assert_eq!(s.urltest_tolerance, 75);
    assert_eq!(s.vpn_fail_closed, Some(false));
    assert_eq!(s.extra["Unknown"], 42);
    s.validate().unwrap();
    let out = serde_json::to_value(&s).unwrap();
    assert_eq!(out["SocksPort"], 7890);
    assert_eq!(out["ClashEnabled"], true);
    assert_eq!(out["VPNFailClosed"], false);
    assert_eq!(out["Unknown"], 42);

    // Old clients omit VPNFailClosed: must deserialize as None (leave alone).
    let old: Settings = serde_json::from_str(r#"{"SocksPort":0}"#).unwrap();
    assert!(old.vpn_fail_closed.is_none());
    assert!(old.autostart_mode.is_empty());

    let bad = |v: Settings| -> bool { v.validate().is_err() };
    assert!(bad(Settings {
        clash_enabled: true,
        clash_addr: "127.0.0.1:9090".into(),
        socks_port: 65535,
        ..Default::default()
    }));
    assert!(bad(Settings {
        clash_enabled: true,
        clash_addr: String::new(),
        ..Default::default()
    }));
    assert!(bad(Settings {
        clash_enabled: true,
        clash_addr: "not-an-address".into(),
        ..Default::default()
    }));
    assert!(bad(Settings {
        urltest_interval: "soon".into(),
        ..Default::default()
    }));
    assert!(bad(Settings {
        urltest_tolerance: -1,
        ..Default::default()
    }));
    assert!(bad(Settings {
        autostart_mode: "maybe".into(),
        ..Default::default()
    }));
    if !cfg!(target_os = "macos") {
        assert!(bad(Settings {
            vpn_fail_closed: Some(true),
            ..Default::default()
        }));
    }
    Settings {
        autostart_mode: "off".into(),
        ..Default::default()
    }
    .validate()
    .unwrap();
}

#[test]
fn duration_and_host_port_parsers() {
    assert_eq!(parse_go_duration("3m").unwrap(), Duration::from_secs(180));
    assert_eq!(parse_go_duration("1m30s").unwrap(), Duration::from_secs(90));
    assert_eq!(
        parse_go_duration("250ms").unwrap(),
        Duration::from_millis(250)
    );
    assert_eq!(parse_go_duration("0").unwrap(), Duration::ZERO);
    assert_eq!(
        parse_go_duration("1.5s").unwrap(),
        Duration::from_millis(1500)
    );
    assert!(parse_go_duration("").is_err());
    assert!(parse_go_duration("3x").is_err());
    assert!(parse_go_duration("m").is_err());
    assert_eq!(
        validate_host_port("127.0.0.1:9090").unwrap(),
        ("127.0.0.1".into(), 9090)
    );
    assert_eq!(
        validate_host_port("[::1]:9090").unwrap(),
        ("::1".into(), 9090)
    );
    assert!(validate_host_port("127.0.0.1").is_err());
    assert!(validate_host_port("127.0.0.1:0").is_err());
}
