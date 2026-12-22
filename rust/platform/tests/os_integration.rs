mod support;

use singctl_platform::dns::{
    DnsBackend, DnsGuard, DnsSetting, LinuxResolvectlDnsBackend, MacDnsBackend,
};
use singctl_platform::neetext::ExtensionControl;
use singctl_platform::netmon::{NetworkMonitor, NetworkResetPlan};
use singctl_platform::netstate::NetworkSnapshotSource;
use singctl_platform::netstate::{
    CommandNetworkSource, IfaceInfo, OUR_TUN_IPV4, OUR_TUN_IPV6, TargetOs, build_snapshot,
    cleanup_commands, fingerprint, parse_ifconfig, parse_ip_addr, parse_ip_route_defaults,
    parse_netstat_defaults, parse_route_get_default,
};
use singctl_platform::osrun::MockRunner;
use singctl_platform::platform::{Platform, PlatformDeps};
use singctl_platform::process::ProxyEndpoints;
use singctl_platform::startup::{
    LINUX_UNIT_MARKER, LINUX_UNIT_NAME, MAC_PLIST_MARKER, StartupManager,
    linux_systemd_unit_content, mac_launch_agent_content,
};
use singctl_platform::vpn::{
    FailClosedDecision, VpnLossDetector, VpnOsController, WARNING_BLOCKING_LOST,
    WARNING_FAIL_CLOSED_ACTIVE, flush_dns_cache, load_vpn_fail_closed, save_vpn_fail_closed,
    validate_vpn_fail_closed, vpn_fail_closed_path,
};
use std::sync::Arc;

#[test]
fn dns_guard_journal_apply_restore_external_and_mismatch() {
    let tmp = support::TempDir::new("dnsguard");
    let backend = Arc::new(support::FakeDnsBackend::new());
    backend.set("Wi-Fi", &["192.168.1.1"]);
    let guard = DnsGuard::new(backend.clone(), tmp.path());
    assert!(!guard.pending().unwrap());
    assert!(guard.restore_pending().unwrap().is_none());

    let report = guard
        .apply("Wi-Fi", vec!["1.1.1.1".into(), "8.8.8.8".into()])
        .unwrap();
    assert!(report.changed);
    assert_eq!(report.original.servers, vec!["192.168.1.1"]);
    assert_eq!(backend.get("Wi-Fi").servers, vec!["1.1.1.1", "8.8.8.8"]);
    assert!(guard.pending().unwrap());
    let journal = tmp.join("dns-journal.json");
    assert!(journal.exists());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&journal).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Applying again while journaled is refused.
    let err = guard.apply("Wi-Fi", vec!["9.9.9.9".into()]).unwrap_err();
    assert!(err.contains("still journaled"), "{err}");
    let restored = guard.restore_pending().unwrap().unwrap();
    assert_eq!(restored.restored.servers, vec!["192.168.1.1"]);
    assert_eq!(backend.get("Wi-Fi").servers, vec!["192.168.1.1"]);
    assert!(!journal.exists());
    assert!(!guard.pending().unwrap());

    // Same value is a no-op and does not create a journal.
    let same = guard.apply("Wi-Fi", vec!["192.168.1.1".into()]).unwrap();
    assert!(!same.changed);
    assert!(!guard.pending().unwrap());

    // External change while journaled: refuse restore, preserve external value
    // and keep journal for the operator.
    guard
        .apply("Wi-Fi", vec!["1.1.1.1".into(), "8.8.8.8".into()])
        .unwrap();
    backend.set("Wi-Fi", &["203.0.113.1"]);
    let err = guard.restore_pending().unwrap_err();
    assert!(err.contains("external change"), "{err}");
    assert!(err.contains("refusing to restore"));
    assert_eq!(backend.get("Wi-Fi").servers, vec!["203.0.113.1"]);
    assert!(journal.exists());

    // Corrupt journal fails closed and names the path.
    std::fs::write(&journal, "{bad json").unwrap();
    let err = guard.pending().unwrap_err();
    assert!(err.contains("corrupt rollback journal"), "{err}");
    assert!(journal.exists());
    std::fs::remove_file(&journal).unwrap();

    // Readback mismatch: refuses, and reports rollback failure truthfully.
    *backend.write_wrong.lock().unwrap() = true;
    let err = guard.apply("Wi-Fi", vec!["1.1.1.1".into()]).unwrap_err();
    assert!(err.contains("readback mismatch"), "{err}");
    assert!(err.contains("rollback failed"), "{err}");
    assert!(!journal.exists());
    *backend.write_wrong.lock().unwrap() = false;
    backend.set("Wi-Fi", &["192.168.1.1"]);

    // can_restore precondition blocks before touching OS.
    *backend.restore_check.lock().unwrap() = Some(DnsSetting {
        servers: vec!["10.10.10.10".into()],
    });
    let before = backend.get("Wi-Fi");
    let err = guard.apply("Wi-Fi", vec!["1.1.1.1".into()]).unwrap_err();
    assert!(err.contains("cannot restore original"));
    assert_eq!(backend.get("Wi-Fi"), before);
    assert!(!journal.exists());

    // Apply failure while writing journal? backend failure propagates.
    *backend.restore_check.lock().unwrap() = None;
    *backend.fail_apply.lock().unwrap() = Some("injected apply failure".into());
    let err = guard.apply("Wi-Fi", vec!["1.1.1.1".into()]).unwrap_err();
    assert!(err.contains("injected apply failure"));
    assert!(!journal.exists());
    assert!(guard.apply("", vec!["1.1.1.1".into()]).is_err());
    assert!(guard.apply("Wi-Fi", vec![]).is_err());
    assert!(guard.apply("Wi-Fi", vec!["not-an-ip".into()]).is_err());
}

