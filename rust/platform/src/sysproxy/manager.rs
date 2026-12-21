use crate::files::{FILE_MODE, MAX_STATE_BYTES, atomic_write, read_limited, remove_if_exists};
use crate::sysproxy::backend::{PortDiagnostics, ProxyState, SystemProxyBackend};
use crate::sysproxy::config::{Config, LEGACY_PAC_PORT, Mode};
use crate::sysproxy::pac::{bypass_domains_for, generate_pac, normalized_proxy_count};
use crate::sysproxy::server::{
    BindErrorKind, PacCandidate, PacServer, endpoint_refused, probe_url,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub mode: Mode,
    pub saved_mode: Mode,
    pub service: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pac_url: String,
    pub pac_server_up: bool,
    pub domain_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OwnershipRecord {
    service: String,
    applied_url: String,
    previous: ProxyState,
    #[serde(default)]
    applied_bypass: Vec<String>,
}

pub struct Manager {
    backend: Arc<dyn SystemProxyBackend>,
    diag: Option<Arc<dyn PortDiagnostics>>,
    server: PacServer,
    mu: Mutex<ManagerState>,
}

struct ManagerState {
    cfg: Config,
    previous: Option<ProxyState>,
    owned_url: Option<String>,
    owned_service: Option<String>,
    owned_bypass: Option<Vec<String>>,
    paused: bool,
    released: Option<ProxyState>,
    journal_path: Option<PathBuf>,
    journal_loaded: Option<OwnershipRecord>,
}

fn validate_cfg(cfg: &Config) -> Result<(), String> {
    cfg.validate()
}

fn same_settings(a: &ProxyState, b: &ProxyState) -> bool {
    a.auto_proxy_enabled == b.auto_proxy_enabled
        && a.auto_proxy_url == b.auto_proxy_url
        && a.web_proxy_enabled == b.web_proxy_enabled
        && a.secure_web_proxy_enabled == b.secure_web_proxy_enabled
        && a.bypass_domains == b.bypass_domains
}

fn legacy_ephemeral_pac_address(url: &str) -> Option<String> {
    const PREFIX: &str = "http://127.0.0.1:";
    const SUFFIX: &str = "/proxy.pac";
    let rest = url.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u32 = rest.parse().ok()?;
    if !(49152..=65535).contains(&port) {
        return None;
    }
    Some(format!("127.0.0.1:{port}"))
}

impl Manager {
    pub fn new(backend: Arc<dyn SystemProxyBackend>) -> Self {
        Self::new_with_diag(backend, None)
    }

    pub fn new_with_diag(
        backend: Arc<dyn SystemProxyBackend>,
        diag: Option<Arc<dyn PortDiagnostics>>,
    ) -> Self {
        Self {
            backend,
            diag,
            server: PacServer::new(),
            mu: Mutex::new(ManagerState {
                cfg: Config::default(),
                previous: None,
                owned_url: None,
                owned_service: None,
                owned_bypass: None,
                paused: false,
                released: None,
                journal_path: None,
                journal_loaded: None,
            }),
        }
    }

    /// Attach the config directory journal that records the pre-activation OS
    /// proxy state. If a record exists from an earlier process, it is adopted
    /// so an explicit off/restore can undo only our own URL even after a crash.
    pub fn with_journal(self, config_dir: &Path) -> Result<Self, String> {
        let path = config_dir.join("sysproxy-ownership.json");
        {
            let mut st = self.mu.lock().unwrap();
            st.journal_path = Some(path.clone());
            if let Some(bytes) = read_limited(&path, MAX_STATE_BYTES)? {
                let record: OwnershipRecord = serde_json::from_slice(&bytes).map_err(|e| {
                    format!(
                        "sysproxy: corrupt ownership journal {}: {e}; refusing to guess OS proxy ownership",
                        path.display()
                    )
                })?;
                st.previous = Some(record.previous.clone());
                st.owned_url = Some(record.applied_url.clone());
                st.owned_service = Some(record.service.clone());
                st.owned_bypass = Some(record.applied_bypass.clone());
                st.journal_loaded = Some(record);
            }
        }
        Ok(self)
    }

    pub fn config(&self) -> Config {
        self.mu.lock().unwrap().cfg.clone()
    }

    /// Load the persisted desired config without touching OS state. Used at
    /// daemon startup so partial SYSPROXY-SET merges keep saved fields even
    /// before an explicit Restore applies them.
    pub fn load_saved_config(&self, cfg: Config) -> Result<(), String> {
        validate_cfg(&cfg)?;
        self.mu.lock().unwrap().cfg = cfg;
        Ok(())
    }

    pub fn config_ini(&self) -> String {
        self.mu.lock().unwrap().cfg.ini()
    }

    pub fn has_owned_state(&self) -> bool {
        let st = self.mu.lock().unwrap();
        st.previous.is_some() || st.owned_url.is_some()
    }

    pub fn status(&self) -> Status {
        let st = self.mu.lock().unwrap();
        let cfg = &st.cfg;
        if st.paused || cfg.mode == Mode::Off {
            return Status {
                mode: Mode::Off,
                saved_mode: cfg.mode,
                service: cfg.service.clone(),
                pac_url: String::new(),
                pac_server_up: false,
                domain_count: 0,
            };
        }
        Status {
            mode: cfg.mode,
            saved_mode: cfg.mode,
            service: cfg.service.clone(),
            pac_url: self.server.url(),
            pac_server_up: self.server.answers(),
            domain_count: normalized_proxy_count(cfg),
        }
    }

    /// Independently read what the OS currently reports for the configured
    /// service, so callers can show saved intent separately from observed OS
    /// state.
    pub fn observed_os_status(&self) -> Result<ProxyState, String> {
        let service = self.mu.lock().unwrap().cfg.service.clone();
        self.backend.status(&service)
    }

    fn save_journal(
        st: &ManagerState,
        service: &str,
        applied_url: &str,
        previous: &ProxyState,
        applied_bypass: &[String],
    ) -> Result<(), String> {
        let Some(path) = st.journal_path.as_ref() else {
            return Ok(());
        };
        let record = OwnershipRecord {
            service: service.to_string(),
            applied_url: applied_url.to_string(),
            previous: previous.clone(),
            applied_bypass: applied_bypass.to_vec(),
        };
        let data = serde_json::to_vec_pretty(&record)
            .map_err(|e| format!("sysproxy: marshal ownership journal: {e}"))?;
        atomic_write(path, &data, FILE_MODE)
    }

    fn clear_journal(st: &ManagerState) -> Result<(), String> {
        if let Some(path) = st.journal_path.as_ref() {
            remove_if_exists(path)?;
        }
        Ok(())
    }

    pub fn apply(&self, cfg: Config) -> Result<(), String> {
        validate_cfg(&cfg)?;
        let mut st = self.mu.lock().unwrap();
        if st.paused {
            let old_service = st.cfg.service.clone();
            if old_service != cfg.service {
                // Staged change while paused: ownership was already released.
            }
            st.cfg = cfg;
            st.released = None;
            return Ok(());
        }
        self.apply_locked(&mut st, cfg)
    }

    fn apply_locked(&self, st: &mut ManagerState, mut cfg: Config) -> Result<(), String> {
        match cfg.mode {
            Mode::Off => {
                if st.previous.is_some() || st.owned_url.is_some() {
                    let _ = self.release_locked(st)?;
                    st.previous = None;
                    st.owned_url = None;
                    st.owned_service = None;
                    st.owned_bypass = None;
                    st.journal_loaded = None;
                    Self::clear_journal(st)?;
                }
                self.server.close()?;
                st.cfg = cfg;
                st.released = None;
                return Ok(());
            }
            Mode::Include | Mode::Exclude => {}
        }
        let pac_body = generate_pac(&cfg)?;
        let mut candidate = match self.server.prepare(cfg.pac_port, pac_body.as_bytes()) {
            Ok(c) => c,
            Err(bind_err) => {
                if bind_err.kind == BindErrorKind::AddrInUse && cfg.pac_port == LEGACY_PAC_PORT {
                    let c =
                        self.server
                            .prepare(0, pac_body.as_bytes())
                            .map_err(|fallback_err| {
                                let _ = fallback_err;
                                self.diagnose_bind_error(cfg.pac_port, &bind_err.message)
                            })?;
                    cfg.pac_port = 0;
                    c
                } else {
                    return Err(self.diagnose_bind_error(cfg.pac_port, &bind_err.message));
                }
            }
        };
        let new_url = self.server.candidate_url(&candidate);
        let previous_body = if candidate.is_none() {
            let old = self.server.snapshot_body();
            self.server.set_body(pac_body.as_bytes());
            old
        } else {
            None
        };
        if !self.server.probe_candidate(&candidate, pac_body.as_bytes()) {
            self.server.abort(&mut candidate);
            if let Some(old) = previous_body {
                self.server.set_body(&old);
            }
            return Err(format!(
                "sysproxy: PAC server at {new_url} did not serve the generated script — refusing to point the OS at it"
            ));
        }
        let before = match self.backend.status(&cfg.service) {
            Ok(b) => b,
            Err(e) => {
                self.server.abort(&mut candidate);
                if let Some(old) = previous_body {
                    self.server.set_body(&old);
                }
                return Err(format!("sysproxy: read settings before applying PAC: {e}"));
            }
        };
        let rollback =
            |cause: String, cand: &mut Option<PacCandidate>, old_body: Option<Vec<u8>>| -> String {
                let restore = self.set_state_exact(&cfg.service, &before);
                self.server.abort(cand);
                if let Some(old) = old_body {
                    self.server.set_body(&old);
                }
                match restore {
                    Ok(()) => cause,
                    Err(e) => format!("{cause} (rollback failed: {e})"),
                }
            };
        let active = ProxyState {
            auto_proxy_enabled: true,
            auto_proxy_url: new_url.clone(),
            web_proxy_enabled: false,
            secure_web_proxy_enabled: false,
            bypass_domains: bypass_domains_for(&cfg.direct),
        };
        if let Err(e) = self.backend.set_proxy_state(&cfg.service, &active) {
            return Err(rollback(
                format!("sysproxy: apply proxy state on {}: {e}", cfg.service),
                &mut candidate,
                previous_body.clone(),
            ));
        }

        // If service changed, restore the previous service. The server still
        // serves the old URL until commit, which release_locked compares.
        let old_service = st.cfg.service.clone();
        let service_changed = st.previous.is_some() && old_service != cfg.service;
        if service_changed {
            if let Err(e) = self.release_locked(st) {
                return Err(rollback(e, &mut candidate, previous_body.clone()));
            }
            st.previous = None;
            st.owned_url = None;
            st.owned_service = None;
            st.owned_bypass = None;
        }

        // Capture the pre-singctl OS state unless we already own this exact
        // URL (live apply or adopted crash journal).
        let already_owned_same_service = st.owned_url.as_deref()
            == Some(before.auto_proxy_url.as_str())
            && before.auto_proxy_enabled
            && st.previous.is_some()
            && st.owned_service.as_deref().unwrap_or(&old_service) == cfg.service
            && !service_changed;
        if !already_owned_same_service {
            st.previous = Some(before.clone());
        }
        if st.previous.is_none() {
            st.previous = Some(before.clone());
        }
        let saved_previous = st.previous.clone().unwrap();
        let active_bypass = active.bypass_domains.clone();
        if let Err(e) =
            Self::save_journal(st, &cfg.service, &new_url, &saved_previous, &active_bypass)
        {
            // The OS points at our new URL; restore before returning error.
            let restore = self.set_state_exact(&cfg.service, &before);
            self.server.abort(&mut candidate);
            if let Some(old) = previous_body {
                self.server.set_body(&old);
            }
            return Err(match restore {
                Ok(()) => e,
                Err(re) => format!("{e} (rollback failed: {re})"),
            });
        }
        st.owned_url = Some(new_url);
        st.owned_service = Some(cfg.service.clone());
        st.owned_bypass = Some(active.bypass_domains.clone());
        st.journal_loaded = None;
        self.server.commit(candidate, pac_body.as_bytes());
        st.cfg = cfg;
        st.released = None;
        Ok(())
    }

    fn set_state_exact(&self, service: &str, state: &ProxyState) -> Result<(), String> {
        self.backend.set_proxy_state(service, state)
    }

    fn restore_settings(&self, service: &str, state: &ProxyState) -> Result<(), String> {
        self.backend.set_proxy_state(service, state)
    }

    /// Returns the snapshot expected on the next start. A different PAC URL
    /// means another app took ownership: never write over it.
    fn release_locked(&self, st: &mut ManagerState) -> Result<Option<ProxyState>, String> {
        let Some(previous) = st.previous.clone() else {
            return Ok(None);
        };
        let service = st
            .owned_service
            .clone()
            .unwrap_or_else(|| st.cfg.service.clone());
        let current = self
            .backend
            .status(&service)
            .map_err(|e| format!("sysproxy: read settings on {service}: {e}"))?;
        let owned_url = st.owned_url.clone().unwrap_or_else(|| self.server.url());
        let mut target = previous;
        if !current.auto_proxy_enabled || current.auto_proxy_url != owned_url {
            return Ok(Some(target));
        }
        let expected_bypass = st
            .owned_bypass
            .clone()
            .unwrap_or_else(|| bypass_domains_for(&st.cfg.direct));
        if current.bypass_domains != expected_bypass
            && current.bypass_domains != bypass_domains_for(&st.cfg.direct)
        {
            target.bypass_domains = current.bypass_domains.clone();
        }
        target.web_proxy_enabled = target.web_proxy_enabled || current.web_proxy_enabled;
        target.secure_web_proxy_enabled =
            target.secure_web_proxy_enabled || current.secure_web_proxy_enabled;
        // networksetup retains the last URL string while disabled; mirror that
        // so the released snapshot matches what the OS reports.
        if self.backend.platform() == "macos" && target.auto_proxy_url.is_empty() {
            target.auto_proxy_url = current.auto_proxy_url.clone();
        }
        if let Err(e) = self.restore_settings(&service, &target) {
            // Keep the currently served PAC usable until the user retries.
            let rollback = self.restore_settings(&service, &current);
            let base = format!("sysproxy: restore settings on {service}: {e}");
            return Err(match rollback {
                Ok(()) => base,
                Err(re) => format!("{base}; keeping current PAC usable failed: {re}"),
            });
        }
        Ok(Some(target))
    }

    pub fn suspend(&self) -> Result<(), String> {
        let mut st = self.mu.lock().unwrap();
        if st.paused {
            return Ok(());
        }
        let released = self.release_locked(&mut st)?;
        st.released = released;
        st.previous = None;
        st.owned_url = None;
        st.owned_service = None;
        st.owned_bypass = None;
        st.paused = true;
        Self::clear_journal(&st)?;
        self.server.close()
    }

    pub fn resume(&self) -> Result<(), String> {
        let mut st = self.mu.lock().unwrap();
        if !st.paused {
            return Ok(());
        }
        if let Some(released) = st.released.clone() {
            let current = self
                .backend
                .status(&st.cfg.service)
                .map_err(|e| format!("sysproxy: read settings on {}: {e}", st.cfg.service))?;
            if !same_settings(&current, &released) {
                st.cfg.mode = Mode::Off;
            }
        }
        let cfg = st.cfg.clone();
        self.apply_locked(&mut st, cfg)?;
        st.paused = false;
        Ok(())
    }

    pub fn restore(&self, cfg: Config) -> Result<(), String> {
        validate_cfg(&cfg)?;
        let mut st = self.mu.lock().unwrap();
        if cfg.mode == Mode::Off && st.previous.is_none() && st.owned_url.is_none() {
            st.cfg = cfg;
            return Ok(());
        }
        if st.paused {
            st.cfg = cfg;
            st.released = None;
            return self.cleanup_stale_pac(&st.cfg);
        }
        if st.journal_loaded.is_none() {
            self.cleanup_stale_pac(&cfg)?;
        }
        self.apply_locked(&mut st, cfg)
    }

    fn cleanup_stale_pac(&self, cfg: &Config) -> Result<(), String> {
        if cfg.mode == Mode::Off {
            return Ok(());
        }
        if cfg.pac_port == 0 {
            return self.cleanup_legacy_ephemeral_pac(cfg);
        }
        let current = self.backend.status(&cfg.service)?;
        let addr = format!("127.0.0.1:{}", cfg.pac_port);
        let expected_url = format!("http://{addr}/proxy.pac");
        if !current.auto_proxy_enabled
            || current.auto_proxy_url != expected_url
            || current.bypass_domains != bypass_domains_for(&cfg.direct)
        {
            return Ok(());
        }
        if !endpoint_refused(&addr) {
            return Ok(());
        }
        let mut updated = current;
        updated.auto_proxy_enabled = false;
        updated.auto_proxy_url.clear();
        updated.bypass_domains.clear();
        self.backend.set_proxy_state(&cfg.service, &updated)
    }

    fn cleanup_legacy_ephemeral_pac(&self, cfg: &Config) -> Result<(), String> {
        let current = self.backend.status(&cfg.service)?;
        if !current.auto_proxy_enabled
            || current.web_proxy_enabled
            || current.secure_web_proxy_enabled
        {
            return Ok(());
        }
        let saved_bypass = bypass_domains_for(&cfg.direct);
        if saved_bypass.is_empty() || current.bypass_domains != saved_bypass {
            return Ok(());
        }
        let Some(addr) = legacy_ephemeral_pac_address(&current.auto_proxy_url) else {
            return Ok(());
        };
        if !endpoint_refused(&addr) {
            return Ok(());
        }
        let mut updated = current;
        updated.auto_proxy_enabled = false;
        self.backend.set_proxy_state(&cfg.service, &updated)
    }

    pub fn import(&self, data: &[u8]) -> Result<(), String> {
        let decoded = crate::sysproxy::config::decode_import(data)?;
        let merged = self.config().apply_import(&decoded.cfg, decoded.full);
        self.apply(merged)
    }

    pub fn close(&self) -> Result<(), String> {
        self.server.close()
    }

    fn diagnose_bind_error(&self, port: u16, bind_err: &str) -> String {
        let Some(diag) = self.diag.as_ref() else {
            return bind_err.to_string();
        };
        let holder = match diag.holder_of(port) {
            Ok(Some(h)) => h,
            _ => return bind_err.to_string(),
        };
        let mut detail = format!(" (held by pid {}: {})", holder.pid, holder.path);
        if let Ok(agent) = diag.legacy_pac_agent()
            && agent.present
            && agent.owned
        {
            detail.push_str(&format!(
                "; this is singctl's own legacy PAC LaunchAgent ({}) — remove it by running \
`launchctl bootout gui/$(id -u)/com.singctl.pacserver` and deleting that file, or send the \
SYSPROXY-RECLAIM-PORT control command to have singctl do it",
                agent.path
            ));
        }
        format!("{bind_err}{detail}")
    }

    pub fn reclaim_port(&self) -> Result<(), String> {
        let Some(diag) = self.diag.as_ref() else {
            return Err("sysproxy: reclaim port: no port diagnostics available".to_string());
        };
        let info = diag
            .legacy_pac_agent()
            .map_err(|e| format!("sysproxy: reclaim port: {e}"))?;
        if !info.present {
            return Err(
                "sysproxy: reclaim port: no legacy PAC LaunchAgent found — nothing to remove"
                    .to_string(),
            );
        }
        if !info.owned {
            return Err(format!(
                "sysproxy: reclaim port: {} does not match singctl's own legacy PAC agent shape — refusing to touch a LaunchAgent that isn't verifiably ours",
                info.path
            ));
        }
        diag.remove_legacy_pac_agent()
    }

    /// Explicit shutdown/uninstall cleanup: restore only our own OS proxy
    /// change if the current URL is still the one we recorded, even if this
    /// Manager was constructed after a restart.
    pub fn release_owned_for_shutdown(&self) -> Result<bool, String> {
        let mut st = self.mu.lock().unwrap();
        if st.previous.is_none() && st.owned_url.is_none() {
            return Ok(false);
        }
        let _ = self.release_locked(&mut st)?;
        st.previous = None;
        st.owned_url = None;
        st.owned_service = None;
        st.owned_bypass = None;
        st.released = None;
        st.paused = false;
        st.cfg.mode = Mode::Off;
        st.journal_loaded = None;
        Self::clear_journal(&st)?;
        self.server.close()?;
        Ok(true)
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let _ = self.server.close();
    }
}

pub fn parse_pac_response_not_needed(url: &str, timeout_ms: u64) -> Result<(u16, Vec<u8>), String> {
    probe_url(url, timeout_ms)
}
