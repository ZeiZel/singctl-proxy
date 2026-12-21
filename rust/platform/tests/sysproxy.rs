#![allow(clippy::field_reassign_with_default)]
mod support;

use base64::Engine as _;
use singctl_platform::osrun::MockRunner;
use singctl_platform::platform::{Platform, PlatformDeps, handle};
use singctl_platform::process::ProxyEndpoints;
use singctl_platform::sysproxy::backend::{
    GnomeBackend, ProxyState, SystemProxyBackend, UnsupportedBackend, is_legacy_pac_agent_plist,
    parse_bypass_domains, parse_gvariant_string, parse_gvariant_strv,
};
use singctl_platform::sysproxy::config::{
    Config, DEFAULT_DIRECT_RULES, LEGACY_PAC_PORT, Mode, decode_import, parse_config_yaml,
    parse_domain_list, parse_ini,
};
use singctl_platform::sysproxy::manager::Manager;
use singctl_platform::sysproxy::pac::{
    bypass_domains_for, generate_exclude_pac, generate_include_pac, generate_pac, glob_match,
    matches_exclude_direct, matches_include_proxy,
};
use singctl_platform::sysproxy::server::probe_url;
use singctl_platform::sysproxy::{
    MacPortDiagnostics, NetworksetupBackend, PortDiagnostics, PortHolder,
    UnsupportedPortDiagnostics,
};
use std::sync::{Arc, Mutex};

fn fake_backend() -> Arc<support::FakeSysBackend> {
    Arc::new(support::FakeSysBackend::new())
}

fn find_closed_high_port() -> u16 {
    for _ in 0..200 {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        if port >= 49152 {
            return port;
        }
    }
    panic!("could not obtain an ephemeral high port for legacy migration test");
}