#[test]
fn dns_backends_mocked_commands() {
    let runner = Arc::new(MockRunner::new());
    let mac = MacDnsBackend::new(runner.clone());
    runner.push_ok("There aren't any DNS Servers set on Wi-Fi.\n");
    assert_eq!(mac.read("Wi-Fi").unwrap(), DnsSetting::empty());
    runner.push_ok("1.1.1.1\n8.8.8.8\n");
    assert_eq!(
        mac.read("Wi-Fi").unwrap(),
        DnsSetting {
            servers: vec!["1.1.1.1".into(), "8.8.8.8".into()]
        }
    );
    // apply empty -> Empty then read back same message
    runner.push_ok("");
    runner.push_ok("There aren't any DNS Servers set on Wi-Fi.\n");
    mac.apply("Wi-Fi", &DnsSetting::empty()).unwrap();
    let calls = runner.calls();
    let apply_call = &calls[calls.len() - 2];
    assert_eq!(apply_call.args, vec!["-setdnsservers", "Wi-Fi", "Empty"]);
    // apply servers -> readback matching
    runner.push_ok("");
    runner.push_ok("1.1.1.1\n");
    mac.apply(
        "Wi-Fi",
        &DnsSetting {
            servers: vec!["1.1.1.1".into()],
        },
    )
    .unwrap();
    let calls = runner.calls();
    assert_eq!(
        calls[calls.len() - 2].args,
        vec!["-setdnsservers", "Wi-Fi", "1.1.1.1"]
    );
    // readback mismatch errors
    runner.push_ok("");
    runner.push_ok("9.9.9.9\n");
    let err = mac
        .apply(
            "Wi-Fi",
            &DnsSetting {
                servers: vec!["1.1.1.1".into()],
            },
        )
        .unwrap_err();
    assert!(err.contains("readback mismatch"));
    // invalid input rejected before running
    let before = runner.calls().len();
    assert!(
        mac.apply(
            "Wi-Fi",
            &DnsSetting {
                servers: vec!["bad".into()]
            }
        )
        .is_err()
    );
    assert_eq!(runner.calls().len(), before);
    // command failure surfaced
    runner.push(1, "", "You must be root");
    let err = mac.read("Wi-Fi").unwrap_err();
    assert!(err.contains("You must be root"));

    let lrunner = Arc::new(MockRunner::new());
    let linux = LinuxResolvectlDnsBackend::new(lrunner.clone());
    lrunner.push_ok("Link 2 (eth0): 192.168.1.1 1.1.1.1\n");
    assert_eq!(
        linux.read("eth0").unwrap(),
        DnsSetting {
            servers: vec!["192.168.1.1".into(), "1.1.1.1".into()]
        }
    );
    lrunner.push_ok("Link 2 (eth0):\n");
    assert_eq!(linux.read("eth0").unwrap(), DnsSetting::empty());
    // empty original cannot be safely restored -> precondition refuses
    let err = linux.can_restore(&DnsSetting::empty()).unwrap_err();
    assert!(err.contains("cannot safely restore"), "{err}");
    assert!(
        linux
            .can_restore(&DnsSetting {
                servers: vec!["1.1.1.1".into()]
            })
            .is_ok()
    );
    assert!(linux.apply("eth0", &DnsSetting::empty()).is_err());
    lrunner.push_ok("");
    lrunner.push_ok("Link 2 (eth0): 1.1.1.1\n");
    linux
        .apply(
            "eth0",
            &DnsSetting {
                servers: vec!["1.1.1.1".into()],
            },
        )
        .unwrap();
    let calls = lrunner.calls();
    assert_eq!(calls[calls.len() - 2].args, vec!["dns", "eth0", "1.1.1.1"]);
    lrunner.push_ok("");
    lrunner.push_ok("Link 2 (eth0): 9.9.9.9\n");
    assert!(
        linux
            .apply(
                "eth0",
                &DnsSetting {
                    servers: vec!["1.1.1.1".into()]
                }
            )
            .unwrap_err()
            .contains("readback mismatch")
    );
}

