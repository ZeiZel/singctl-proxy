use crate::dns::{DnsApplyReport, DnsBackend, DnsGuard, DnsRestoreReport};
use crate::files::{FILE_MODE, MAX_STATE_BYTES, atomic_write, ensure_private_dir, read_limited};
use crate::netmon::NetworkChange;
use crate::netstate::{NetworkSnapshot, NetworkSnapshotSource, TargetOs, cleanup_commands};
use crate::osrun::CommandRunner;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const WARNING_FAIL_CLOSED_ACTIVE: &str = "VPN tunnel lost — best-effort emergency blocking TUN is active. Only packets reaching it are rejected; no all-traffic/DNS guarantee and no protection if singctl stops. Retry VPN or switch Off.";
pub const WARNING_BLOCKING_LOST: &str = "Emergency blocking TUN disappeared — traffic is NOT protected. Best-effort blocking ended. Retry VPN or switch Off.";

pub fn flush_dns_cache(runner: &dyn CommandRunner, os: TargetOs) -> Result<(), String> {
    let commands: &[(&str, &[&str])] = match os {
        TargetOs::MacOs => &[
            ("dscacheutil", &["-flushcache"]),
            ("killall", &["-HUP", "mDNSResponder"]),
        ],
        TargetOs::Linux => &[("resolvectl", &["flush-caches"])],
    };
    for (program, args) in commands {
        let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = runner.run(program, &argv, None)?;
        if !out.success() {
            return Err(format!(
                "vpn: flush DNS cache via {program} {} failed (exit {}): {}",
                args.join(" "),
                out.status,
                out.stderr.trim()
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VpnPreflight {
    pub network: NetworkSnapshot,
    pub physical_iface: String,
    pub pending_dns_restore: bool,
    pub orphan_cleanup_commands: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TunCleanupReport {
    pub inspected: bool,
    pub destroyed: Vec<String>,
    pub commands: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VpnShutdownReport {
    pub dns_restored: bool,
    pub tuns_destroyed: Vec<String>,
    pub errors: Vec<String>,
}

pub struct VpnOsController {
    runner: Arc<dyn CommandRunner>,
    os: TargetOs,
    dns: DnsGuard,
    source: Arc<dyn NetworkSnapshotSource>,
}

impl VpnOsController {
    pub fn new(
        runner: Arc<dyn CommandRunner>,
        os: TargetOs,
        dns_backend: Arc<dyn DnsBackend>,
        source: Arc<dyn NetworkSnapshotSource>,
        config_dir: impl Into<PathBuf>,
    ) -> Self {
        let config_dir = config_dir.into();
        Self {
            runner,
            os,
            dns: DnsGuard::new(dns_backend, config_dir),
            source,
        }
    }

    pub fn platform(&self) -> TargetOs {
        self.os
    }

    pub fn dns_guard(&self) -> &DnsGuard {
        &self.dns
    }

    /// Read-only preflight before starting TUN VPN: capture physical egress,
    /// surface any pending DNS rollback and the strictly-owned orphan cleanup
    /// commands. Does not mutate OS state.
    pub fn preflight(&self) -> Result<VpnPreflight, String> {
        let snapshot = self.source.snapshot()?;
        if snapshot.physical_iface.trim().is_empty() {
            return Err(
                "vpn: no physical egress interface detected — refusing to start TUN VPN without a non-tunnel default route"
                    .to_string(),
            );
        }
        let pending_dns_restore = self.dns.pending()?;
        let orphan_cleanup_commands = cleanup_commands(&snapshot.interfaces, self.os);
        Ok(VpnPreflight {
            physical_iface: snapshot.physical_iface.clone(),
            network: snapshot,
            pending_dns_restore,
            orphan_cleanup_commands,
        })
    }

    pub fn apply_dns(&self, target: &str, servers: Vec<String>) -> Result<DnsApplyReport, String> {
        self.dns.apply(target, servers)
    }

    pub fn restore_dns(&self) -> Result<Option<DnsRestoreReport>, String> {
        self.dns.restore_pending()
    }

    /// Destroy at most one unambiguously owned leaked TUN device. Never touches
    /// foreign tunnels or global/scoped routes. Reports inspected=true with an
    /// empty destroyed list when no safe candidate exists.
    pub fn cleanup_orphan_tuns(&self) -> Result<TunCleanupReport, String> {
        let snapshot = self.source.snapshot()?;
        let commands = cleanup_commands(&snapshot.interfaces, self.os);
        let mut destroyed = Vec::new();
        for cmd in &commands {
            let Some((program, args)) = cmd.split_first() else {
                continue;
            };
            let out = self.runner.run(program, args, None)?;
            if !out.success() {
                return Err(format!(
                    "vpn: cleanup owned TUN via {program} {} failed (exit {}): {}",
                    args.join(" "),
                    out.status,
                    out.stderr.trim()
                ));
            }
            let dev_idx = match self.os {
                TargetOs::MacOs => 1,
                TargetOs::Linux => 4,
            };
            if let Some(dev) = cmd.get(dev_idx) {
                destroyed.push(dev.clone());
            }
        }
        Ok(TunCleanupReport {
            inspected: true,
            destroyed,
            commands,
        })
    }

    /// Integration hook for a detected network change/wake. Flushes the OS DNS
    /// cache (when requested by the reset plan) and returns the plan the
    /// network engine must apply: drop connections/pools/path caches, recreate
    /// or revalidate the local PAC URL and recompute the physical interface.
    pub fn handle_network_change(
        &self,
        change: &NetworkChange,
    ) -> Result<crate::netmon::NetworkResetPlan, String> {
        if change.plan.flush_dns_cache {
            flush_dns_cache(self.runner.as_ref(), self.os)?;
        }
        Ok(change.plan.clone())
    }

    /// Best-effort, complete shutdown/uninstall cleanup: restore journaled DNS
    /// if still owned, and destroy an unambiguous leaked TUN. Never hides an
    /// error or claims partial success as clean.
    pub fn shutdown_cleanup(&self) -> VpnShutdownReport {
        let mut errors = Vec::new();
        let mut dns_restored = false;
        match self.dns.restore_pending() {
            Ok(Some(_)) => dns_restored = true,
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
        let mut tuns_destroyed = Vec::new();
        match self.cleanup_orphan_tuns() {
            Ok(r) => tuns_destroyed = r.destroyed,
            Err(e) => errors.push(e),
        }
        VpnShutdownReport {
            dns_restored,
            tuns_destroyed,
            errors,
        }
    }
}

pub fn vpn_fail_closed_path(config_dir: &Path) -> PathBuf {
    config_dir.join("vpn-fail-closed")
}

pub fn load_vpn_fail_closed(config_dir: &Path) -> Result<bool, String> {
    let path = vpn_fail_closed_path(config_dir);
    match read_limited(&path, MAX_STATE_BYTES)? {
        Some(bytes) => Ok(String::from_utf8_lossy(&bytes).trim() == "1"),
        None => Ok(false),
    }
}

pub fn save_vpn_fail_closed(config_dir: &Path, enabled: bool) -> Result<(), String> {
    ensure_private_dir(config_dir)?;
    let value = if enabled {
        b"1".as_slice()
    } else {
        b"0".as_slice()
    };
    atomic_write(&vpn_fail_closed_path(config_dir), value, FILE_MODE)
}

pub fn validate_vpn_fail_closed(os: TargetOs, enabled: bool) -> Result<(), String> {
    if enabled && os != TargetOs::MacOs {
        return Err(
            "vpn: --vpn-fail-closed is supported only on macOS (best-effort blocking TUN after confirmed VPN loss)"
                .to_string(),
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailClosedDecision {
    None,
    WaitingForSecondCheck,
    ConfirmedLoss { warning: &'static str },
    BlockingTunLost { warning: &'static str },
}

/// Mirrors 1.17.0 loss confirmation: ignore observations during the forwarder
/// startup grace (3s), require two consecutive missing observations after it,
/// and report the blocking TUN disappearing separately once it was activated.
/// This best-effort protection does not survive singctl itself stopping.
pub struct VpnLossDetector {
    os: TargetOs,
    enabled: bool,
    grace_secs: f64,
    confirmations: usize,
    started_at: Option<f64>,
    missing: usize,
    confirmed_lost: bool,
    loss_reported: bool,
    blocking_lost: bool,
}

impl VpnLossDetector {
    pub fn new(
        os: TargetOs,
        enabled: bool,
        grace_secs: f64,
        confirmations: usize,
    ) -> Result<Self, String> {
        validate_vpn_fail_closed(os, enabled)?;
        Ok(Self {
            os,
            enabled,
            grace_secs,
            confirmations: confirmations.max(2),
            started_at: None,
            missing: 0,
            confirmed_lost: false,
            loss_reported: false,
            blocking_lost: false,
        })
    }

    pub fn platform(&self) -> TargetOs {
        self.os
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn note_forwarder_started(&mut self, now_secs: f64) {
        self.started_at = Some(now_secs);
        self.missing = 0;
        self.confirmed_lost = false;
        self.loss_reported = false;
        self.blocking_lost = false;
    }

    pub fn observe_own_tunnel(&mut self, present: bool, now_secs: f64) -> FailClosedDecision {
        if self.confirmed_lost {
            return FailClosedDecision::None;
        }
        if present {
            self.missing = 0;
            return FailClosedDecision::None;
        }
        let Some(started) = self.started_at else {
            return FailClosedDecision::None;
        };
        if now_secs - started < self.grace_secs {
            return FailClosedDecision::None;
        }
        if !self.enabled {
            return FailClosedDecision::None;
        }
        self.missing += 1;
        if self.missing >= self.confirmations {
            self.confirmed_lost = true;
            if !self.loss_reported {
                self.loss_reported = true;
                return FailClosedDecision::ConfirmedLoss {
                    warning: WARNING_FAIL_CLOSED_ACTIVE,
                };
            }
            return FailClosedDecision::None;
        }
        FailClosedDecision::WaitingForSecondCheck
    }

    pub fn observe_blocking_tun(&mut self, present: bool) -> FailClosedDecision {
        if !self.confirmed_lost || self.blocking_lost {
            return FailClosedDecision::None;
        }
        if present {
            return FailClosedDecision::None;
        }
        self.blocking_lost = true;
        self.confirmed_lost = false;
        FailClosedDecision::BlockingTunLost {
            warning: WARNING_BLOCKING_LOST,
        }
    }

    pub fn protection_active(&self) -> bool {
        self.confirmed_lost && !self.blocking_lost
    }
}