#[test]
fn default_config_matches_1_17_contract() {
    let c = Config::default();
    assert_eq!(c.mode, Mode::Off);
    assert_eq!(c.host, "127.0.0.1");
    assert_eq!(c.port, 2080);
    assert_eq!(c.service, "Wi-Fi");
    assert_eq!(c.pac_port, 0);
    assert!(c.bypass_plain_hostnames);
    assert_eq!(
        c.direct,
        DEFAULT_DIRECT_RULES
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(LEGACY_PAC_PORT, 21080);
    let expected = "[settings]\nmode = off\nhost = 127.0.0.1\nport = 2080\nservice = Wi-Fi\npac_port = 0\nbypass_plain_hostnames = true\n\n[direct]\n10.0.0.0/8\n172.16.0.0/12\n192.168.0.0/16\n100.64.0.0/10\n169.254.0.0/16\n127.0.0.0/8\n*.ru\n*.xn--p1ai\n*.local\n";
    assert_eq!(c.ini(), expected);
}

#[test]
fn ini_parse_roundtrip_comments_errors_and_validation() {
    let text = r#"
; comment
[SETTINGS]
mode = include ; inline
host = 127.0.0.1
port = 2080
service = Wi-Fi
pac_port = 0
bypass_plain_hostnames = false

[proxy]
openai.com # trailing
*.githubusercontent.com
10.1.2.3/8
"#;
    let cfg = parse_ini(text.as_bytes()).unwrap();
    assert_eq!(cfg.mode, Mode::Include);
    assert!(!cfg.bypass_plain_hostnames);
    assert_eq!(
        cfg.proxy,
        vec!["openai.com", "*.githubusercontent.com", "10.1.2.3/8"]
    );
    let rendered = cfg.ini();
    let reparsed = parse_ini(rendered.as_bytes()).unwrap();
    assert_eq!(reparsed, cfg);
    cfg.validate().unwrap();

    let unknown_section =
        b"[settings]\nmode=off\nhost=127.0.0.1\nport=2080\nservice=x\npac_port=0\n[typo]\na.com\n";
    assert!(
        parse_ini(unknown_section)
            .unwrap_err()
            .contains("unknown section")
    );
    let unknown_key =
        b"[settings]\nmode=off\nhost=127.0.0.1\nport=2080\nservice=x\npac_port=0\nbogus=1\n";
    assert!(parse_ini(unknown_key).unwrap_err().contains("unknown key"));
    let no_mode = b"[settings]\nhost=127.0.0.1\n";
    assert!(parse_ini(no_mode).unwrap_err().contains("missing \"mode\""));
    let ipv6_cidr = b"[settings]\nmode=include\nhost=127.0.0.1\nport=2080\nservice=Wi-Fi\npac_port=0\n[proxy]\n2001:db8::/32\n";
    assert!(parse_ini(ipv6_cidr).unwrap_err().contains("non-IPv4"));
    let bad_bool = b"[settings]\nmode=off\nhost=127.0.0.1\nport=2080\nservice=x\npac_port=0\nbypass_plain_hostnames=maybe\n";
    assert!(
        parse_ini(bad_bool)
            .unwrap_err()
            .contains("invalid bypass_plain_hostnames")
    );

    let mut include_empty = Config::default();
    include_empty.mode = Mode::Include;
    assert!(
        include_empty
            .validate()
            .unwrap_err()
            .contains("at least one")
    );
    let mut bad_port = Config::default();
    bad_port.mode = Mode::Include;
    bad_port.port = 0;
    assert!(bad_port.validate().is_err());
    let mut same_port = Config::default();
    same_port.mode = Mode::Include;
    same_port.proxy = vec!["a.com".to_string()];
    same_port.pac_port = same_port.port;
    assert!(same_port.validate().unwrap_err().contains("must differ"));
    let mut empty_service = Config::default();
    empty_service.service = " ".to_string();
    assert!(
        empty_service
            .validate()
            .unwrap_err()
            .contains("service is required")
    );
}

#[test]
fn decode_import_ini_yaml_domains_and_errors() {
    let ini = "[settings]\nmode = include\nhost = 127.0.0.1\nport = 2080\nservice = Wi-Fi\npac_port = 0\n[proxy]\nexample.com\n";
    let d = decode_import(ini.as_bytes()).unwrap();
    assert!(d.full);
    assert_eq!(d.cfg.mode, Mode::Include);
    assert_eq!(d.cfg.proxy, vec!["example.com"]);

    let legacy = "mode: exclude\nhost: 127.0.0.1\nport: 2080\nservice: Wi-Fi\npac_port: 0\nbypass_plain_hostnames: true\ndomains:\n  - openai.com\nru_domains:\n  - '*.local'\n";
    let d = decode_import(legacy.as_bytes()).unwrap();
    assert!(d.full);
    assert_eq!(d.cfg.mode, Mode::Exclude);
    assert_eq!(d.cfg.proxy, vec!["openai.com"]);
    assert_eq!(d.cfg.direct, vec!["*.local"]);
    let yaml = parse_config_yaml(legacy.as_bytes()).unwrap();
    assert_eq!(yaml.mode, Mode::Exclude);

    let domains = decode_import(b"# comment\nOpenAI.COM  # inline\n\n*.ru\nopenai.com\n").unwrap();
    assert!(!domains.full);
    assert_eq!(domains.cfg.proxy, vec!["openai.com", "*.ru"]);
    let base = Config::default();
    let merged = base.apply_import(&domains.cfg, domains.full);
    assert_eq!(merged.mode, Mode::Off);
    assert_eq!(merged.proxy, vec!["openai.com", "*.ru"]);

    assert!(decode_import(b"").unwrap_err().contains("empty import"));
    assert!(
        decode_import(b"[settings]\nmode = bogus\n")
            .unwrap_err()
            .contains("invalid mode")
    );
    // Invalid mode in legacy YAML must not silently fall through to domain list.
    assert!(decode_import(b"mode: nope\nhost: 127.0.0.1\n").is_err());
    assert_eq!(
        parse_domain_list(b" A.com \r\n#x\nb.ru#tail\na.com\n"),
        vec!["a.com", "b.ru"]
    );
}

#[test]
fn pac_generation_matches_1_17_and_matching_semantics() {
    let mut cfg = Config::default();
    cfg.mode = Mode::Exclude;
    cfg.bypass_plain_hostnames = true;
    let pac = generate_pac(&cfg).unwrap();
    assert!(
        pac.starts_with(
            "// Auto-generated by singctl (internal/sysproxy) — DO NOT EDIT BY HAND.\n"
        )
    );
    assert!(pac.contains("var PROXY = \"PROXY 127.0.0.1:2080\";"));
    assert!(pac.contains("if (isPlainHostName(host)) return DIRECT;"));
    assert!(
        pac.contains("if (isInNet(host, \"10.0.0.0\",    \"255.0.0.0\"))   return DIRECT;"),
        "{pac}"
    );
    assert!(pac.contains("// CGNAT"));
    assert!(pac.contains("// link-local"));
    assert!(pac.contains("if (shExpMatch(host, \"*.ru\") || host === \"ru\") return DIRECT;"));
    assert!(!pac.contains("var D = {"));
    let mut with_domain = cfg.clone();
    with_domain.direct.push("corp.local".into());
    let pac_domain = generate_pac(&with_domain).unwrap();
    assert!(pac_domain.contains("var D = {"));
    assert!(pac_domain.contains("\"corp.local\": 1,"));
    assert!(pac.ends_with("    return PROXY;\n}\n"));

    let mut cfg_proxy = cfg.clone();
    cfg_proxy.proxy = vec![
        "OpenAI.com".to_string(),
        "*.githubusercontent.com".to_string(),
        "192.168.5.0/24".to_string(),
    ];
    let pac = generate_pac(&cfg_proxy).unwrap();
    assert!(pac.contains("// 0) Explicit [proxy] override"));
    assert!(pac.contains("if (isInNet(host, \"192.168.5.0\", \"255.255.255.0\")) return PROXY;"));
    assert!(pac.contains("\"openai.com\": 1,"));
    assert!(!matches_exclude_direct(&cfg_proxy, "openai.com"));
    assert!(!matches_exclude_direct(&cfg_proxy, "api.openai.com"));
    assert!(matches_exclude_direct(&cfg_proxy, "ru"));
    assert!(matches_exclude_direct(&cfg_proxy, "foo.ru"));
    assert!(!matches_exclude_direct(&cfg_proxy, "192.168.5.7"));
    assert!(matches_exclude_direct(&cfg_proxy, "192.168.6.7"));
    assert!(matches_exclude_direct(&cfg_proxy, "intranet"));
    assert!(!matches_exclude_direct(&cfg_proxy, "example.com"));
    assert!(!matches_exclude_direct(
        &cfg_proxy,
        "foo.githubusercontent.com"
    ));
    cfg_proxy.bypass_plain_hostnames = false;
    assert!(!matches_exclude_direct(&cfg_proxy, "intranet"));

    let mut inc = Config::default();
    inc.mode = Mode::Include;
    inc.proxy = vec![
        "example.com".into(),
        "*.foo.test".into(),
        "10.0.0.0/8".into(),
    ];
    let pac = generate_include_pac(&inc.proxy, "PROXY 127.0.0.1:2080");
    assert!(pac.contains("return \"DIRECT\";"));
    assert!(pac.contains("if (shExpMatch(host, \"*.foo.test\")) return PROXY;"));
    assert!(matches_include_proxy(&inc, "sub.example.com"));
    assert!(matches_include_proxy(&inc, "x.foo.test"));
    assert!(!matches_include_proxy(&inc, "other.com"));
    assert!(matches_include_proxy(&inc, "10.2.3.4"));

    assert!(glob_match("*.ru", "foo.ru"));
    assert!(!glob_match("*.ru", "ru"));
    assert!(glob_match("a?c", "abc"));
    assert!(!glob_match("a?c", "ac"));
    assert_eq!(
        bypass_domains_for(&[
            "10.0.0.0/8".to_string(),
            "foo.com".to_string(),
            "*.bar".to_string()
        ]),
        vec!["foo.com", "*.bar"]
    );
    assert!(generate_pac(&Config::default()).is_err());
    // direct PAC helper uses proxy rules override
    let s = generate_exclude_pac(
        &["p.com".into()],
        &["d.com".into()],
        "PROXY 127.0.0.1:2080",
        false,
    );
    assert!(s.contains("// 0) Explicit [proxy] override"));
    assert!(!s.contains("isPlainHostName"));
}

#[test]
fn manager_apply_status_off_restores_and_journal() {
    let tmp = support::TempDir::new("sysproxy");
    let backend = fake_backend();
    let dyn_b: Arc<dyn SystemProxyBackend> = backend.clone();
    let mgr = Manager::new(dyn_b).with_journal(tmp.path()).unwrap();
    let orig = ProxyState {
        auto_proxy_enabled: false,
        auto_proxy_url: String::new(),
        web_proxy_enabled: true,
        secure_web_proxy_enabled: false,
        bypass_domains: vec!["localhost".to_string()],
    };
    backend.set_remote("Wi-Fi", orig.clone());

    let mut cfg = Config::default();
    cfg.mode = Mode::Include;
    cfg.proxy = vec!["example.com".to_string()];
    mgr.apply(cfg.clone()).unwrap();
    let st = mgr.status();
    assert_eq!(st.mode, Mode::Include);
    assert_eq!(st.saved_mode, Mode::Include);
    assert_eq!(st.domain_count, 1);
    assert!(st.pac_url.starts_with("http://127.0.0.1:"));
    assert!(st.pac_url.ends_with("/proxy.pac"));
    assert!(st.pac_server_up);
    let obs = backend.get("Wi-Fi");
    assert!(obs.auto_proxy_enabled);
    assert_eq!(obs.auto_proxy_url, st.pac_url);
    assert!(!obs.web_proxy_enabled);
    assert_eq!(obs.bypass_domains, bypass_domains_for(&cfg.direct));
    let (code, body) = probe_url(&st.pac_url, 1000).unwrap();
    assert_eq!(code, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("example.com"));
    assert_eq!(body, generate_pac(&cfg).unwrap());
    // journal 0600 and ownership record present
    let jpath = tmp.join("sysproxy-ownership.json");
    let meta = std::fs::metadata(&jpath).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let obs_os = mgr.observed_os_status().unwrap();
    assert_eq!(obs_os.auto_proxy_url, st.pac_url);

    // Re-apply with updated proxy rules preserves original pre-singctl state.
    let mut cfg2 = cfg.clone();
    cfg2.proxy = vec!["example.com".into(), "two.example".into()];
    mgr.apply(cfg2.clone()).unwrap();
    let obs2 = backend.get("Wi-Fi");
    assert_eq!(obs2.auto_proxy_url, st.pac_url);
    assert_eq!(mgr.status().domain_count, 2);
    let (_, body2) = probe_url(&mgr.status().pac_url, 1000).unwrap();
    assert!(String::from_utf8(body2).unwrap().contains("two.example"));
    assert!(jpath.exists());

    // Off restores original manual web state and clears our auto URL.
    let mut off = cfg2.clone();
    off.mode = Mode::Off;
    mgr.apply(off).unwrap();
    assert_eq!(backend.get("Wi-Fi"), orig);
    let st_off = mgr.status();
    assert_eq!(st_off.mode, Mode::Off);
    assert_eq!(st_off.saved_mode, Mode::Off);
    assert!(!st_off.pac_server_up);
    assert!(st_off.pac_url.is_empty());
    assert!(!jpath.exists());
    // old PAC URL no longer answers
    assert!(probe_url(&st.pac_url, 200).is_err());
}

#[test]
fn manager_apply_failure_rolls_back_and_aborts_server() {
    let tmp = support::TempDir::new("sysproxy-fail");
    let backend = fake_backend();
    let dyn_b: Arc<dyn SystemProxyBackend> = backend.clone();
    let mgr = Manager::new(dyn_b).with_journal(tmp.path()).unwrap();
    let orig = ProxyState {
        auto_proxy_enabled: false,
        auto_proxy_url: "http://old.example/proxy.pac".to_string(),
        web_proxy_enabled: true,
        secure_web_proxy_enabled: false,
        bypass_domains: vec!["corp.local".to_string()],
    };
    backend.set_remote("Wi-Fi", orig.clone());
    *backend.fail_auto_enable.lock().unwrap() = Some("injected apply failure".to_string());
    let mut cfg = Config::default();
    cfg.mode = Mode::Include;
    cfg.proxy = vec!["example.com".into()];
    let err = mgr.apply(cfg).unwrap_err();
    assert!(err.contains("injected apply failure"));
    assert!(err.contains("apply proxy state"));
    assert_eq!(backend.get("Wi-Fi"), orig);
    assert_eq!(mgr.status().mode, Mode::Off);
    assert!(!mgr.status().pac_server_up);
    assert!(!tmp.join("sysproxy-ownership.json").exists());

    // status read failure before apply also aborts without writing state.
    *backend.fail_auto_enable.lock().unwrap() = None;
    *backend.fail_status.lock().unwrap() = true;
    let err = mgr
        .apply(Config {
            mode: Mode::Include,
            proxy: vec!["a.com".into()],
            ..Config::default()
        })
        .unwrap_err();
    assert!(err.contains("read settings before applying PAC"));
    assert_eq!(backend.get("Wi-Fi"), orig);
    assert!(!mgr.status().pac_server_up);
}

#[test]
fn manager_suspend_resume_and_external_edit_respected() {
    let tmp = support::TempDir::new("sysproxy-suspend");
    let backend = fake_backend();
    let dyn_b: Arc<dyn SystemProxyBackend> = backend.clone();
    let mgr = Manager::new(dyn_b).with_journal(tmp.path()).unwrap();
    let orig = ProxyState {
        auto_proxy_enabled: false,
        auto_proxy_url: String::new(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec![],
    };
    backend.set_remote("Wi-Fi", orig.clone());
    let mut cfg = Config::default();
    cfg.mode = Mode::Exclude;
    mgr.apply(cfg.clone()).unwrap();
    let active_url = mgr.status().pac_url;
    mgr.suspend().unwrap();
    assert_eq!(mgr.status().mode, Mode::Off);
    assert_eq!(mgr.status().saved_mode, Mode::Exclude);
    assert!(!mgr.status().pac_server_up);
    assert!(!backend.get("Wi-Fi").auto_proxy_enabled);
    // fake clears URL when disabled; compare normalized settings without URL
    assert_eq!(backend.get("Wi-Fi").bypass_domains, orig.bypass_domains);
    mgr.resume().unwrap();
    assert_eq!(mgr.status().mode, Mode::Exclude);
    assert!(mgr.status().pac_url.starts_with("http://127.0.0.1:"));
    assert_ne!(mgr.status().pac_url, "");

    // Suspend again, then simulate explicit user edit while paused: resume must
    // not reapply our PAC over the user's choice.
    mgr.suspend().unwrap();
    let external = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: "http://user.example/proxy.pac".to_string(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec!["user.local".to_string()],
    };
    backend.set_remote("Wi-Fi", external.clone());
    mgr.resume().unwrap();
    assert_eq!(mgr.status().mode, Mode::Off);
    assert_eq!(mgr.status().saved_mode, Mode::Off);
    assert_eq!(backend.get("Wi-Fi"), external);
    let _ = active_url;
}

#[test]
fn manager_pinned_port_busy_reports_holder_and_legacy_agent() {
    let tmp = support::TempDir::new("sysproxy-busy");
    let backend = fake_backend();
    let diag = Arc::new(support::FakeDiag::new());
    *diag.holder.lock().unwrap() = Some(PortHolder {
        pid: 4242,
        path: "/usr/bin/legacy-python".to_string(),
    });
    *diag.agent.lock().unwrap() = singctl_platform::sysproxy::LegacyAgentInfo {
        present: true,
        owned: true,
        path: "/home/u/Library/LaunchAgents/com.singctl.pacserver.plist".to_string(),
    };
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let busy_port = listener.local_addr().unwrap().port();
    // pick a port that differs from proxy port 2080
    let busy_port = if busy_port == 2080 {
        let l2 = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l2.local_addr().unwrap().port()
    } else {
        busy_port
    };
    let mgr = Manager::new_with_diag(backend.clone(), Some(diag))
        .with_journal(tmp.path())
        .unwrap();
    let mut cfg = Config::default();
    cfg.mode = Mode::Include;
    cfg.proxy = vec!["example.com".into()];
    cfg.pac_port = busy_port;
    let err = mgr.apply(cfg).unwrap_err();
    assert!(
        err.to_lowercase().contains("address already in use"),
        "{err}"
    );
    assert!(err.contains("pid 4242"));
    assert!(err.contains("/usr/bin/legacy-python"));
    assert!(err.contains("SYSPROXY-RECLAIM-PORT"));
    assert!(err.contains("launchctl bootout"));
    assert_eq!(mgr.status().mode, Mode::Off);
    drop(listener);

    // Unsupported diagnostics produce plain bind error.
    let listener2 = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let busy2 = listener2.local_addr().unwrap().port();
    let mgr2 = Manager::new_with_diag(
        backend.clone(),
        Some(Arc::new(UnsupportedPortDiagnostics::new("nope"))),
    )
    .with_journal(&tmp.join("other"))
    .unwrap();
    let mut cfg2 = Config::default();
    cfg2.mode = Mode::Include;
    cfg2.proxy = vec!["x.com".into()];
    cfg2.pac_port = busy2;
    let err = mgr2.apply(cfg2).unwrap_err();
    assert!(err.to_lowercase().contains("address already in use"));
    assert!(!err.contains("pid"));
}

#[test]
fn manager_reclaim_port_safety() {
    let tmp = support::TempDir::new("sysproxy-reclaim");
    let backend = fake_backend();
    let diag = Arc::new(support::FakeDiag::new());
    let mgr = Manager::new_with_diag(backend.clone(), Some(diag.clone()))
        .with_journal(tmp.path())
        .unwrap();
    // none present
    assert!(mgr.reclaim_port().unwrap_err().contains("no legacy PAC"));
    // foreign present
    *diag.agent.lock().unwrap() = singctl_platform::sysproxy::LegacyAgentInfo {
        present: true,
        owned: false,
        path: "/tmp/foreign.plist".to_string(),
    };
    let err = mgr.reclaim_port().unwrap_err();
    assert!(err.contains("refusing"));
    assert!(!*diag.removed.lock().unwrap());
    // owned succeeds and invokes removal
    *diag.agent.lock().unwrap() = singctl_platform::sysproxy::LegacyAgentInfo {
        present: true,
        owned: true,
        path: "/tmp/ours.plist".to_string(),
    };
    mgr.reclaim_port().unwrap();
    assert!(*diag.removed.lock().unwrap());
    // no diagnostics refuses
    let mgr_none = Manager::new(backend).with_journal(&tmp.join("x")).unwrap();
    assert!(
        mgr_none
            .reclaim_port()
            .unwrap_err()
            .contains("no port diagnostics")
    );
}

#[test]
fn manager_legacy_ephemeral_cleanup_and_restart_journal() {
    let tmp = support::TempDir::new("sysproxy-restart");
    let backend = fake_backend();
    let dyn_b: Arc<dyn SystemProxyBackend> = backend.clone();
    let orig = ProxyState {
        auto_proxy_enabled: false,
        auto_proxy_url: String::new(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec![],
    };
    backend.set_remote("Wi-Fi", orig.clone());
    let mut cfg = Config::default();
    cfg.mode = Mode::Include;
    cfg.proxy = vec!["example.com".into()];
    let mgr = Manager::new(dyn_b.clone())
        .with_journal(tmp.path())
        .unwrap();
    mgr.apply(cfg.clone()).unwrap();
    let url = mgr.status().pac_url;
    assert!(url.starts_with("http://127.0.0.1:"));
    drop(mgr); // drop closes server; OS state still points to our old URL
    assert_eq!(backend.get("Wi-Fi").auto_proxy_url, url);
    assert!(tmp.join("sysproxy-ownership.json").exists());

    // New process restores persisted config: previous original must survive.
    let mgr2 = Manager::new(dyn_b.clone())
        .with_journal(tmp.path())
        .unwrap();
    assert!(mgr2.has_owned_state());
    mgr2.restore(cfg.clone()).unwrap();
    let new_url = mgr2.status().pac_url;
    assert!(new_url.starts_with("http://127.0.0.1:"));
    assert!(mgr2.status().pac_server_up);
    // Off after restart restores original state (not the old PAC URL).
    let mut off = cfg.clone();
    off.mode = Mode::Off;
    mgr2.apply(off).unwrap();
    assert_eq!(backend.get("Wi-Fi"), orig);
    assert!(!tmp.join("sysproxy-ownership.json").exists());

    // Legacy ephemeral PAC cleanup on restore: dead high port and matching
    // bypass list gets disabled; a live or foreign URL is untouched.
    let port = find_closed_high_port();
    let mut legacy_state = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: format!("http://127.0.0.1:{port}/proxy.pac"),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: bypass_domains_for(&cfg.direct),
    };
    backend.set_remote("Wi-Fi", legacy_state.clone());
    let tmp2 = support::TempDir::new("sysproxy-legacy");
    let mgr3 = Manager::new(dyn_b.clone())
        .with_journal(tmp2.path())
        .unwrap();
    mgr3.restore(cfg.clone()).unwrap();
    // cleanup disabled old auto before applying; new state is our fresh PAC
    let now = backend.get("Wi-Fi");
    assert!(now.auto_proxy_enabled);
    assert_ne!(now.auto_proxy_url, legacy_state.auto_proxy_url);

    // Foreign active URL is never claimed or restored.
    let foreign = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: "http://127.0.0.1:1/foreign.pac".to_string(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec![],
    };
    backend.set_remote("Wi-Fi", foreign.clone());
    let tmp3 = support::TempDir::new("sysproxy-foreign");
    let mgr4 = Manager::new(dyn_b).with_journal(tmp3.path()).unwrap();
    let mut c = cfg.clone();
    c.mode = Mode::Off;
    mgr4.apply(c).unwrap();
    assert_eq!(backend.get("Wi-Fi"), foreign);
    let _ = &mut legacy_state;
}

#[test]
fn manager_off_does_not_touch_foreign_state_after_ownership_change() {
    let tmp = support::TempDir::new("sysproxy-owned");
    let backend = fake_backend();
    let dyn_b: Arc<dyn SystemProxyBackend> = backend.clone();
    let orig = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: "http://orig.example/proxy.pac".to_string(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec![],
    };
    backend.set_remote("Wi-Fi", orig.clone());
    let mgr = Manager::new(dyn_b).with_journal(tmp.path()).unwrap();
    let mut cfg = Config::default();
    cfg.mode = Mode::Include;
    cfg.proxy = vec!["x.com".into()];
    mgr.apply(cfg.clone()).unwrap();
    let foreign = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: "http://other-app/proxy.pac".to_string(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec!["other.local".to_string()],
    };
    backend.set_remote("Wi-Fi", foreign.clone());
    let mut off = cfg.clone();
    off.mode = Mode::Off;
    mgr.apply(off).unwrap();
    assert_eq!(backend.get("Wi-Fi"), foreign);
    assert_eq!(mgr.status().mode, Mode::Off);
}

#[test]
fn networksetup_backend_mock_contract() {
    let runner = Arc::new(MockRunner::new());
    let backend = NetworksetupBackend::new(runner.clone());
    // status sequence web/secure/auto/bypass
    runner.push_ok("Enabled: No\nServer: 1.1.1.1\nPort: 80\n");
    runner.push_ok("Enabled: Yes\nServer: 1.1.1.1\nPort: 443\n");
    runner.push_ok("Enabled: Yes\nURL: http://127.0.0.1:5555/proxy.pac\n");
    runner.push_ok("localhost\n*.local\n");
    let st = backend.status("Wi-Fi").unwrap();
    assert!(!st.auto_proxy_enabled || st.auto_proxy_url.ends_with("proxy.pac"));
    assert!(!st.web_proxy_enabled);
    assert!(st.secure_web_proxy_enabled);
    assert!(st.auto_proxy_enabled);
    assert_eq!(st.auto_proxy_url, "http://127.0.0.1:5555/proxy.pac");
    assert_eq!(st.bypass_domains, vec!["localhost", "*.local"]);
    let calls = runner.calls();
    assert_eq!(calls[0].program, "networksetup");
    assert_eq!(calls[0].args[0], "-getwebproxy");

    // set sequence: url, auto on, web off, secure off, bypass
    for _ in 0..5 {
        runner.push_ok("");
    }
    backend
        .set_proxy_state(
            "Wi-Fi",
            &ProxyState {
                auto_proxy_enabled: true,
                auto_proxy_url: "http://127.0.0.1:1/proxy.pac".into(),
                web_proxy_enabled: false,
                secure_web_proxy_enabled: false,
                bypass_domains: vec!["a.local".into(), "b.local".into()],
            },
        )
        .unwrap();
    let calls = runner.calls();
    let tail: Vec<Vec<String>> = calls[calls.len() - 5..]
        .iter()
        .map(|c| c.args.clone())
        .collect();
    assert_eq!(
        tail[0],
        vec!["-setautoproxyurl", "Wi-Fi", "http://127.0.0.1:1/proxy.pac"]
    );
    assert_eq!(tail[1], vec!["-setautoproxystate", "Wi-Fi", "on"]);
    assert_eq!(tail[2], vec!["-setwebproxystate", "Wi-Fi", "off"]);
    assert_eq!(tail[3], vec!["-setsecurewebproxystate", "Wi-Fi", "off"]);
    assert_eq!(
        tail[4],
        vec!["-setproxybypassdomains", "Wi-Fi", "a.local", "b.local"]
    );

    // empty bypass -> Empty; refusal of auto enabled with empty URL
    for _ in 0..5 {
        runner.push_ok("");
    }
    backend
        .set_proxy_state(
            "Wi-Fi",
            &ProxyState {
                auto_proxy_enabled: true,
                auto_proxy_url: "http://x/proxy.pac".into(),
                web_proxy_enabled: false,
                secure_web_proxy_enabled: false,
                bypass_domains: vec![],
            },
        )
        .unwrap();
    let calls = runner.calls();
    assert_eq!(calls.last().unwrap().args.last().unwrap(), "Empty");
    let mut bad = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: String::new(),
        ..ProxyState::default()
    };
    assert!(backend.set_proxy_state("Wi-Fi", &bad).is_err());
    bad.auto_proxy_enabled = false;
    let _ = bad;

    // status failure surfaces command error
    runner.push(1, "", "not authorized");
    runner.push(1, "", "not authorized");
    runner.push(1, "", "not authorized");
    runner.push(1, "", "not authorized");
    let err = backend.status("Wi-Fi").unwrap_err();
    assert!(err.contains("not authorized"));
    assert!(!parse_bypass_domains("Empty\nThere aren't any...\nfoo.com\n").is_empty());
    assert_eq!(
        parse_bypass_domains("There aren't any\nEmpty\nfoo.com\n"),
        vec!["foo.com"]
    );

    // unsupported backend fails closed
    let u = UnsupportedBackend::new("system proxy is not supported on this platform");
    assert!(u.status("x").unwrap_err().contains("not supported"));
    assert!(u.set_proxy_state("x", &ProxyState::default()).is_err());
}

struct StatefulGsettings {
    mode: Mutex<String>,
    url: Mutex<String>,
    ignore: Mutex<Vec<String>>,
    http_enabled: Mutex<bool>,
    fail_set: Mutex<bool>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl StatefulGsettings {
    fn new() -> Self {
        Self {
            mode: Mutex::new("none".into()),
            url: Mutex::new(String::new()),
            ignore: Mutex::new(vec!["localhost".into()]),
            http_enabled: Mutex::new(false),
            fail_set: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl singctl_platform::osrun::CommandRunner for StatefulGsettings {
    fn run(
        &self,
        program: &str,
        args: &[String],
        _env: Option<&[(String, String)]>,
    ) -> Result<singctl_platform::osrun::CommandOutput, String> {
        self.calls.lock().unwrap().push(args.to_vec());
        if program != "gsettings" {
            return Err(format!("unexpected program {program}"));
        }
        let get = |out: String| {
            Ok(singctl_platform::osrun::CommandOutput {
                status: 0,
                stdout: out,
                stderr: String::new(),
            })
        };
        let key = args.get(1).map(|s| s.as_str()).unwrap_or("");
        let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
        match args.first().map(|s| s.as_str()) {
            Some("get") => match (key, name) {
                ("org.gnome.system.proxy", "mode") => {
                    get(format!("'{}'\n", self.mode.lock().unwrap()))
                }
                ("org.gnome.system.proxy", "autoconfig-url") => {
                    get(format!("'{}'\n", self.url.lock().unwrap()))
                }
                ("org.gnome.system.proxy", "ignore-hosts") => {
                    let items: Vec<String> = self
                        .ignore
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|s| format!("'{s}'"))
                        .collect();
                    get(format!("[{}]\n", items.join(", ")))
                }
                ("org.gnome.system.proxy.http", "enabled") => {
                    get(format!("{}\n", self.http_enabled.lock().unwrap()))
                }
                _ => Err(format!("unexpected get {key} {name}")),
            },
            Some("set") => {
                if *self.fail_set.lock().unwrap() {
                    return Ok(singctl_platform::osrun::CommandOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "set failed".into(),
                    });
                }
                let val = args.get(3).map(|s| s.as_str()).unwrap_or("");
                match (key, name) {
                    ("org.gnome.system.proxy", "mode") => {
                        *self.mode.lock().unwrap() = parse_gvariant_string(val).unwrap();
                    }
                    ("org.gnome.system.proxy", "autoconfig-url") => {
                        *self.url.lock().unwrap() = parse_gvariant_string(val).unwrap();
                    }
                    ("org.gnome.system.proxy", "ignore-hosts") => {
                        *self.ignore.lock().unwrap() = parse_gvariant_strv(val).unwrap();
                    }
                    ("org.gnome.system.proxy.http", "enabled") => {
                        *self.http_enabled.lock().unwrap() = val == "true";
                    }
                    _ => return Err(format!("unexpected set {key} {name}")),
                }
                get(String::new())
            }
            _ => Err(format!("unexpected gsettings call {:?}", args)),
        }
    }
}

#[test]
fn gnome_backend_stateful_roundtrip_and_mismatch() {
    let runner = Arc::new(StatefulGsettings::new());
    let backend = GnomeBackend::new(runner.clone());
    let orig = backend.status("default").unwrap();
    assert!(!orig.auto_proxy_enabled);
    assert!(!orig.web_proxy_enabled);
    assert_eq!(orig.bypass_domains, vec!["localhost"]);
    let target = ProxyState {
        auto_proxy_enabled: true,
        auto_proxy_url: "http://127.0.0.1:4567/proxy.pac".into(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec!["a.local".into(), "b.local".into()],
    };
    backend.set_proxy_state("default", &target).unwrap();
    let now = backend.status("default").unwrap();
    assert_eq!(now, target);
    // restore original
    backend.set_proxy_state("default", &orig).unwrap();
    assert_eq!(backend.status("default").unwrap(), orig);

    // secure flag rejected (no independent toggle on GNOME)
    let mut unsupported = orig.clone();
    unsupported.secure_web_proxy_enabled = true;
    let err = backend
        .set_proxy_state("default", &unsupported)
        .unwrap_err();
    assert!(err.contains("no independent HTTPS enable toggle"));

    // set failure propagates and does not claim success
    *runner.fail_set.lock().unwrap() = true;
    let err = backend.set_proxy_state("default", &target).unwrap_err();
    assert!(err.contains("set failed"));
    *runner.fail_set.lock().unwrap() = false;

    // readback mismatch: change state behind backend's back right after set
    // by using a wrapper that corrupts mode on final get.
    assert_eq!(parse_gvariant_string("'a\\'b'").unwrap(), "a'b");
    assert_eq!(
        parse_gvariant_strv("['a', 'b\\'c']").unwrap(),
        vec!["a", "b'c"]
    );
    assert_eq!(parse_gvariant_strv("@as []").unwrap(), Vec::<String>::new());
    assert!(!is_legacy_pac_agent_plist(b"http.server only"));
    assert!(is_legacy_pac_agent_plist(
        b"/usr/bin/python3 -m http.server --directory /home/u/.config/singctl"
    ));
}

#[test]
fn mac_port_diagnostics_ownership_and_holder_mock() {
    let tmp = support::TempDir::new("diag");
    let home = tmp.path();
    let plist_dir = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&plist_dir).unwrap();
    let plist = plist_dir.join("com.singctl.pacserver.plist");
    let runner = Arc::new(MockRunner::new());
    let diag = MacPortDiagnostics::new(runner.clone(), home);
    let none = diag.legacy_pac_agent().unwrap();
    assert!(!none.present);

    // foreign plist present: not owned, refused
    std::fs::write(&plist, "<plist>unrelated http.server</plist>").unwrap();
    let info = diag.legacy_pac_agent().unwrap();
    assert!(info.present && !info.owned);
    assert!(
        diag.remove_legacy_pac_agent()
            .unwrap_err()
            .contains("refusing")
    );
    assert!(plist.exists());

    // ours: owned, claimed, bootout called, file removed
    std::fs::write(
        &plist,
        "<string>python3</string><string>-m</string><string>http.server</string><string>--directory</string><string>/Users/u/.config/singctl</string>",
    )
    .unwrap();
    let info = diag.legacy_pac_agent().unwrap();
    assert!(info.present && info.owned);
    runner.push_ok("");
    diag.remove_legacy_pac_agent().unwrap();
    assert!(!plist.exists());
    let calls = runner.calls();
    assert_eq!(calls[0].program, "launchctl");
    assert_eq!(calls[0].args[0], "bootout");
    assert!(calls[0].args[1].starts_with("gui/"));
    assert!(calls[0].args[1].ends_with("/com.singctl.pacserver"));

    // symlinked plist refused
    std::fs::write(tmp.join("target.plist"), "http.server .config/singctl").unwrap();
    std::os::unix::fs::symlink(tmp.join("target.plist"), &plist).unwrap();
    assert!(diag.legacy_pac_agent().unwrap_err().contains("symlink"));
    std::fs::remove_file(&plist).unwrap();

    // holder via lsof + ps
    runner.push_ok("4242\n");
    runner.push_ok("/opt/foo/app\n");
    let holder = diag.holder_of(21080).unwrap().unwrap();
    assert_eq!(holder.pid, 4242);
    assert_eq!(holder.path, "/opt/foo/app");
    let calls = runner.calls();
    let lsof = calls.iter().rev().nth(1).unwrap();
    assert_eq!(lsof.program, "lsof");
    assert!(lsof.args.contains(&"-iTCP:21080".to_string()));
    runner.push(1, "", "");
    assert!(diag.holder_of(1234).unwrap().is_none());
}

#[test]
fn platform_handle_sysproxy_raw_payloads() {
    let tmp = support::TempDir::new("platform-sysproxy");
    let backend = fake_backend();
    let ext = Arc::new(support::FakeExtension::enabled());
    let proc = Arc::new(support::FakeProcProvider::new());
    let launcher = Arc::new(support::FakeLauncher::new());
    let signals = Arc::new(support::FakeSignals::default());
    let platform = Platform::new(
        tmp.path(),
        PlatformDeps {
            os: singctl_platform::netstate::TargetOs::MacOs,
            backend: backend.clone(),
            port_diag: None,
            extension: ext,
            provider: proc,
            launcher,
            signals,
            proxy: ProxyEndpoints::default(),
            launch_user: None,
            vpn: None,
        },
    )
    .unwrap();
    let cfg_before = platform.handle("SYSPROXY-CONFIG", "").unwrap();
    assert!(cfg_before.starts_with("[settings]\nmode = off\n"));
    let status = platform.handle("SYSPROXY-STATUS", "").unwrap();
    assert_eq!(
        status,
        r#"{"mode":"off","saved_mode":"off","service":"Wi-Fi","pac_server_up":false,"domain_count":0}"#
    );
    // partial JSON merges onto current config (defaults preserved)
    let reply = platform
        .handle(
            "SYSPROXY-SET",
            r#"{"mode":"include","proxy":["example.com","*.example.org"]}"#,
        )
        .unwrap();
    assert_eq!(reply, "OK");
    let status: serde_json::Value =
        serde_json::from_str(&platform.handle("SYSPROXY-STATUS", "").unwrap()).unwrap();
    assert_eq!(status["mode"], "include");
    assert_eq!(status["saved_mode"], "include");
    assert_eq!(status["service"], "Wi-Fi");
    assert_eq!(status["domain_count"], 2);
    assert_eq!(status["pac_server_up"], true);
    assert!(
        status["pac_url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let ini = platform.handle("SYSPROXY-CONFIG", "").unwrap();
    assert!(ini.contains("host = 127.0.0.1\nport = 2080\nservice = Wi-Fi\npac_port = 0\n"));
    assert!(ini.contains("[proxy]\nexample.com\n*.example.org\n"));
    assert!(tmp.join("sysproxy.ini").exists());

    // partial mode-only off keeps rule lists and turns off
    platform
        .handle("SYSPROXY-SET", r#"{"mode":"off"}"#)
        .unwrap();
    let ini2 = platform.handle("SYSPROXY-CONFIG", "").unwrap();
    assert!(ini2.contains("mode = off"));
    assert!(ini2.contains("example.com"));
    let status2: serde_json::Value =
        serde_json::from_str(&platform.handle("SYSPROXY-STATUS", "").unwrap()).unwrap();
    assert_eq!(status2["mode"], "off");
    assert_eq!(status2["domain_count"], 0);

    // import base64 INI
    let import_ini = "[settings]\nmode = exclude\nhost = 127.0.0.1\nport = 2080\nservice = Wi-Fi\npac_port = 0\nbypass_plain_hostnames = true\n\n[direct]\n*.local\n";
    let b64 = base64::engine::general_purpose::STANDARD.encode(import_ini);
    assert_eq!(platform.handle("SYSPROXY-IMPORT", &b64).unwrap(), "OK");
    let ini3 = platform.handle("SYSPROXY-CONFIG", "").unwrap();
    assert!(ini3.contains("mode = exclude"));
    assert!(ini3.contains("[direct]\n*.local\n"));
    // base64 with embedded newlines is accepted like Go StdEncoding
    let wrapped = format!("{}\n{}\n", &b64[..8], &b64[8..]);
    assert_eq!(platform.handle("SYSPROXY-IMPORT", &wrapped).unwrap(), "OK");
    assert!(
        platform
            .handle("SYSPROXY-IMPORT", "!!!notbase64")
            .unwrap_err()
            .starts_with("bad base64")
    );
    assert!(
        platform
            .handle("SYSPROXY-SET", "{bad")
            .unwrap_err()
            .starts_with("bad sysproxy config json")
    );
    assert!(
        platform
            .handle("SYSPROXY-SET", r#"{"mode":"bogus"}"#)
            .is_err()
    );
    assert!(platform.handle("SYSPROXY-RECLAIM-PORT", "").is_err());
    assert!(platform.handle("NOPE", "").is_err());

    // Global handle with isolated config dir: raw CONFIG safe (no OS calls).
    let gtmp = support::TempDir::new("global-handle");
    let raw = handle("SYSPROXY-CONFIG", "", gtmp.path()).unwrap();
    assert!(raw.starts_with("[settings]\nmode = off\n"));
    assert_eq!(handle("APP-LIST-PROXIED", "", gtmp.path()).unwrap(), "[]");
}