#[test]
fn netstate_parsers_tunnels_and_cleanup_rules() {
    let ifconfig = "lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384\n\tinet 127.0.0.1 netmask 0xff000000\n\tinet6 ::1 prefixlen 128\nen0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tinet 192.168.1.10 netmask 0xffffff00 broadcast 192.168.1.255\n\tinet6 fe80::1%en0 prefixlen 64 scopeid 0x4\nutun4: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 1400\n\tinet 172.18.1.2 --> 172.18.1.1 netmask 0xffffffff\nutun7: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 1300\n\tinet 198.18.0.1 --> 198.18.0.2 netmask 0xffffffff\n\tinet6 fdfe:dcba:9876::1 prefixlen 126\n";
    let ifaces = parse_ifconfig(ifconfig);
    assert_eq!(ifaces.len(), 4);
    let en0 = ifaces.iter().find(|i| i.name == "en0").unwrap();
    assert!(en0.up);
    assert_eq!(en0.ipv4, vec!["192.168.1.10"]);
    assert_eq!(en0.ipv6[0], "fe80::1");
    let utun7 = ifaces.iter().find(|i| i.name == "utun7").unwrap();
    assert!(utun7.no_arp && utun7.point_to_point);
    assert_eq!(utun7.ipv4, vec![OUR_TUN_IPV4]);
    assert_eq!(utun7.ipv6, vec![OUR_TUN_IPV6]);

    let netstat = "Destination        Gateway            Flags        Netif Expire\ndefault            192.168.1.1        UGScg          en0\ndefault            link#22           UCSg          utun4\n0/1                192.168.1.1        UGSc           en0\n128.0/1            link#22           UGSc           utun4\n";
    let defaults = parse_netstat_defaults(netstat);
    assert_eq!(defaults.len(), 2);
    assert!(defaults[0].is_ip_gateway);
    assert!(!defaults[1].is_ip_gateway);
    assert_eq!(
        parse_route_get_default("   route to: default\ninterface: utun4\n"),
        "utun4"
    );
    let snap = build_snapshot(ifaces.clone(), "utun4".into(), &defaults);
    assert_eq!(snap.physical_iface, "en0");
    assert_eq!(snap.default_iface, "utun4");
    let utun4 = snap.tunnels.iter().find(|t| t.name == "utun4").unwrap();
    assert!(!utun4.is_ours);
    assert!(utun4.owns_default);
    assert!(snap.cisco_active);
    assert!(snap.cisco_owns_default);
    assert_eq!(snap.owned_tun_names(), vec!["utun7"]);

    // Only one unambiguous exact-address numeric utun is ever destroyed.
    assert_eq!(
        cleanup_commands(&ifaces, TargetOs::MacOs),
        vec![vec!["/sbin/ifconfig", "utun7", "destroy"]]
    );
    let mut foreign_prefix = ifaces.clone();
    foreign_prefix.push(IfaceInfo {
        name: "utun8".into(),
        up: true,
        point_to_point: true,
        no_arp: true,
        ipv4: vec!["198.18.0.2".into()],
        ipv6: vec![OUR_TUN_IPV6.into()],
    });
    assert!(cleanup_commands(&foreign_prefix, TargetOs::MacOs).is_empty());
    let mut partial = ifaces.clone();
    partial.push(IfaceInfo {
        name: "utun9".into(),
        up: true,
        point_to_point: true,
        no_arp: true,
        ipv4: vec![OUR_TUN_IPV4.into()],
        ipv6: vec![],
    });
    assert!(cleanup_commands(&partial, TargetOs::MacOs).is_empty());
    let mut nonnumeric = ifaces.clone();
    nonnumeric.push(IfaceInfo {
        name: "utunfoo".into(),
        up: true,
        point_to_point: true,
        no_arp: true,
        ipv4: vec![OUR_TUN_IPV4.into()],
        ipv6: vec![OUR_TUN_IPV6.into()],
    });
    assert!(cleanup_commands(&nonnumeric, TargetOs::MacOs).is_empty());
    let mut multiple = ifaces.clone();
    multiple.push(IfaceInfo {
        name: "utun11".into(),
        up: true,
        point_to_point: true,
        no_arp: true,
        ipv4: vec![OUR_TUN_IPV4.into()],
        ipv6: vec![OUR_TUN_IPV6.into()],
    });
    assert!(cleanup_commands(&multiple, TargetOs::MacOs).is_empty());

    let linux_addr = "2: eno1    inet 10.0.0.5/24 brd 10.0.0.255 scope global eno1\n2: eno1    inet6 fe80::1/64 scope link\n3: tun0    inet 198.18.0.1/30 scope global tun0\n3: tun0    inet6 fdfe:dcba:9876::1/126 scope global\n5: tun1    inet 172.16.0.5/16 scope global tun1\n";
    let l_ifaces = parse_ip_addr(linux_addr);
    assert_eq!(l_ifaces.len(), 3);
    let eno1 = l_ifaces.iter().find(|i| i.name == "eno1").unwrap();
    assert_eq!(eno1.ipv4, vec!["10.0.0.5"]);
    assert_eq!(eno1.ipv6, vec!["fe80::1"]);
    let routes = parse_ip_route_defaults(
        "default via 10.0.0.1 dev eno1 proto dhcp metric 100\ndefault dev tun0 metric 50\n",
    );
    assert_eq!(routes.len(), 2);
    assert!(routes[0].is_ip_gateway);
    assert_eq!(routes[0].iface, "eno1");
    assert!(!routes[1].is_ip_gateway);
    let lsnap = build_snapshot(l_ifaces.clone(), "tun0".into(), &routes);
    // Physical egress must be non-tunnel even though tun0 owns default.
    assert_eq!(lsnap.physical_iface, "eno1");
    assert!(!lsnap.cisco_active);
    assert!(
        lsnap
            .tunnels
            .iter()
            .find(|t| t.name == "tun0")
            .unwrap()
            .is_ours
    );
    assert_eq!(
        cleanup_commands(&l_ifaces, TargetOs::Linux),
        vec![vec!["ip", "link", "del", "dev", "tun0"]]
    );
    let mut l_foreign = l_ifaces.clone();
    l_foreign.push(IfaceInfo {
        name: "eth9".into(),
        up: true,
        point_to_point: false,
        no_arp: false,
        ipv4: vec![OUR_TUN_IPV4.into()],
        ipv6: vec![OUR_TUN_IPV6.into()],
    });
    assert!(cleanup_commands(&l_foreign, TargetOs::Linux).is_empty());
    // No physical interface if only tunnel default exists -> fail closed.
    let only_tun = build_snapshot(l_ifaces, "tun0".into(), &routes[1..]);
    assert!(only_tun.physical_iface.is_empty());

    // Command network source parser wiring (mocked, no OS calls).
    let runner = Arc::new(MockRunner::new());
    runner.push_ok(ifconfig);
    runner.push_ok(netstat);
    runner.push_ok("interface: utun4\n");
    let source = CommandNetworkSource::new(runner.clone(), TargetOs::MacOs);
    let s = source.snapshot().unwrap();
    assert_eq!(s.physical_iface, "en0");
    assert_eq!(s.default_iface, "utun4");
    let lrunner = Arc::new(MockRunner::new());
    lrunner.push_ok(linux_addr);
    lrunner.push_ok("default via 10.0.0.1 dev eno1\n");
    let lsource = CommandNetworkSource::new(lrunner.clone(), TargetOs::Linux);
    let ls = lsource.snapshot().unwrap();
    assert_eq!(ls.physical_iface, "eno1");
    assert_eq!(ls.default_iface, "eno1");
    assert!(!fingerprint(&ls).is_empty());
}

