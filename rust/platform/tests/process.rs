mod support;

use singctl_platform::neetext::{
    ExtensionControl, ExtensionProbe, ExtensionState, ExtensionStatus, FileExtensionControl,
    UnsupportedExtension, bundle_id_for_path, bundle_info_plist_path,
    parse_systemextensionsctl_list,
};
use singctl_platform::netstate::TargetOs;
use singctl_platform::platform::{Platform, PlatformDeps};
use singctl_platform::process::{
    AppStore, LinuxProcProcessProvider, ProcInfo, ProcessProvider, ProxyEndpoints, app_label,
    build_fallback_launch_plan, chromium_proxy_args, electron_env, group_apps, parse_lsof_fields,
    parse_proc_net_ports, parse_ps_ppid, proxy_env,
};
use std::sync::Arc;

struct FakeProbe {
    status: std::sync::Mutex<ExtensionStatus>,
}

impl ExtensionProbe for FakeProbe {
    fn probe(&self) -> ExtensionStatus {
        self.status.lock().unwrap().clone()
    }
}

#[test]
fn lsof_ps_grouping_matches_1_17() {
    let lsof = "p100\ncCursor\nn127.0.0.1:50000->1.2.3.4:443\nn*:8080\np101\ncCursor Helper (Renderer)\nn127.0.0.1:50001->1.2.3.4:443\np102\ncOther\nn127.0.0.1:50002\np103\ncBad\nnnot-a-port\n";
    let raw = parse_lsof_fields(lsof);
    assert_eq!(raw.len(), 4);
    let cursor = raw.iter().find(|p| p.pid == 100).unwrap();
    assert_eq!(cursor.name, "Cursor");
    assert_eq!(cursor.ports, vec![8080, 50000]);
    assert_eq!(
        raw.iter().find(|p| p.pid == 103).unwrap().ports,
        Vec::<u16>::new()
    );

    let ps = "  100     1 /Applications/Cursor.app/Contents/MacOS/Cursor\n  101   100 /Applications/Cursor.app/Contents/Frameworks/Helper.app/Contents/MacOS/Cursor Helper (Renderer)\n  102     1 /usr/bin/other\n  200     1 /bin/bash\n";
    let (ppid, names) = parse_ps_ppid(ps);
    assert_eq!(ppid.get(&101), Some(&100));
    assert_eq!(
        names.get(&101).map(|s| s.as_str()),
        Some("Cursor Helper (Renderer)")
    );
    let grouped = group_apps(&raw, &ppid, names);
    assert_eq!(grouped.len(), 3);
    let cursor = grouped.iter().find(|r| r.pid == 100).unwrap();
    assert_eq!(cursor.name, "Cursor");
    assert_eq!(cursor.children, 1);
    assert_eq!(cursor.ports, ":8080 :50000 :50001");
    let other = grouped.iter().find(|r| r.pid == 102).unwrap();
    assert_eq!(other.name, "other");
    assert_eq!(other.children, 0);
    // stable case-insensitive order: Cursor, other, Bad? "Bad" actually comes
    // before Cursor alphabetically; verify sorted by lower name then pid.
    let names: Vec<&str> = grouped.iter().map(|r| r.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_by_key(|s| s.to_ascii_lowercase());
    assert_eq!(names, sorted);
}

#[test]
fn linux_proc_provider_reads_synthetic_proc_tree() {
    let tmp = support::TempDir::new("procfs");
    let proc = tmp.path();
    std::fs::create_dir_all(proc.join("net")).unwrap();
    // inode 12345 -> port 8080 (0x1F90), inode 999 -> port 443 (0x01BB)
    let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12345 1 0 100 0 0 10 0\n";
    std::fs::write(proc.join("net/tcp"), tcp).unwrap();
    let tcp6 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 999 1 0 100 0 0 10 0\n";
    std::fs::write(proc.join("net/tcp6"), tcp6).unwrap();
    assert_eq!(parse_proc_net_ports(tcp).get(&12345), Some(&8080));
    let ports = parse_proc_net_ports(tcp6);
    assert_eq!(ports.get(&999), Some(&443));

    let pid_dir = proc.join("321");
    std::fs::create_dir_all(pid_dir.join("fd")).unwrap();
    std::fs::write(pid_dir.join("comm"), "myapp\n").unwrap();
    std::fs::write(
        pid_dir.join("stat"),
        "321 (myapp) S 1 321 321 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 0 0\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("socket:[12345]", pid_dir.join("fd/3")).unwrap();
    std::os::unix::fs::symlink("pipe:[777]", pid_dir.join("fd/4")).unwrap();
    std::fs::write(pid_dir.join("cmdline"), b"/usr/bin/myapp\0--flag\0").unwrap();

    let child = proc.join("322");
    std::fs::create_dir_all(child.join("fd")).unwrap();
    std::fs::write(child.join("comm"), "myapp Helper\n").unwrap();
    std::fs::write(
        child.join("stat"),
        "322 (myapp Helper) S 321 322 322 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 0 0\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("socket:[999]", child.join("fd/5")).unwrap();

    // unrelated non-process dirs must be ignored
    std::fs::write(proc.join("loadavg"), "0.1 0.2 0.3\n").unwrap();

    let provider = LinuxProcProcessProvider::new(proc);
    let rows = provider.list_processes().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, 321);
    assert_eq!(rows[0].name, "myapp");
    assert_eq!(rows[0].children, 1);
    assert_eq!(rows[0].ports, ":443 :8080");
    assert_eq!(
        provider.process_argv(321).unwrap(),
        vec!["/usr/bin/myapp", "--flag"]
    );
    assert!(provider.bundle_id_for_pid(321).is_none());
    assert!(provider.list_applications().unwrap().is_empty());
    assert!(provider.process_argv(9999).is_err());
}

#[test]
fn launch_plan_environment_and_chromium_flags() {
    assert_eq!(app_label("/Applications/Cursor.app"), "cursor");
    assert_eq!(app_label("/usr/bin/Foo.EXE"), "foo");
    assert_eq!(ProxyEndpoints::default().socks_addr(), "127.0.0.1:1080");
    assert_eq!(ProxyEndpoints::default().http_addr(), "127.0.0.1:2080");
    let env = proxy_env(ProxyEndpoints::default());
    assert!(env.contains(&("HTTP_PROXY".into(), "http://127.0.0.1:2080".into())));
    assert!(env.contains(&("HTTPS_PROXY".into(), "http://127.0.0.1:2080".into())));
    assert!(env.contains(&("ALL_PROXY".into(), "socks5h://127.0.0.1:1080".into())));
    assert!(env.contains(&("all_proxy".into(), "socks5h://127.0.0.1:1080".into())));

    let argv = vec!["/usr/bin/cursor".to_string(), "--foo".to_string()];
    let (out, extra) = build_fallback_launch_plan(&argv, ProxyEndpoints::default()).unwrap();
    assert_eq!(
        out,
        vec![
            "/usr/bin/cursor",
            "--foo",
            "--proxy-server=socks5://127.0.0.1:1080"
        ]
    );
    assert!(extra.contains(&("NODE_USE_ENV_PROXY".into(), "1".into())));
    // Existing explicit --proxy-server is honored, no duplicate.
    let existing = vec![
        "code".to_string(),
        "--proxy-server=http://custom".to_string(),
    ];
    let out2 = chromium_proxy_args(&existing, "127.0.0.1:1080");
    assert_eq!(out2, existing);
    assert!(electron_env(&["/bin/ls".into()]).is_empty());
    assert!(build_fallback_launch_plan(&[], ProxyEndpoints::default()).is_err());
    assert!(build_fallback_launch_plan(&["a\0b".into()], ProxyEndpoints::default()).is_err());
}

#[test]
fn app_store_contract_and_corruption_fail_closed() {
    let tmp = support::TempDir::new("appstore");
    let store = AppStore::new(tmp.path());
    store.load().unwrap();
    assert!(store.list().is_empty());
    store.upsert("com.z.app", "Zeta", true).unwrap();
    store.upsert("com.a.app", "alpha", true).unwrap();
    store.upsert("com.a.app", "", false).unwrap(); // keeps existing name
    let list = store.list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].bundle_id, "com.a.app");
    assert_eq!(list[0].name, "alpha");
    assert!(!list[0].enabled);
    assert_eq!(store.enabled_bundle_ids(), vec!["com.z.app"]);
    let data = std::fs::read_to_string(tmp.join("proxied-apps.json")).unwrap();
    assert!(data.contains("\"bundleID\": \"com.a.app\""));
    assert!(data.contains("\"running\": false"));
    // Load into a fresh store.
    let store2 = AppStore::new(tmp.path());
    store2.load().unwrap();
    assert_eq!(store2.list().len(), 2);
    assert!(store2.set_enabled("missing", true).is_err());
    store2.remove("com.z.app").unwrap();
    assert_eq!(store2.list().len(), 1);
    // Corrupt file must be reported, not silently replaced.
    std::fs::write(tmp.join("proxied-apps.json"), "{broken").unwrap();
    let store3 = AppStore::new(tmp.path());
    let err = store3.load().unwrap_err();
    assert!(err.contains("corrupt"), "{err}");
    assert!(err.contains("proxied-apps.json"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(tmp.join("proxied-apps.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn extension_contract_status_config_and_file_readback() {
    assert_eq!(ExtensionState::Enabled, ExtensionStatus::enabled().state);
    assert_eq!(
        parse_systemextensionsctl_list("com.apple.foo [activated enabled]\n"),
        ExtensionStatus::unavailable(parse_systemextensionsctl_list("x").detail)
    );
    let enabled = parse_systemextensionsctl_list(
        "1 extension(s)\ncom.singctl.proxy.netext (1.18.0/1) [activated enabled]\n",
    );
    assert_eq!(enabled.state, ExtensionState::Enabled);
    let waiting = parse_systemextensionsctl_list(
        "com.singctl.proxy.netext (1.18.0/1) [activated waiting for user]\n",
    );
    assert_eq!(waiting.state, ExtensionState::WaitingApproval);
    let missing = parse_systemextensionsctl_list("com.apple.foo [activated enabled]\n");
    assert_eq!(missing.state, ExtensionState::Unavailable);
    let disabled = parse_systemextensionsctl_list(
        "com.singctl.proxy.netext (1.18.0/1) [terminated disabled]\n",
    );
    assert_eq!(disabled.state, ExtensionState::Unavailable);

    let tmp = support::TempDir::new("ext");
    let probe = Arc::new(FakeProbe {
        status: std::sync::Mutex::new(ExtensionStatus::enabled()),
    });
    let cfg_path = tmp
        .path()
        .join("Group Containers/group.com.singctl.proxy/config.json");
    let ctrl = FileExtensionControl::new(probe.clone(), &cfg_path);
    assert!(ctrl.supported());
    ctrl.set_targets(
        &["com.b".into(), "com.a".into(), "com.a".into()],
        "127.0.0.1",
        1080,
    )
    .unwrap();
    let data = std::fs::read_to_string(&cfg_path).unwrap();
    assert_eq!(
        data,
        "{\n  \"targets\": [\n    \"com.a\",\n    \"com.b\"\n  ],\n  \"socksHost\": \"127.0.0.1\",\n  \"socksPort\": 1080\n}"
    );
    assert_eq!(ctrl.targets(), vec!["com.a", "com.b"]);
    // Clearing targets persists explicit empty list.
    ctrl.set_targets(&[], "127.0.0.1", 1080).unwrap();
    assert_eq!(ctrl.targets(), Vec::<String>::new());

    // Waiting status blocks writes with an actionable error and leaves config.
    *probe.status.lock().unwrap() = ExtensionStatus::waiting("pending approval");
    let before = std::fs::read(&cfg_path).unwrap();
    let err = ctrl
        .set_targets(&["com.a".into()], "127.0.0.1", 1080)
        .unwrap_err();
    assert!(err.contains("waiting for user permission"), "{err}");
    assert_eq!(std::fs::read(&cfg_path).unwrap(), before);
    *probe.status.lock().unwrap() = ExtensionStatus::unavailable("not installed");
    assert!(
        ctrl.set_targets(&["com.a".into()], "127.0.0.1", 1080)
            .unwrap_err()
            .contains("unavailable")
    );
    assert!(ctrl.set_targets(&["".into()], "127.0.0.1", 1080).is_err());

    // Unsupported extension never fakes success.
    let unsupported = UnsupportedExtension::new("only macOS");
    assert!(!unsupported.supported());
    assert_eq!(unsupported.status().state, ExtensionState::Unsupported);
    assert!(unsupported.set_targets(&[], "127.0.0.1", 1080).is_err());
    assert!(unsupported.config_path().is_err());
}

#[test]
fn bundle_paths_and_plist_resolution_use_temp_synthetic_app() {
    let tmp = support::TempDir::new("bundle");
    let app = tmp.join("Demo.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.demo</string><key>CFBundleExecutable</key><string>Demo</string></dict></plist>",
    )
    .unwrap();
    std::fs::write(app.join("Contents/MacOS/Demo"), b"#!/bin/sh\n").unwrap();
    assert_eq!(
        bundle_info_plist_path(&app.join("Contents/MacOS/Demo")).unwrap(),
        app.join("Contents/Info.plist")
    );
    assert!(bundle_info_plist_path(std::path::Path::new("/usr/bin/ls")).is_none());
    assert_eq!(
        bundle_id_for_path(&app).as_deref(),
        Some("com.example.demo")
    );
    assert_eq!(
        bundle_id_for_path(&app.join("Contents/MacOS/Demo")).as_deref(),
        Some("com.example.demo")
    );
    assert_eq!(
        singctl_platform::neetext::mac_bundle_exe(&app).unwrap(),
        app.join("Contents/MacOS/Demo")
    );
    // malformed plist -> None, not a fake bundle id
    std::fs::write(app.join("Contents/Info.plist"), "not a plist").unwrap();
    assert!(bundle_id_for_path(&app).is_none());
}

fn mac_platform(
    tmp: &support::TempDir,
    ext: Arc<dyn ExtensionControl>,
    provider: Arc<dyn ProcessProvider>,
    launcher: Arc<support::FakeLauncher>,
    signals: Arc<support::FakeSignals>,
) -> Platform {
    Platform::new(
        tmp.path(),
        PlatformDeps {
            os: TargetOs::MacOs,
            backend: Arc::new(support::FakeSysBackend::new()),
            port_diag: None,
            extension: ext,
            provider,
            launcher,
            signals,
            proxy: ProxyEndpoints::default(),
            launch_user: None,
            vpn: None,
        },
    )
    .unwrap()
}

#[test]
fn platform_mac_proc_and_app_handlers_raw_payloads() {
    let tmp = support::TempDir::new("mac-proc");
    let ext = Arc::new(support::FakeExtension::enabled());
    let provider = Arc::new(support::FakeProcProvider::new());
    provider.set_rows(vec![ProcInfo {
        pid: 42,
        name: "Example".into(),
        ports: ":80 :443".into(),
        children: 1,
    }]);
    provider.set_bundle(42, "com.example.app");
    provider.set_bundle(2000, "com.example.launched");
    provider.set_argv(
        42,
        vec!["/Applications/Example.app/Contents/MacOS/Example".into()],
    );
    let launcher = Arc::new(support::FakeLauncher::new());
    let signals = Arc::new(support::FakeSignals::default());
    let platform = mac_platform(
        &tmp,
        ext.clone(),
        provider.clone(),
        launcher.clone(),
        signals.clone(),
    );

    assert_eq!(
        platform.handle("PROC-LIST", "").unwrap(),
        r#"[{"PID":42,"Name":"Example","Ports":":80 :443","Children":1}]"#
    );
    assert_eq!(
        platform.handle("APP-LIST", "").unwrap(),
        r#"[{"name":"Example","bundleID":"com.example.app","running":true,"pids":[42]}]"#
    );
    assert_eq!(platform.handle("APP-LIST-ROUTED", "").unwrap(), "[]");
    assert_eq!(platform.handle("APP-LIST-PROXIED", "").unwrap(), "[]");
    assert_eq!(platform.handle("PROC-LIST-ROUTED", "").unwrap(), "[]");

    // PROC-ROUTE by PID registers app and writes extension targets.
    assert_eq!(platform.handle("PROC-ROUTE", "42").unwrap(), "OK");
    assert_eq!(ext.targets.lock().unwrap().clone(), vec!["com.example.app"]);
    assert_eq!(*ext.port.lock().unwrap(), 1080);
    assert_eq!(*ext.host.lock().unwrap(), "127.0.0.1");
    assert_eq!(platform.handle("PROC-LIST-ROUTED", "").unwrap(), "[42]");
    assert_eq!(
        platform.handle("APP-LIST-ROUTED", "").unwrap(),
        r#"["com.example.app"]"#
    );
    assert_eq!(platform.handle("PROC-UNROUTE", "42").unwrap(), "OK");
    assert_eq!(platform.handle("PROC-LIST-ROUTED", "").unwrap(), "[]");
    assert!(ext.targets.lock().unwrap().is_empty());

    // APP-ROUTE adds persistent enabled entry and captures the PID.
    assert_eq!(
        platform.handle("APP-ROUTE", "com.example.app").unwrap(),
        "OK"
    );
    assert_eq!(ext.targets.lock().unwrap().clone(), vec!["com.example.app"]);
    assert_eq!(
        platform.handle("APP-LIST-PROXIED", "").unwrap(),
        r#"[{"bundleID":"com.example.app","name":"Example","enabled":true,"running":true}]"#
    );
    assert!(tmp.join("proxied-apps.json").exists());
    // Unknown app cannot be routed.
    let err = platform.handle("APP-ROUTE", "com.missing.app").unwrap_err();
    assert!(err.contains("not currently running"));
    assert!(platform.handle("APP-ROUTE", "").is_err());
    // APP-UNROUTE unregisters and disables the persistent entry so target is
    // actually cleared (no fake unroute success).
    assert_eq!(
        platform.handle("APP-UNROUTE", "com.example.app").unwrap(),
        "OK"
    );
    assert!(ext.targets.lock().unwrap().is_empty());
    assert_eq!(
        platform.handle("APP-LIST-PROXIED", "").unwrap(),
        r#"[{"bundleID":"com.example.app","name":"Example","enabled":false,"running":true}]"#
    );
    // Re-enable through persistent store.
    assert_eq!(
        platform
            .handle(
                "APP-SET-ENABLED",
                r#"{"bundleID":"com.example.app","enabled":true}"#
            )
            .unwrap(),
        "OK"
    );
    assert_eq!(ext.targets.lock().unwrap().clone(), vec!["com.example.app"]);
    // APP-REMOVE deletes store entry and recomputes.
    assert_eq!(
        platform.handle("APP-REMOVE", "com.example.app").unwrap(),
        "OK"
    );
    assert!(ext.targets.lock().unwrap().is_empty());
    assert_eq!(platform.handle("APP-LIST-PROXIED", "").unwrap(), "[]");
    assert!(
        platform
            .handle(
                "APP-SET-ENABLED",
                r#"{"bundleID":"missing","enabled":true}"#
            )
            .unwrap_err()
            .contains("not found")
    );
    assert!(
        platform
            .handle("APP-SET-ENABLED", "{bad")
            .unwrap_err()
            .starts_with("bad app-set-enabled json")
    );

    // PROC-RESTART on macOS just registers the same PID (extension captures
    // live flows) and returns the same PID.
    assert_eq!(platform.handle("PROC-RESTART", "42").unwrap(), "42");
    assert_eq!(ext.targets.lock().unwrap().clone(), vec!["com.example.app"]);
    assert_eq!(platform.handle("PROC-KILL", "42").unwrap(), "OK");
    assert_eq!(signals.terminated.lock().unwrap().clone(), vec![42]);
    assert!(ext.targets.lock().unwrap().is_empty());
    assert!(platform.handle("PROC-ROUTE", "0").is_err());
    assert!(platform.handle("PROC-ROUTE", "abc").is_err());

    // APP-LAUNCH: non-bundle executable path resolves bundle ID from child.
    let reply = platform
        .handle("APP-LAUNCH", "/opt/example-launched")
        .unwrap();
    assert_eq!(reply, "2000");
    let calls = launcher.calls.lock().unwrap();
    assert_eq!(calls.last().unwrap().argv, vec!["/opt/example-launched"]);
    drop(calls);
    assert!(
        ext.targets
            .lock()
            .unwrap()
            .contains(&"com.example.launched".to_string())
    );
    assert!(platform.handle("APP-LAUNCH", "").is_err());
    assert!(
        platform
            .handle("APP-LAUNCH", "/Applications/Missing.app")
            .is_err()
    );
    // Bad argv JSON
    assert!(
        platform
            .handle("PROC-LAUNCH", "notjson")
            .unwrap_err()
            .starts_with("bad argv json")
    );
}

#[test]
fn platform_mac_waiting_extension_errors_are_specific() {
    let tmp = support::TempDir::new("mac-waiting");
    let ext = Arc::new(support::FakeExtension::with_status(
        ExtensionStatus::waiting("approve in System Settings"),
    ));
    let provider = Arc::new(support::FakeProcProvider::new());
    provider.set_rows(vec![ProcInfo {
        pid: 7,
        name: "App".into(),
        ports: ":80".into(),
        children: 0,
    }]);
    provider.set_bundle(7, "com.app.seven");
    let launcher = Arc::new(support::FakeLauncher::new());
    let signals = Arc::new(support::FakeSignals::default());
    let platform = mac_platform(&tmp, ext, provider, launcher, signals);
    for verb in ["PROC-ROUTE", "APP-ROUTE"] {
        let arg = if verb == "APP-ROUTE" {
            "com.app.seven"
        } else {
            "7"
        };
        let err = platform.handle(verb, arg).unwrap_err();
        assert!(err.contains("waiting for user approval"), "{verb}: {err}");
        assert!(err.contains("approve in System Settings"), "{verb}: {err}");
    }
    assert_eq!(platform.handle("PROC-LIST-ROUTED", "").unwrap(), "[]");
    assert_eq!(platform.handle("APP-LIST-PROXIED", "").unwrap(), "[]");
    assert!(!tmp.join("proxied-apps.json").exists());
}

#[test]
fn platform_linux_env_fallback_and_app_unsupported_fail_closed() {
    let tmp = support::TempDir::new("linux-proc");
    let ext = Arc::new(UnsupportedExtension::new(
        "Apple system extension exists only on macOS",
    ));
    let provider = Arc::new(support::FakeProcProvider::new());
    provider.set_rows(vec![ProcInfo {
        pid: 42,
        name: "cursor".into(),
        ports: ":8080".into(),
        children: 0,
    }]);
    provider.set_argv(42, vec!["/usr/bin/cursor".into(), "--new-window".into()]);
    let launcher = Arc::new(support::FakeLauncher::new());
    let signals = Arc::new(support::FakeSignals::default());
    let platform = Platform::new(
        tmp.path(),
        PlatformDeps {
            os: TargetOs::Linux,
            backend: Arc::new(support::FakeSysBackend::new()),
            port_diag: None,
            extension: ext,
            provider,
            launcher: launcher.clone(),
            signals: signals.clone(),
            proxy: ProxyEndpoints::default(),
            launch_user: None,
            vpn: None,
        },
    )
    .unwrap();
    assert_eq!(
        platform.handle("PROC-LIST", "").unwrap(),
        r#"[{"PID":42,"Name":"cursor","Ports":":8080","Children":0}]"#
    );
    assert_eq!(platform.handle("APP-LIST", "").unwrap(), "[]");
    assert_eq!(platform.handle("APP-LIST-ROUTED", "").unwrap(), "[]");
    assert_eq!(platform.handle("APP-LIST-PROXIED", "").unwrap(), "[]");
    // PROC-ROUTE restarts existing process with proxy env (1.17 fallback).
    assert_eq!(platform.handle("PROC-ROUTE", "42").unwrap(), "OK");
    assert_eq!(signals.terminated.lock().unwrap().clone(), vec![42]);
    {
        let calls = launcher.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let c = &calls[0];
        assert_eq!(
            c.argv,
            vec![
                "/usr/bin/cursor",
                "--new-window",
                "--proxy-server=socks5://127.0.0.1:1080"
            ]
        );
        assert!(
            c.env
                .contains(&("HTTP_PROXY".into(), "http://127.0.0.1:2080".into()))
        );
        assert!(
            c.env
                .contains(&("ALL_PROXY".into(), "socks5h://127.0.0.1:1080".into()))
        );
        assert!(c.env.contains(&("NODE_USE_ENV_PROXY".into(), "1".into())));
    }
    assert_eq!(platform.handle("PROC-LIST-ROUTED", "").unwrap(), "[2000]");
    // PROC-RESTART returns the new PID.
    assert_eq!(platform.handle("PROC-RESTART", "42").unwrap(), "2001");
    // PROC-LAUNCH passes argv and returns pid.
    assert_eq!(
        platform
            .handle("PROC-LAUNCH", r#"["/usr/bin/tool","--x"]"#)
            .unwrap(),
        "2002"
    );
    let calls = launcher.calls.lock().unwrap();
    assert_eq!(calls.last().unwrap().argv, vec!["/usr/bin/tool", "--x"]);
    drop(calls);
    // PROC-UNROUTE terminates and removes from routed list.
    assert_eq!(platform.handle("PROC-UNROUTE", "2002").unwrap(), "OK");
    assert!(signals.terminated.lock().unwrap().contains(&2002));
    assert_eq!(
        platform.handle("PROC-LIST-ROUTED", "").unwrap(),
        "[2000,2001]"
    );
    // Per-app operations fail closed on Linux, and do not spawn.
    let before_calls = launcher.calls.lock().unwrap().len();
    let err = platform
        .handle("APP-LAUNCH", "/usr/bin/cursor")
        .unwrap_err();
    assert!(err.contains("not supported on this platform"), "{err}");
    assert_eq!(launcher.calls.lock().unwrap().len(), before_calls);
    let err = platform.handle("APP-ROUTE", "com.x").unwrap_err();
    assert!(err.contains("not supported on this platform"), "{err}");
    assert!(
        platform
            .handle("APP-SET-ENABLED", r#"{"bundleID":"x","enabled":true}"#)
            .is_err()
    );
    assert!(platform.handle("APP-UNROUTE", "x").is_err());
    assert!(!tmp.join("proxied-apps.json").exists());
    // Unknown verbs fail.
    assert!(platform.handle("PROC-BOGUS", "").is_err());
    assert!(platform.handle("APP-BOGUS", "").is_err());
}
