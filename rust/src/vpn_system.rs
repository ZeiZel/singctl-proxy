//! Production TUN device provider and OS route/DNS adapter.
//!
//! The data plane never shells out: TUN packets are handled by `tun-rs` +
//! `netstack-smoltcp` in-process. Route/interface mutations are injected via
//! [`VpnOs`] and use the platform crate's audited `CommandRunner` seam plus
//! the platform VPN preflight/journal/DNS guard. Tests never instantiate this
//! module's OS adapter; they inject a fake `VpnOs`/`TunProvider`.

use std::future::Future;
use std::io;
#[cfg(any(feature = "platform", test))]
use std::net::IpAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use crate::vpn::{
    CreatedTun, TunDevice, TunProvider, VPN_UNAVAILABLE_PREFIX, VpnDeps, VpnDeviceConfig,
};
#[cfg(feature = "platform")]
use crate::vpn::{DEFAULT_DNS_UPSTREAM, VpnCleanupReport, VpnOs, VpnOsPreflight};
#[cfg(any(feature = "platform", test))]
use crate::vpn::{RoutePlan, VpnRoute};

struct TunRsDevice {
    dev: tun_rs::AsyncDevice,
}

impl TunDevice for TunRsDevice {
    fn read_packet(&self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + '_>> {
        Box::pin(async move {
            let mut buf = vec![0u8; 65536];
            let n = self.dev.recv(&mut buf).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TUN device closed",
                ));
            }
            buf.truncate(n);
            Ok(buf)
        })
    }

    fn write_packet(
        &self,
        packet: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let n = self.dev.send(&packet).await?;
            if n != packet.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("short TUN packet write: {n}/{}", packet.len()),
                ));
            }
            Ok(())
        })
    }
}