#[test]
fn network_monitor_detects_changes_wake_and_reset_plan() {
    let iface = |ip: &str| IfaceInfo {
        name: "en0".into(),
        up: true,
        point_to_point: false,
        no_arp: false,
        ipv4: vec![ip.to_string()],
        ipv6: vec![],
    };
    let source = Arc::new(support::StaticNetworkSource::new(support::sample_snapshot(
        "en0",
        vec![iface("192.168.1.10")],
    )));
    let mut monitor =
        NetworkMonitor::new(source.clone()).with_wake_gap(std::time::Duration::from_secs(90));
    assert!(monitor.poll_at(1000.0).unwrap().is_none()); // baseline
    assert!(monitor.poll_at(1001.0).unwrap().is_none()); // unchanged
    source.set(support::sample_snapshot("en0", vec![iface("10.0.0.5")]));
    let change = monitor.poll_at(1002.0).unwrap().unwrap();
    assert!(change.network_changed);
    assert!(!change.wake_detected);
    assert_eq!(change.kind_name(), "network-change");
    assert_eq!(change.plan, NetworkResetPlan::default());
    // No change after another second
    assert!(monitor.poll_at(1003.0).unwrap().is_none());
    // Large gap -> wake even with identical network snapshot
    let wake = monitor.poll_at(1200.0).unwrap().unwrap();
    assert!(wake.wake_detected);
    assert!(!wake.network_changed);
    assert_eq!(wake.kind_name(), "wake");
    // Both at once
    source.set(support::sample_snapshot("en0", vec![iface("10.0.0.6")]));
    let both = monitor.poll_at(1400.0).unwrap().unwrap();
    assert!(both.wake_detected && both.network_changed);
    assert_eq!(both.kind_name(), "wake+network-change");
    // Snapshot source error propagates
    *source.fail.lock().unwrap() = true;
    assert!(
        monitor
            .poll_at(1401.0)
            .unwrap_err()
            .contains("snapshot failed")
    );
}

fn tun_ifaces() -> Vec<IfaceInfo> {
    vec![
        IfaceInfo {
            name: "en0".into(),
            up: true,
            point_to_point: false,
            no_arp: false,
            ipv4: vec!["192.168.1.10".into()],
            ipv6: vec![],
        },
        IfaceInfo {
            name: "utun7".into(),
            up: true,
            point_to_point: true,
            no_arp: true,
            ipv4: vec![OUR_TUN_IPV4.into()],
            ipv6: vec![OUR_TUN_IPV6.into()],
        },
    ]
}

