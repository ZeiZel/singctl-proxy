use crate::netstate::{NetworkSnapshot, NetworkSnapshotSource, fingerprint};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_WAKE_GAP: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkResetPlan {
    /// Caller must drop old connections, path caches and pools.
    pub reset_connections: bool,
    /// Caller must flush DNS cache (platform helper provided separately).
    pub flush_dns_cache: bool,
    /// Recreate/validate the local PAC URL after wake/network change.
    pub revalidate_pac: bool,
    /// Recompute the physical egress interface before reconnecting VPN.
    pub recompute_physical_interface: bool,
}

impl Default for NetworkResetPlan {
    fn default() -> Self {
        Self {
            reset_connections: true,
            flush_dns_cache: true,
            revalidate_pac: true,
            recompute_physical_interface: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkChange {
    pub wake_detected: bool,
    pub network_changed: bool,
    pub previous: NetworkSnapshot,
    pub current: NetworkSnapshot,
    pub plan: NetworkResetPlan,
}

impl NetworkChange {
    pub fn kind_name(&self) -> &'static str {
        match (self.wake_detected, self.network_changed) {
            (true, true) => "wake+network-change",
            (true, false) => "wake",
            (false, true) => "network-change",
            (false, false) => "none",
        }
    }
}

pub struct NetworkMonitor {
    source: Arc<dyn NetworkSnapshotSource>,
    last_snapshot: Option<NetworkSnapshot>,
    last_fingerprint: Option<BTreeSet<String>>,
    last_seen_secs: Option<f64>,
    wake_gap_secs: f64,
}

impl NetworkMonitor {
    pub fn new(source: Arc<dyn NetworkSnapshotSource>) -> Self {
        Self {
            source,
            last_snapshot: None,
            last_fingerprint: None,
            last_seen_secs: None,
            wake_gap_secs: DEFAULT_WAKE_GAP.as_secs_f64(),
        }
    }

    pub fn with_wake_gap(mut self, gap: Duration) -> Self {
        self.wake_gap_secs = gap.as_secs_f64();
        self
    }

    /// Poll the source once using the wall clock. First observation primes the
    /// baseline and returns None. Returns Some on interface/address/default
    /// change or when a suspend/wake gap exceeded the threshold.
    pub fn poll(&mut self) -> Result<Option<NetworkChange>, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        self.poll_at(now)
    }

    pub fn poll_at(&mut self, now_secs: f64) -> Result<Option<NetworkChange>, String> {
        let current = self.source.snapshot()?;
        let fp = fingerprint(&current);
        let previous_snapshot = self.last_snapshot.clone();
        let previous_fp = self.last_fingerprint.clone();
        let last_seen = self.last_seen_secs;
        let wake = last_seen
            .map(|t| now_secs - t > self.wake_gap_secs)
            .unwrap_or(false);
        let changed = previous_fp.as_ref().map(|p| *p != fp).unwrap_or(false);
        self.last_snapshot = Some(current.clone());
        self.last_fingerprint = Some(fp);
        self.last_seen_secs = Some(now_secs);
        if previous_snapshot.is_none() || (!wake && !changed) {
            return Ok(None);
        }
        Ok(Some(NetworkChange {
            wake_detected: wake,
            network_changed: changed,
            previous: previous_snapshot.unwrap(),
            current,
            plan: NetworkResetPlan::default(),
        }))
    }
}