pub(crate) fn ensure_tun_allowed() -> Result<(), String> {
    if std::env::var("SINGCTL_DISABLE_TUN").ok().as_deref() == Some("1") {
        return Err(format!(
            "{}: TUN creation disabled by SINGCTL_DISABLE_TUN=1 (fail closed; tests never create real TUN devices)",
            VPN_UNAVAILABLE_PREFIX
        ));
    }
    #[cfg(target_os = "macos")]
    {
        if unsafe { libc::geteuid() } != 0 {
            return Err(format!(
                "{}: macOS TUN/route setup requires root privileges; refusing unprivileged VPN start (no sudo escalation)",
                VPN_UNAVAILABLE_PREFIX
            ));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if !linux_has_tun_privilege() {
            return Err(format!(
                "{}: Linux TUN/route setup requires root or CAP_NET_ADMIN; refusing unprivileged VPN start (no sudo escalation)",
                VPN_UNAVAILABLE_PREFIX
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn linux_has_tun_privilege() -> bool {
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }
    // CAP_NET_ADMIN is bit 12 in the effective capability mask. Reading the
    // process's own status is a privilege probe, never credential material.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|line| {
                line.strip_prefix("CapEff:")
                    .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
            })
        })
        .map(|caps| caps & (1u64 << 12) != 0)
        .unwrap_or(false)
}

/// Production `tun-rs` device provider. Never used by tests (they inject a
/// fake provider and also set `SINGCTL_DISABLE_TUN=1` for CLI child tests).
pub struct TunRsProvider;

impl TunProvider for TunRsProvider {
    fn create(&self, config: &VpnDeviceConfig) -> Result<CreatedTun, String> {
        ensure_tun_allowed()?;
        let v4: std::net::Ipv4Addr = config
            .ipv4
            .parse()
            .map_err(|e| format!("VPN: invalid TUN IPv4 {:?}: {e}", config.ipv4))?;
        let v6: std::net::Ipv6Addr = config
            .ipv6
            .parse()
            .map_err(|e| format!("VPN: invalid TUN IPv6: {e}"))?;
        let peer: std::net::Ipv4Addr = "198.18.0.2".parse().unwrap();
        let mut builder = tun_rs::DeviceBuilder::new()
            .ipv4(v4, 30u8, Some(peer))
            .ipv6(v6, 64u8)
            .mtu(config.mtu);
        #[cfg(target_os = "linux")]
        {
            builder = builder
                .name(if config.blocking {
                    "singctl1"
                } else {
                    "singctl0"
                })
                .with(|b| {
                    b.packet_information(false);
                });
        }
        #[cfg(target_os = "macos")]
        {
            builder = builder.with(|b| {
                b.associate_route(false);
                b.packet_information(false);
            });
        }
        let dev = builder
            .build_async()
            .map_err(|e| format!("{VPN_UNAVAILABLE_PREFIX}: create TUN device failed: {e}"))?;
        let name = dev
            .name()
            .map_err(|e| format!("{VPN_UNAVAILABLE_PREFIX}: TUN name query failed: {e}"))?;
        let device: Arc<dyn TunDevice> = Arc::new(TunRsDevice { dev });
        Ok(CreatedTun { name, device })
    }
}

#[cfg(any(feature = "platform", test))]
fn v6_is_link_local(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
}

#[cfg(feature = "platform")]
mod system_os {
    use super::*;
    use singctl_platform::netstate::{TargetOs, parse_ip_route_defaults, parse_netstat_defaults};
    use singctl_platform::osrun::{CommandRunner, SystemRunner};
    use singctl_platform::vpn::VpnOsController;

    struct SysCmd {
        program: String,
        args: Vec<String>,
    }

    fn parse_gateway(s: &str) -> Option<IpAddr> {
        s.split('%').next()?.parse::<IpAddr>().ok()
    }

    pub struct SystemVpnOs {
        controller: Arc<VpnOsController>,
        runner: Arc<dyn CommandRunner>,
        os: TargetOs,
    }

    impl SystemVpnOs {
        pub fn new(config_dir: &Path) -> Result<Self, String> {
            let controller = crate::integrations::platform_vpn_controller(config_dir)?;
            let os = TargetOs::current()?;
            let runner: Arc<dyn CommandRunner> = Arc::new(SystemRunner::new());
            Ok(Self {
                controller,
                runner,
                os,
            })
        }

        fn run_cmd(&self, cmd: &SysCmd) -> Result<(), (i32, String, String)> {
            match self.runner.run(&cmd.program, &cmd.args, None) {
                Ok(out) if out.success() => Ok(()),
                Ok(out) => Err((out.status, out.stdout, out.stderr)),
                Err(e) => Err((-1, String::new(), e)),
            }
        }

        fn default_gateway(&self, physical: &str, v6: bool) -> Option<IpAddr> {
            let physical = physical.to_string();
            match self.os {
                TargetOs::MacOs => {
                    let family = if v6 { "inet6" } else { "inet" };
                    let args: Vec<String> =
                        vec!["-rn".to_string(), "-f".to_string(), family.to_string()];
                    let out = self.runner.run("netstat", &args, None).ok()?;
                    if !out.success() {
                        return None;
                    }
                    parse_netstat_defaults(&out.stdout)
                        .into_iter()
                        .find(|r| r.iface == physical && parse_gateway(&r.gateway).is_some())
                        .and_then(|r| parse_gateway(&r.gateway))
                }
                TargetOs::Linux => {
                    let args: Vec<String> = if v6 {
                        vec!["-6".into(), "route".into(), "show".into(), "default".into()]
                    } else {
                        vec!["route".into(), "show".into(), "default".into()]
                    };
                    let out = self.runner.run("ip", &args, None).ok()?;
                    if !out.success() {
                        return None;
                    }
                    parse_ip_route_defaults(&out.stdout)
                        .into_iter()
                        .find(|r| r.iface == physical && parse_gateway(&r.gateway).is_some())
                        .and_then(|r| parse_gateway(&r.gateway))
                }
            }
        }

        fn route_cmd(&self, plan: &RoutePlan, route: &VpnRoute, add: bool) -> SysCmd {
            let verb = if add { "add" } else { "delete" };
            match self.os {
                TargetOs::MacOs => {
                    let mut args: Vec<String> = vec!["-n".into(), verb.into()];
                    match route {
                        VpnRoute::BypassIp(ip) => {
                            if ip.is_ipv6() {
                                args.push("-inet6".into());
                            }
                            args.push("-host".into());
                            args.push(ip.to_string());
                            let gw = if ip.is_ipv4() {
                                plan.gateway_v4
                            } else {
                                plan.gateway_v6
                            };
                            if let Some(gw) = gw {
                                let gw_s = if ip.is_ipv6() && v6_is_link_local(gw) {
                                    if let IpAddr::V6(v6) = gw {
                                        format!("{v6}%{}", plan.physical_iface)
                                    } else {
                                        gw.to_string()
                                    }
                                } else {
                                    gw.to_string()
                                };
                                args.push(gw_s);
                            } else {
                                args.push("-interface".into());
                                args.push(plan.physical_iface.clone());
                            }
                        }
                        VpnRoute::TunnelV4Low | VpnRoute::TunnelV4High => {
                            let dest = if matches!(route, VpnRoute::TunnelV4Low) {
                                "0.0.0.0/1"
                            } else {
                                "128.0.0.0/1"
                            };
                            args.extend(["-net".into(), dest.into()]);
                            args.extend(["-interface".into(), plan.tun_name.clone()]);
                        }
                        VpnRoute::TunnelV6Low | VpnRoute::TunnelV6High => {
                            let dest = if matches!(route, VpnRoute::TunnelV6Low) {
                                "::/1"
                            } else {
                                "8000::/1"
                            };
                            args.extend(["-inet6".into(), "-net".into(), dest.into()]);
                            args.extend(["-interface".into(), plan.tun_name.clone()]);
                        }
                    }
                    SysCmd {
                        program: "/sbin/route".into(),
                        args,
                    }
                }
                TargetOs::Linux => {
                    let v6 = matches!(
                        route,
                        VpnRoute::TunnelV6Low
                            | VpnRoute::TunnelV6High
                            | VpnRoute::BypassIp(IpAddr::V6(_))
                    );
                    let mut args: Vec<String> = Vec::new();
                    if v6 {
                        args.push("-6".into());
                    }
                    args.push("route".into());
                    args.push(verb.into());
                    match route {
                        VpnRoute::BypassIp(ip) => {
                            if ip.is_ipv6() {
                                args.push(format!("{ip}/128"));
                            } else {
                                args.push(format!("{ip}/32"));
                            }
                            let gw = if ip.is_ipv4() {
                                plan.gateway_v4
                            } else {
                                plan.gateway_v6
                            };
                            if let Some(gw) = gw {
                                args.push("via".into());
                                args.push(gw.to_string());
                            }
                            args.push("dev".into());
                            args.push(plan.physical_iface.clone());
                        }
                        VpnRoute::TunnelV4Low | VpnRoute::TunnelV4High => {
                            let dest = if matches!(route, VpnRoute::TunnelV4Low) {
                                "0.0.0.0/1"
                            } else {
                                "128.0.0.0/1"
                            };
                            args.extend([dest.into(), "dev".into(), plan.tun_name.clone()]);
                        }
                        VpnRoute::TunnelV6Low | VpnRoute::TunnelV6High => {
                            let dest = if matches!(route, VpnRoute::TunnelV6Low) {
                                "::/1"
                            } else {
                                "8000::/1"
                            };
                            args.extend([dest.into(), "dev".into(), plan.tun_name.clone()]);
                        }
                    }
                    SysCmd {
                        program: "ip".into(),
                        args,
                    }
                }
            }
        }

        fn route_list(plan: &RoutePlan) -> Vec<VpnRoute> {
            let mut out = Vec::new();
            for ip in &plan.bypass_ips {
                if ip.is_ipv6() && !plan.enable_ipv6 {
                    continue;
                }
                let r = VpnRoute::BypassIp(*ip);
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            out.push(VpnRoute::TunnelV4Low);
            out.push(VpnRoute::TunnelV4High);
            if plan.enable_ipv6 {
                out.push(VpnRoute::TunnelV6Low);
                out.push(VpnRoute::TunnelV6High);
            }
            out
        }

        fn rollback_added(&self, plan: &RoutePlan, added: &[VpnRoute]) -> Vec<String> {
            let mut errors = Vec::new();
            for route in added.iter().rev() {
                let cmd = self.route_cmd(plan, route, false);
                if let Err((_, _stdout, stderr)) = self.run_cmd(&cmd) {
                    let lower = stderr.to_ascii_lowercase();
                    let already_gone = lower.contains("not in table")
                        || lower.contains("no such process")
                        || lower.contains("no such file");
                    if !already_gone {
                        errors.push(format!(
                            "{} {}: {}",
                            cmd.program,
                            cmd.args.join(" "),
                            stderr.trim()
                        ));
                    }
                }
            }
            errors
        }
    }

    impl VpnOs for SystemVpnOs {
        fn preflight(&self) -> Result<VpnOsPreflight, String> {
            let pre = self.controller.preflight()?;
            let gw4 = self.default_gateway(&pre.physical_iface, false);
            let gw6 = self.default_gateway(&pre.physical_iface, true);
            Ok(VpnOsPreflight {
                physical_iface: pre.physical_iface,
                gateway_v4: gw4,
                gateway_v6: gw6,
                pending_dns_restore: pre.pending_dns_restore,
                orphan_cleanup_commands: pre.orphan_cleanup_commands,
            })
        }

        fn cleanup_orphans(&self) -> Result<Vec<String>, String> {
            let r = self.controller.cleanup_orphan_tuns()?;
            Ok(r.destroyed)
        }

        fn restore_pending_dns(&self) -> Result<bool, String> {
            Ok(self.controller.restore_dns()?.is_some())
        }

        fn apply_route_transaction(
            &self,
            plan: &RoutePlan,
        ) -> Result<crate::vpn::AppliedRoutes, String> {
            let mut added: Vec<VpnRoute> = Vec::new();
            for route in Self::route_list(plan) {
                let cmd = self.route_cmd(plan, &route, true);
                if let Err((status, stdout, stderr)) = self.run_cmd(&cmd) {
                    let rollback_errors = self.rollback_added(plan, &added);
                    let mut msg = format!(
                        "route add failed (exit {status}): {} {}: {} {}",
                        cmd.program,
                        cmd.args.join(" "),
                        stdout.trim(),
                        stderr.trim()
                    );
                    if !rollback_errors.is_empty() {
                        msg.push_str(&format!(
                            "; ROLLBACK FAILED: {}",
                            rollback_errors.join("; ")
                        ));
                    } else {
                        msg.push_str("; partial routes rolled back");
                    }
                    return Err(msg);
                }
                added.push(route);
            }
            Ok(crate::vpn::AppliedRoutes {
                tun_name: plan.tun_name.clone(),
                added,
            })
        }

        fn rollback_routes(
            &self,
            plan: &RoutePlan,
            applied: &crate::vpn::AppliedRoutes,
        ) -> Result<(), String> {
            let errors = self.rollback_added(plan, &applied.added);
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }

        fn shutdown_cleanup(&self) -> Result<VpnCleanupReport, String> {
            let r = self.controller.shutdown_cleanup();
            Ok(VpnCleanupReport {
                restored_dns: r.dns_restored,
                destroyed_tuns: r.tuns_destroyed,
                errors: r.errors,
            })
        }

        fn tunnel_present(&self, tun_name: &str) -> Result<bool, String> {
            let cmd = match self.os {
                TargetOs::MacOs => SysCmd {
                    program: "ifconfig".into(),
                    args: vec![tun_name.to_string()],
                },
                TargetOs::Linux => SysCmd {
                    program: "ip".into(),
                    args: vec![
                        "link".into(),
                        "show".into(),
                        "dev".into(),
                        tun_name.to_string(),
                    ],
                },
            };
            Ok(self.run_cmd(&cmd).is_ok())
        }
    }
}

#[cfg(feature = "platform")]
pub use system_os::SystemVpnOs;

pub fn default_vpn_deps(config_dir: &Path) -> Result<VpnDeps, String> {
    ensure_tun_allowed()?;
    #[cfg(feature = "platform")]
    {
        let os: Arc<dyn VpnOs> = Arc::new(SystemVpnOs::new(config_dir)?);
        let dns_upstream = DEFAULT_DNS_UPSTREAM
            .parse::<IpAddr>()
            .map_err(|e| format!("VPN default DNS upstream invalid: {e}"))?;
        Ok(VpnDeps {
            os,
            tun: Arc::new(TunRsProvider),
            dns_upstream,
        })
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = config_dir;
        Err(format!(
            "{}: this build does not link singctl-platform, so VPN preflight/routing/journal setup is unavailable (fail closed)",
            VPN_UNAVAILABLE_PREFIX
        ))
    }
}

/// Pure command builder exposed for unit tests of both target OS layouts.
#[cfg(test)]
pub(crate) fn route_command_for_test(
    os_is_macos: bool,
    plan: &RoutePlan,
    route: &VpnRoute,
    add: bool,
) -> Result<Vec<String>, String> {
    let v6 = matches!(
        route,
        VpnRoute::TunnelV6Low | VpnRoute::TunnelV6High | VpnRoute::BypassIp(IpAddr::V6(_))
    );
    let verb = if add { "add" } else { "delete" };
    if os_is_macos {
        let mut args: Vec<String> = vec!["-n".into(), verb.into()];
        match route {
            VpnRoute::BypassIp(ip) => {
                if ip.is_ipv6() {
                    args.push("-inet6".into());
                }
                args.push("-host".into());
                args.push(ip.to_string());
                let gw = if ip.is_ipv4() {
                    plan.gateway_v4
                } else {
                    plan.gateway_v6
                };
                if let Some(gw) = gw {
                    let mut gw_s = gw.to_string();
                    if ip.is_ipv6()
                        && v6_is_link_local(gw)
                        && let IpAddr::V6(v6) = gw
                    {
                        gw_s = format!("{v6}%{}", plan.physical_iface);
                    }
                    args.push(gw_s);
                } else {
                    args.extend(["-interface".into(), plan.physical_iface.clone()]);
                }
            }
            VpnRoute::TunnelV4Low | VpnRoute::TunnelV4High => {
                let dest = if matches!(route, VpnRoute::TunnelV4Low) {
                    "0.0.0.0/1"
                } else {
                    "128.0.0.0/1"
                };
                args.extend(["-net".into(), dest.into()]);
                args.extend(["-interface".into(), plan.tun_name.clone()]);
            }
            VpnRoute::TunnelV6Low | VpnRoute::TunnelV6High => {
                let dest = if matches!(route, VpnRoute::TunnelV6Low) {
                    "::/1"
                } else {
                    "8000::/1"
                };
                args.extend(["-inet6".into(), "-net".into(), dest.into()]);
                args.extend(["-interface".into(), plan.tun_name.clone()]);
            }
        }
        return Ok(args);
    }
    let mut args: Vec<String> = Vec::new();
    if v6 {
        args.push("-6".into());
    }
    args.push("route".into());
    args.push(verb.into());
    match route {
        VpnRoute::BypassIp(ip) => {
            if ip.is_ipv6() {
                args.push(format!("{ip}/128"));
            } else {
                args.push(format!("{ip}/32"));
            }
            let gw = if ip.is_ipv4() {
                plan.gateway_v4
            } else {
                plan.gateway_v6
            };
            if let Some(gw) = gw {
                args.extend(["via".into(), gw.to_string()]);
            }
            args.extend(["dev".into(), plan.physical_iface.clone()]);
        }
        VpnRoute::TunnelV4Low | VpnRoute::TunnelV4High => {
            let dest = if matches!(route, VpnRoute::TunnelV4Low) {
                "0.0.0.0/1"
            } else {
                "128.0.0.0/1"
            };
            args.extend([dest.into(), "dev".into(), plan.tun_name.clone()]);
        }
        VpnRoute::TunnelV6Low | VpnRoute::TunnelV6High => {
            let dest = if matches!(route, VpnRoute::TunnelV6Low) {
                "::/1"
            } else {
                "8000::/1"
            };
            args.extend([dest.into(), "dev".into(), plan.tun_name.clone()]);
        }
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> RoutePlan {
        RoutePlan {
            tun_name: "utun9".into(),
            physical_iface: "en0".into(),
            gateway_v4: Some("192.168.1.1".parse().unwrap()),
            gateway_v6: None,
            bypass_ips: vec![
                "198.51.100.7".parse().unwrap(),
                "2001:db8::7".parse().unwrap(),
            ],
            enable_ipv6: true,
        }
    }

    #[test]
    fn mac_route_commands_use_split_routes_and_egress_bypass() {
        let p = plan();
        let low = route_command_for_test(true, &p, &VpnRoute::TunnelV4Low, true).unwrap();
        assert_eq!(
            low,
            vec!["-n", "add", "-net", "0.0.0.0/1", "-interface", "utun9"]
        );
        let v6 = route_command_for_test(true, &p, &VpnRoute::TunnelV6High, true).unwrap();
        assert_eq!(
            v6,
            vec![
                "-n",
                "add",
                "-inet6",
                "-net",
                "8000::/1",
                "-interface",
                "utun9"
            ]
        );
        let bypass = route_command_for_test(
            true,
            &p,
            &VpnRoute::BypassIp("198.51.100.7".parse().unwrap()),
            true,
        )
        .unwrap();
        assert_eq!(
            bypass,
            vec!["-n", "add", "-host", "198.51.100.7", "192.168.1.1"]
        );
        let del = route_command_for_test(true, &p, &VpnRoute::TunnelV4Low, false).unwrap();
        assert_eq!(del[1], "delete");
    }

    #[test]
    fn linux_route_commands_use_split_routes_and_egress_bypass() {
        let p = plan();
        let low = route_command_for_test(false, &p, &VpnRoute::TunnelV4Low, true).unwrap();
        assert_eq!(low, vec!["route", "add", "0.0.0.0/1", "dev", "utun9"]);
        let v6 = route_command_for_test(false, &p, &VpnRoute::TunnelV6Low, true).unwrap();
        assert_eq!(v6, vec!["-6", "route", "add", "::/1", "dev", "utun9"]);
        let bypass = route_command_for_test(
            false,
            &p,
            &VpnRoute::BypassIp("198.51.100.7".parse().unwrap()),
            true,
        )
        .unwrap();
        assert_eq!(
            bypass,
            vec![
                "route",
                "add",
                "198.51.100.7/32",
                "via",
                "192.168.1.1",
                "dev",
                "en0"
            ]
        );
        let v6bypass = route_command_for_test(
            false,
            &p,
            &VpnRoute::BypassIp("2001:db8::7".parse().unwrap()),
            true,
        )
        .unwrap();
        assert_eq!(
            v6bypass,
            vec!["-6", "route", "add", "2001:db8::7/128", "dev", "en0"]
        );
    }
}