#[test]
fn vpn_controller_preflight_cleanup_dns_and_network_change() {
    let tmp = support::TempDir::new("vpn");
    let runner = Arc::new(MockRunner::new());
    let dns = Arc::new(support::FakeDnsBackend::new());
    dns.set("Wi-Fi", &["192.168.1.1"]);
    let source = Arc::new(support::StaticNetworkSource::new(support::sample_snapshot(
        "en0",
        tun_ifaces(),
    )));
    let ctrl = VpnOsController::new(
        runner.clone(),
        TargetOs::MacOs,
        dns.clone(),
        source.clone(),
        tmp.path(),
    );
    let pre = ctrl.preflight().unwrap();
    assert_eq!(pre.physical_iface, "en0");
    assert!(!pre.pending_dns_restore);
    assert_eq!(
        pre.orphan_cleanup_commands,
        vec![vec!["/sbin/ifconfig", "utun7", "destroy"]]
    );
    // preflight is read-only: no OS command issued
    assert!(runner.calls().is_empty());

    // cleanup executes only the exact owned TUN command
    runner.push_ok("");
    let report = ctrl.cleanup_orphan_tuns().unwrap();
    assert!(report.inspected);
    assert_eq!(report.destroyed, vec!["utun7"]);
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, "/sbin/ifconfig");
    assert_eq!(calls[0].args, vec!["utun7", "destroy"]);

    // no owned TUN -> no commands
    let source_clean = Arc::new(support::StaticNetworkSource::new(support::sample_snapshot(
        "en0",
        vec![tun_ifaces()[0].clone()],
    )));
    let ctrl_clean = VpnOsController::new(
        runner.clone(),
        TargetOs::MacOs,
        dns.clone(),
        source_clean,
        tmp.join("clean"),
    );
    let r = ctrl_clean.cleanup_orphan_tuns().unwrap();
    assert!(r.destroyed.is_empty());
    assert_eq!(runner.calls().len(), 1);

    // missing physical interface -> fail closed before VPN start
    let source_no_phys = Arc::new(support::StaticNetworkSource::new(build_snapshot(
        vec![],
        String::new(),
        &[],
    )));
    let ctrl_no = VpnOsController::new(
        runner.clone(),
        TargetOs::MacOs,
        dns.clone(),
        source_no_phys,
        tmp.join("nophys"),
    );
    let err = ctrl_no.preflight().unwrap_err();
    assert!(err.contains("no physical egress interface"), "{err}");

    // DNS + shutdown cleanup
    let applied = ctrl.apply_dns("Wi-Fi", vec!["1.1.1.1".into()]).unwrap();
    assert!(applied.changed);
    assert_eq!(dns.get("Wi-Fi").servers, vec!["1.1.1.1"]);
    assert!(ctrl.preflight().unwrap().pending_dns_restore);
    runner.push_ok(""); // tun cleanup
    let shutdown = ctrl.shutdown_cleanup();
    assert!(shutdown.dns_restored);
    assert_eq!(shutdown.tuns_destroyed, vec!["utun7"]);
    assert!(shutdown.errors.is_empty(), "{:?}", shutdown.errors);
    assert_eq!(dns.get("Wi-Fi").servers, vec!["192.168.1.1"]);

    // network change flush hook (mac two commands)
    let monitor_source = Arc::new(support::StaticNetworkSource::new(support::sample_snapshot(
        "en0",
        vec![tun_ifaces()[0].clone()],
    )));
    let mut monitor = NetworkMonitor::new(monitor_source.clone());
    monitor.poll_at(1.0).unwrap();
    monitor_source.set(support::sample_snapshot(
        "en0",
        vec![IfaceInfo {
            name: "en0".into(),
            up: true,
            point_to_point: false,
            no_arp: false,
            ipv4: vec!["10.1.0.9".into()],
            ipv6: vec![],
        }],
    ));
    let change = monitor.poll_at(2.0).unwrap().unwrap();
    runner.push_ok("");
    runner.push_ok("");
    let plan = ctrl.handle_network_change(&change).unwrap();
    assert!(plan.reset_connections && plan.flush_dns_cache && plan.revalidate_pac);
    let calls = runner.calls();
    assert_eq!(calls[calls.len() - 2].program, "dscacheutil");
    assert_eq!(calls[calls.len() - 1].program, "killall");
    // flush failure surfaces
    let r2 = Arc::new(MockRunner::new());
    r2.push(1, "", "permission denied");
    let err = flush_dns_cache(r2.as_ref(), TargetOs::MacOs).unwrap_err();
    assert!(err.contains("flush DNS cache"));
    let lr = Arc::new(MockRunner::new());
    lr.push_ok("");
    flush_dns_cache(lr.as_ref(), TargetOs::Linux).unwrap();
    assert_eq!(lr.calls()[0].program, "resolvectl");
    assert_eq!(lr.calls()[0].args, vec!["flush-caches"]);

    // preflight error on source failure
    *source.fail.lock().unwrap() = true;
    assert!(ctrl.preflight().is_err());
}

#[test]
fn fail_closed_detector_and_preference_file() {
    let tmp = support::TempDir::new("failclosed");
    assert!(!load_vpn_fail_closed(tmp.path()).unwrap());
    save_vpn_fail_closed(tmp.path(), true).unwrap();
    assert_eq!(
        std::fs::read(vpn_fail_closed_path(tmp.path())).unwrap(),
        b"1"
    );
    assert!(load_vpn_fail_closed(tmp.path()).unwrap());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(vpn_fail_closed_path(tmp.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    save_vpn_fail_closed(tmp.path(), false).unwrap();
    assert_eq!(
        std::fs::read(vpn_fail_closed_path(tmp.path())).unwrap(),
        b"0"
    );
    assert!(!load_vpn_fail_closed(tmp.path()).unwrap());

    assert!(
        validate_vpn_fail_closed(TargetOs::Linux, true)
            .unwrap_err()
            .contains("only on macOS")
    );
    assert!(validate_vpn_fail_closed(TargetOs::Linux, false).is_ok());
    assert!(VpnLossDetector::new(TargetOs::Linux, true, 3.0, 2).is_err());

    let mut d = VpnLossDetector::new(TargetOs::MacOs, true, 3.0, 2).unwrap();
    d.note_forwarder_started(100.0);
    assert_eq!(d.observe_own_tunnel(false, 102.9), FailClosedDecision::None);
    assert_eq!(
        d.observe_own_tunnel(false, 103.0),
        FailClosedDecision::WaitingForSecondCheck
    );
    assert_eq!(d.observe_own_tunnel(true, 103.05), FailClosedDecision::None);
    assert_eq!(
        d.observe_own_tunnel(false, 103.1),
        FailClosedDecision::WaitingForSecondCheck
    );
    let loss = d.observe_own_tunnel(false, 103.2);
    assert_eq!(
        loss,
        FailClosedDecision::ConfirmedLoss {
            warning: WARNING_FAIL_CLOSED_ACTIVE
        }
    );
    assert!(WARNING_FAIL_CLOSED_ACTIVE.contains("no all-traffic/DNS guarantee"));
    assert!(WARNING_FAIL_CLOSED_ACTIVE.contains("no protection if singctl stops"));
    assert!(d.protection_active());
    // loss reported once
    assert_eq!(d.observe_own_tunnel(false, 200.0), FailClosedDecision::None);
    // blocking tunnel disappearance reported once separately
    assert_eq!(d.observe_blocking_tun(true), FailClosedDecision::None);
    assert_eq!(
        d.observe_blocking_tun(false),
        FailClosedDecision::BlockingTunLost {
            warning: WARNING_BLOCKING_LOST
        }
    );
    assert!(WARNING_BLOCKING_LOST.contains("NOT protected"));
    assert!(!d.protection_active());
    assert_eq!(d.observe_blocking_tun(false), FailClosedDecision::None);

    // Disabled opt-in never confirms loss.
    let mut off = VpnLossDetector::new(TargetOs::MacOs, false, 3.0, 2).unwrap();
    off.note_forwarder_started(0.0);
    assert_eq!(
        off.observe_own_tunnel(false, 10.0),
        FailClosedDecision::None
    );
    assert_eq!(
        off.observe_own_tunnel(false, 11.0),
        FailClosedDecision::None
    );
    assert!(!off.protection_active());
}

#[test]
fn startup_manager_macos_mocked_lifecycle() {
    let tmp = support::TempDir::new("startup-mac");
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config = home.join(".config/singctl");
    let bin = tmp.join("app/singctl");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"bin").unwrap();
    let content = mac_launch_agent_content(&bin, &config).unwrap();
    assert!(content.contains(MAC_PLIST_MARKER));
    assert!(content.contains("<string>--daemon</string>"));
    assert!(content.contains("<key>RunAtLoad</key>"));
    assert!(content.contains("<key>SINGCTL_CONFIG_DIR</key>"));
    assert!(!content.contains("--vpn"));
    let runner = Arc::new(MockRunner::new());
    let mgr = StartupManager::new(runner.clone(), TargetOs::MacOs, &home, &config, 501);
    assert!(!mgr.status().unwrap().installed);
    // enable: bootout(ignore), bootstrap, print
    runner.push(1, "", "not loaded");
    runner.push_ok("");
    runner.push_ok("job state = running\n");
    let status = mgr.enable(&bin).unwrap();
    assert!(status.installed && status.managed);
    let path = mgr.unit_path();
    assert_eq!(
        path,
        home.join("Library/LaunchAgents/com.singctl.proxy.plist")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(MAC_PLIST_MARKER));
    let calls = runner.calls();
    assert_eq!(calls[0].program, "launchctl");
    assert_eq!(calls[0].args[0], "bootout");
    assert_eq!(calls[0].args[1], "gui/501/com.singctl.proxy");
    assert_eq!(calls[1].args[0], "bootstrap");
    assert_eq!(calls[1].args[1], "gui/501");
    assert_eq!(calls[1].args[2], path.to_string_lossy());
    assert_eq!(calls[2].args[0], "print");
    // idempotent enable allowed (managed file replaced)
    runner.push_ok("");
    runner.push_ok("");
    runner.push_ok("");
    mgr.enable(&bin).unwrap();
    // disable: bootout success
    runner.push_ok("");
    let st = mgr.disable().unwrap();
    assert!(!st.installed);
    assert!(!path.exists());
    assert_eq!(runner.calls().last().unwrap().args[0], "bootout");
    // disable again is a no-op
    let before = runner.calls().len();
    let st = mgr.disable().unwrap();
    assert!(!st.installed);
    assert_eq!(runner.calls().len(), before);
    // foreign file refused for overwrite and removal
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "foreign plist").unwrap();
    assert!(mgr.enable(&bin).unwrap_err().contains("unmanaged file"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "foreign plist");
    assert!(mgr.disable().unwrap_err().contains("unmanaged file"));
    assert!(path.exists());
    // failed bootstrap rolls back our new file
    std::fs::remove_file(&path).unwrap();
    runner.push_ok("");
    runner.push(5, "", "bootstrap failed");
    let err = mgr.enable(&bin).unwrap_err();
    assert!(err.contains("bootstrap failed"), "{err}");
    assert!(!path.exists());
}

#[test]
fn startup_manager_linux_mocked_lifecycle() {
    let tmp = support::TempDir::new("startup-linux");
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config = home.join(".config/singctl");
    let bin = tmp.join("bin/singctl");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"bin").unwrap();
    let unit = linux_systemd_unit_content(&bin, &config).unwrap();
    assert!(unit.contains(LINUX_UNIT_MARKER));
    assert!(unit.contains(&format!("ExecStart={} --daemon", bin.display())));
    assert!(!unit.contains("--vpn"));
    let runner = Arc::new(MockRunner::new());
    let mgr = StartupManager::new(runner.clone(), TargetOs::Linux, &home, &config, 1000);
    assert_eq!(
        mgr.unit_path(),
        home.join(".config/systemd/user").join(LINUX_UNIT_NAME)
    );
    runner.push_ok("");
    runner.push_ok("");
    runner.push_ok("enabled\n");
    let st = mgr.enable(&bin).unwrap();
    assert!(st.installed && st.managed);
    let calls = runner.calls();
    assert!(calls[0].args.contains(&"daemon-reload".to_string()));
    assert!(calls[1].args.contains(&"enable".to_string()));
    assert!(calls[1].args.contains(&"--now".to_string()));
    assert_eq!(calls[2].args.last().unwrap(), LINUX_UNIT_NAME);
    // disable success
    runner.push_ok("");
    runner.push_ok("");
    let st = mgr.disable().unwrap();
    assert!(!st.installed);
    assert!(!mgr.unit_path().exists());
    // enable rollback when is-enabled does not confirm
    runner.push_ok("");
    runner.push_ok("");
    runner.push_ok("disabled\n");
    let err = mgr.enable(&bin).unwrap_err();
    assert!(err.contains("did not confirm enabled state"), "{err}");
    assert!(!mgr.unit_path().exists());
    // disable failure where unit remains enabled: error and file kept
    runner.push_ok("");
    runner.push_ok("");
    runner.push_ok("enabled\n");
    mgr.enable(&bin).unwrap();
    runner.push(1, "", "disable failed");
    runner.push_ok("enabled\n");
    let err = mgr.disable().unwrap_err();
    assert!(err.contains("disable failed"), "{err}");
    assert!(mgr.unit_path().exists());
    // disable failure but unit already disabled: removal proceeds
    runner.push(1, "", "already disabled");
    runner.push_ok("disabled\n");
    runner.push_ok("");
    mgr.disable().unwrap();
    assert!(!mgr.unit_path().exists());
    // foreign file refused
    std::fs::create_dir_all(mgr.unit_path().parent().unwrap()).unwrap();
    std::fs::write(mgr.unit_path(), "foreign unit").unwrap();
    assert!(mgr.enable(&bin).unwrap_err().contains("unmanaged file"));
    assert!(mgr.disable().unwrap_err().contains("unmanaged file"));
    std::fs::remove_file(mgr.unit_path()).unwrap();
}

#[test]
fn platform_shutdown_restore_cleans_proxy_dns_and_extension_targets() {
    let tmp = support::TempDir::new("shutdown");
    let backend = Arc::new(support::FakeSysBackend::new());
    let orig = singctl_platform::sysproxy::ProxyState {
        auto_proxy_enabled: false,
        auto_proxy_url: String::new(),
        web_proxy_enabled: false,
        secure_web_proxy_enabled: false,
        bypass_domains: vec![],
    };
    backend.set_remote("Wi-Fi", orig.clone());
    let ext = Arc::new(support::FakeExtension::enabled());
    let runner = Arc::new(MockRunner::new());
    let dns = Arc::new(support::FakeDnsBackend::new());
    dns.set("Wi-Fi", &["192.168.1.1"]);
    let source = Arc::new(support::StaticNetworkSource::new(support::sample_snapshot(
        "en0",
        tun_ifaces(),
    )));
    let vpn = Arc::new(VpnOsController::new(
        runner.clone(),
        TargetOs::MacOs,
        dns.clone(),
        source,
        tmp.path(),
    ));
    let platform = Platform::new(
        tmp.path(),
        PlatformDeps {
            os: TargetOs::MacOs,
            backend: backend.clone(),
            port_diag: None,
            extension: ext.clone(),
            provider: Arc::new(support::FakeProcProvider::new()),
            launcher: Arc::new(support::FakeLauncher::new()),
            signals: Arc::new(support::FakeSignals::default()),
            proxy: ProxyEndpoints::default(),
            launch_user: None,
            vpn: Some(vpn.clone()),
        },
    )
    .unwrap();
    platform
        .handle(
            "SYSPROXY-SET",
            r#"{"mode":"include","proxy":["example.com"]}"#,
        )
        .unwrap();
    assert!(backend.get("Wi-Fi").auto_proxy_enabled);
    vpn.apply_dns("Wi-Fi", vec!["1.1.1.1".into()]).unwrap();
    assert_eq!(dns.get("Wi-Fi").servers, vec!["1.1.1.1"]);
    // Simulate an enabled extension target set during shutdown cleanup.
    ext.set_targets(&["com.x".into()], "127.0.0.1", 1080)
        .unwrap();
    runner.push_ok("");
    let report = platform.shutdown_restore();
    assert!(report.sysproxy_restored, "{:?}", report.errors);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(backend.get("Wi-Fi"), orig);
    let vr = report.vpn.unwrap();
    assert!(vr.dns_restored);
    assert_eq!(vr.tuns_destroyed, vec!["utun7"]);
    assert_eq!(dns.get("Wi-Fi").servers, vec!["192.168.1.1"]);
    assert!(ext.targets.lock().unwrap().is_empty());
    let status = platform.handle("SYSPROXY-STATUS", "").unwrap();
    assert!(status.contains("\"mode\":\"off\""));
}

#[test]
fn startup_packaging_verification_rejects_unsafe_or_malformed_units() {
    use singctl_platform::startup::{verify_linux_unit_content, verify_mac_launch_agent_content};
    let tmp = support::TempDir::new("startup-verify");
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let bin = home.join("my apps/singctl");
    let config = home.join(".config/singctl");
    std::fs::create_dir_all(&config).unwrap();

    let mac = mac_launch_agent_content(&bin, &config).unwrap();
    verify_mac_launch_agent_content(&mac, &bin, &config).unwrap();
    let bad_vpn = mac.replace("<string>--daemon</string>", "<string>--vpn</string>");
    assert!(verify_mac_launch_agent_content(&bad_vpn, &bin, &config).is_err());
    let bad_keep = mac.replace(
        "<key>KeepAlive</key>\n<true/>",
        "<key>KeepAlive</key>\n<false/>",
    );
    assert_ne!(bad_keep, mac);
    assert!(verify_mac_launch_agent_content(&bad_keep, &bin, &config).is_err());
    let bad_cfg = mac.replace(&config.to_string_lossy().to_string(), "/tmp/other-config");
    assert!(verify_mac_launch_agent_content(&bad_cfg, &bin, &config).is_err());
    let missing_marker = mac.replace(MAC_PLIST_MARKER, "<!-- foreign -->");
    assert!(verify_mac_launch_agent_content(&missing_marker, &bin, &config).is_err());
    assert!(verify_mac_launch_agent_content("not a plist", &bin, &config).is_err());

    let unit = linux_systemd_unit_content(&bin, &config).unwrap();
    verify_linux_unit_content(&unit, &bin, &config).unwrap();
    let bad_vpn = unit.replace(" --daemon", " --vpn");
    assert!(verify_linux_unit_content(&bad_vpn, &bin, &config).is_err());
    let duplicate = unit.replace("[Install]", "ExecStart=/bin/sh\n[Install]");
    assert_ne!(duplicate, unit);
    assert!(verify_linux_unit_content(&duplicate, &bin, &config).is_err());
    let wrong_daemon = unit.replace(" --daemon", " gui");
    assert!(verify_linux_unit_content(&wrong_daemon, &bin, &config).is_err());
    let missing_marker = unit.replace(LINUX_UNIT_MARKER, "# foreign");
    assert!(verify_linux_unit_content(&missing_marker, &bin, &config).is_err());
    let wrong_env = unit.replace(
        &format!("SINGCTL_CONFIG_DIR={}", {
            if config.to_string_lossy().contains(' ') {
                format!("\"{}\"", config.display())
            } else {
                config.to_string_lossy().into_owned()
            }
        }),
        "SINGCTL_CONFIG_DIR=/tmp/other",
    );
    assert!(verify_linux_unit_content(&wrong_env, &bin, &config).is_err());
    // Paths with spaces round-trip through systemd quoting and verification.
    assert!(
        unit.contains("\"") || unit.contains("ExecStart=/"),
        "{unit}"
    );
}

#[test]
fn startup_manager_verify_and_symlinked_home_parent_refusal() {
    let tmp = support::TempDir::new("startup-safe");
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config = home.join(".config/singctl");
    let bin = tmp.join("bin/singctl");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"bin").unwrap();
    let runner = Arc::new(MockRunner::new());
    let linux = StartupManager::new(runner.clone(), TargetOs::Linux, &home, &config, 1000);
    runner.push_ok("");
    runner.push_ok("");
    runner.push_ok("enabled\n");
    linux.enable(&bin).unwrap();
    linux.verify(&bin).unwrap();
    let unit_path = linux.unit_path();
    let original = std::fs::read_to_string(&unit_path).unwrap();
    // Editing installed managed unit so ExecStart changes is detected.
    std::fs::write(&unit_path, original.replace(" --daemon", " gui")).unwrap();
    assert!(linux.verify(&bin).unwrap_err().contains("ExecStart"));
    std::fs::write(&unit_path, &original).unwrap();

    // Symlinked parent directory under home refused before creating unit.
    let outside = tmp.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let home2 = tmp.join("home2");
    std::fs::create_dir_all(&home2).unwrap();
    std::os::unix::fs::symlink(&outside, home2.join(".config")).unwrap();
    let cfg2 = home2.join(".config/singctl");
    let mgr = StartupManager::new(
        Arc::new(MockRunner::new()),
        TargetOs::Linux,
        &home2,
        &cfg2,
        1000,
    );
    let err = mgr.enable(&bin).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert!(outside.read_dir().unwrap().next().is_none());

    // Symlinked final unit file is rejected for overwrite/removal.
    let target = tmp.join("foreign-unit");
    std::fs::write(&target, "# singctl user unit (managed); do not edit\n").unwrap();
    let home3 = tmp.join("home3");
    let cfg3 = home3.join(".config/singctl");
    std::fs::create_dir_all(home3.join(".config/systemd/user")).unwrap();
    std::os::unix::fs::symlink(
        &target,
        home3.join(".config/systemd/user/com.singctl.proxy.service"),
    )
    .unwrap();
    let mgr3 = StartupManager::new(
        Arc::new(MockRunner::new()),
        TargetOs::Linux,
        &home3,
        &cfg3,
        1000,
    );
    let err = mgr3.enable(&bin).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    assert!(target.exists());
}
