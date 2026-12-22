use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::control::{self, Instance, Server, Status, Traffic};
use crate::engine_bridge::{Connector, ENGINE_UNAVAILABLE_MESSAGE, SystemConnector};
use crate::failover::{ProbeResult, RouteState, probe_link};
use crate::firewall::Rule;
use crate::integrations::{
    platform_handle, platform_shutdown_restore, platform_sysproxy_resume,
    platform_sysproxy_suspend, trigger_auto_update_check,
};
use crate::logger::{Logger, redact_secrets};
use crate::protocol;
use crate::proxy::{ConnectionsPayload, ProxyManager};
use crate::settings::{DEFAULT_CLASH_API, Settings};
use crate::store::{StateDoc, Store, go_json_pretty};
use crate::sub::{HttpFetcher, Subscription, SubscriptionFetcher};
use crate::util::{atomic_write, now_rfc3339, random_hex};
use crate::vpn::{
    VPN_UNAVAILABLE_PREFIX, VpnDepsProvider, VpnManager, VpnStartParams, default_vpn_deps_provider,
};

const PLATFORM_VERBS: &[&str] = &[
    "SYSPROXY-STATUS",
    "SYSPROXY-SET",
    "SYSPROXY-CONFIG",
    "SYSPROXY-IMPORT",
    "SYSPROXY-RECLAIM-PORT",
    "PROC-LIST",
    "PROC-LIST-ROUTED",
    "PROC-ROUTE",
    "PROC-UNROUTE",
    "PROC-KILL",
    "PROC-RESTART",
    "PROC-LAUNCH",
    "APP-LIST",
    "APP-LIST-ROUTED",
    "APP-ROUTE",
    "APP-UNROUTE",
    "APP-LIST-PROXIED",
    "APP-LAUNCH",
    "APP-SET-ENABLED",
    "APP-REMOVE",
];

pub const ALL_CONTROL_VERBS: &[&str] = &[
    "STATUS",
    "STOP",
    "MODE",
    "SETTINGS-GET",
    "SETTINGS-SET",
    "CONSOLE-POLL",
    "TRAFFIC",
    "KEYS-GET",
    "KEYS-ADD",
    "KEYS-ADD-CONFIG",
    "KEYS-REMOVE",
    "KEYS-RENAME",
    "SUB-LIST",
    "SUB-ADD",
    "SUB-REMOVE",
    "SUB-UPDATE",
    "PROXY-GROUP",
    "PROXY-SELECT",
    "SYSPROXY-STATUS",
    "SYSPROXY-SET",
    "SYSPROXY-CONFIG",
    "SYSPROXY-IMPORT",
    "SYSPROXY-RECLAIM-PORT",
    "PROC-LIST",
    "PROC-LIST-ROUTED",
    "PROC-ROUTE",
    "PROC-UNROUTE",
    "PROC-KILL",
    "PROC-RESTART",
    "PROC-LAUNCH",
    "APP-LIST",
    "APP-LIST-ROUTED",
    "APP-ROUTE",
    "APP-UNROUTE",
    "APP-LIST-PROXIED",
    "APP-LAUNCH",
    "APP-SET-ENABLED",
    "APP-REMOVE",
    "CONNECTIONS",
    "CONNECTION-CLOSE",
    "FIREWALL-LIST",
    "FIREWALL-ADD",
    "FIREWALL-REMOVE",
];

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub config_dir: PathBuf,
    pub initial_link: String,
    pub no_save: bool,
    pub socks_port: i32,
    pub no_clash_api: bool,
    pub clash_api: String,
    pub clash_api_explicit: bool,
    pub clash_secret: Option<String>,
    pub urltest_url: String,
    pub urltest_url_set: bool,
    pub urltest_interval: String,
    pub urltest_interval_set: bool,
    pub urltest_tolerance: i32,
    pub urltest_tolerance_set: bool,
    pub vpn_fail_closed: bool,
    pub log_to_stdout: bool,
}

struct RuntimeSettings {
    socks_port: i32,
    clash_enabled: bool,
    clash_addr: String,
    clash_secret: String,
    urltest_url: String,
    urltest_interval: String,
    urltest_tolerance: i32,
    autostart_mode: String,
    vpn_fail_closed: bool,
    extra: Map<String, Value>,
}

pub struct Service {
    pub config_dir: PathBuf,
    pub store: Store,
    pub logger: Arc<Logger>,
    pub route: Arc<RouteState>,
    pub proxy: Arc<ProxyManager>,
    pub vpn: Arc<VpnManager>,
    pub fetcher: Arc<dyn SubscriptionFetcher>,
    engine_available: bool,
    settings: Mutex<RuntimeSettings>,
    manual: Mutex<Vec<String>>,
    subs: Mutex<Vec<Subscription>>,
    firewall: Mutex<Vec<Rule>>,
    mode: Mutex<String>,
    mode_lock: AsyncMutex<()>,
    pub started_at: String,
    warnings: Mutex<Vec<String>>,
    clash_flag_secret: Option<String>,
    save_profile: AtomicBool,
    state_doc: Mutex<StateDoc>,
    probe_task: Mutex<Option<JoinHandle<()>>>,
    refresher_task: Mutex<Option<JoinHandle<()>>>,
    update_task: Mutex<Option<JoinHandle<()>>>,
    net_watch_task: Mutex<Option<JoinHandle<()>>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_flag: AtomicBool,
    advertise: AtomicBool,
    log_path: String,
}

impl Service {
    pub fn open(cfg: ServiceConfig) -> Result<Arc<Service>, String> {
        Self::open_inner(
            cfg,
            Arc::new(SystemConnector),
            crate::engine_bridge::engine_available(),
            default_vpn_deps_provider(),
        )
    }

    /// Test/embedding constructor with an explicit connector implementation.
    /// Production `open` uses `SystemConnector`, which fails closed when the
    /// native engine is not linked. Explicit injection is reserved for tests
    /// using loopback mocks (or a future embedded engine adapter).
    pub fn open_with_connector(
        cfg: ServiceConfig,
        connector: Arc<dyn Connector>,
    ) -> Result<Arc<Service>, String> {
        Self::open_inner(cfg, connector, true, default_vpn_deps_provider())
    }

    /// Test/embedding constructor with explicit connector and VPN OS/TUN
    /// providers (the production VPN adapter is only constructed lazily when
    /// `MODE vpn` is requested, so proxy tests never touch OS/TUN state).
    pub fn open_with_components(
        cfg: ServiceConfig,
        connector: Arc<dyn Connector>,
        vpn_deps_provider: VpnDepsProvider,
    ) -> Result<Arc<Service>, String> {
        Self::open_inner(cfg, connector, true, vpn_deps_provider)
    }

    fn open_inner(
        cfg: ServiceConfig,
        connector: Arc<dyn Connector>,
        engine_available: bool,
        vpn_deps_provider: VpnDepsProvider,
    ) -> Result<Arc<Service>, String> {
        let store = Store::open(&cfg.config_dir)
            .map_err(|e| format!("open config {}: {}", cfg.config_dir.display(), e))?;
        let logger = Arc::new(Logger::new(
            if cfg.log_to_stdout {
                None
            } else {
                Some(cfg.config_dir.join("singbox.log"))
            },
            cfg.log_to_stdout,
        ));
        let mut warnings: Vec<String> = Vec::new();
        for c in &store.report.corruptions {
            let msg = format!(
                "corrupt configuration preserved: {} ({}) — {}",
                c.path, c.error, c.recovery
            );
            logger.warn(&msg);
            warnings.push(msg);
        }
        for w in &store.report.warnings {
            logger.warn(w);
            warnings.push(w.clone());
        }
        if !engine_available {
            let msg = format!("warning: {}", ENGINE_UNAVAILABLE_MESSAGE);
            logger.warn(&msg);
            warnings.push(msg);
        }

        // Manual keys: CLI/env override the saved profile.
        let mut manual: Vec<String> = Vec::new();
        if !cfg.initial_link.trim().is_empty() {
            match protocol::parse_manual_blob(&cfg.initial_link) {
                Ok(profiles) => {
                    manual = profiles.into_iter().map(|p| p.raw).collect();
                    if !cfg.no_save {
                        let _ = store.save_profile(&manual.join("\n"));
                    }
                }
                Err(e) => {
                    let msg = format!(
                        "warning: load key: {} — starting with no key loaded; add one via KEYS-ADD or the GUI",
                        redact_secrets(&e)
                    );
                    logger.warn(&msg);
                    warnings.push(msg);
                    manual.clear();
                }
            }
        } else {
            match store.load_profile() {
                Ok(s) if !s.trim().is_empty() => match protocol::parse_manual_blob(&s) {
                    Ok(profiles) => manual = profiles.into_iter().map(|p| p.raw).collect(),
                    Err(e) => {
                        let msg = format!(
                            "profile.txt contains unusable key data: {} — original preserved",
                            redact_secrets(&e)
                        );
                        logger.warn(&msg);
                        warnings.push(msg);
                    }
                },
                Ok(_) => {}
                Err(e) => {
                    logger.warn(&e);
                    warnings.push(e);
                }
            }
        }

        let subs = match store.load_subscriptions() {
            Ok(s) => s,
            Err(e) => {
                logger.warn(&e);
                warnings.push(e);
                Vec::new()
            }
        };
        let firewall = match store.load_firewall_rules() {
            Ok(r) => r,
            Err(e) => {
                logger.warn(&e);
                warnings.push(e);
                Vec::new()
            }
        };
        let legacy_autostart = match store.load_autostart_mode() {
            Ok(m) => m,
            Err(e) => {
                logger.warn(&e);
                warnings.push(e);
                "off".into()
            }
        };
        let legacy_vpn_fail_closed = match store.load_vpn_fail_closed() {
            Ok(v) => v,
            Err(e) => {
                logger.warn(&e);
                warnings.push(e);
                false
            }
        };
        let saved_settings = match store.load_settings() {
            Ok(s) => s,
            Err(e) => {
                logger.warn(&e);
                warnings.push(e);
                None
            }
        };
        let state_doc = match store.load_state() {
            Ok(s) => s,
            Err(e) => {
                logger.warn(&e);
                warnings.push(e);
                StateDoc::default()
            }
        };
        let settings_extra = saved_settings
            .as_ref()
            .map(|s| s.extra.clone())
            .unwrap_or_default();

        let socks_port = if cfg.socks_port != 0 {
            cfg.socks_port
        } else {
            saved_settings.as_ref().map(|s| s.socks_port).unwrap_or(0)
        };

        let (clash_enabled, clash_addr) = if cfg.no_clash_api {
            (false, String::new())
        } else if cfg.clash_api_explicit {
            (true, cfg.clash_api.trim().to_string())
        } else if let Some(s) = &saved_settings {
            if s.clash_enabled {
                let addr = if s.clash_addr.trim().is_empty() {
                    DEFAULT_CLASH_API.to_string()
                } else {
                    s.clash_addr.trim().to_string()
                };
                (true, addr)
            } else {
                (false, String::new())
            }
        } else {
            (true, DEFAULT_CLASH_API.to_string())
        };
        let clash_secret = match &cfg.clash_secret {
            Some(s) if !s.is_empty() => s.clone(),
            _ => random_hex(16),
        };
        let (mut urltest_url, mut urltest_interval, mut urltest_tolerance) =
            (String::new(), String::new(), 0i32);
        if let Some(s) = &saved_settings {
            urltest_url = s.urltest_url.clone();
            urltest_interval = s.urltest_interval.clone();
            urltest_tolerance = s.urltest_tolerance;
        }
        if cfg.urltest_url_set {
            urltest_url = cfg.urltest_url.clone();
        }
        if cfg.urltest_interval_set {
            urltest_interval = cfg.urltest_interval.clone();
        }
        if cfg.urltest_tolerance_set {
            urltest_tolerance = cfg.urltest_tolerance;
        }
        let legacy_autostart_exists =
            std::fs::symlink_metadata(store.path("autostart-mode.txt")).is_ok();
        let autostart_mode = if legacy_autostart_exists {
            legacy_autostart
        } else if let Some(s) = &saved_settings {
            if matches!(s.autostart_mode.as_str(), "off" | "proxy" | "vpn") {
                s.autostart_mode.clone()
            } else {
                "off".into()
            }
        } else {
            "off".into()
        };
        let saved_vpn_fail_closed = saved_settings
            .as_ref()
            .and_then(|s| s.vpn_fail_closed)
            .unwrap_or(legacy_vpn_fail_closed);
        let vpn_fail_closed = if cfg!(target_os = "macos") {
            if cfg.vpn_fail_closed {
                true
            } else {
                saved_vpn_fail_closed
            }
        } else {
            false
        };
        if !cfg!(target_os = "macos") && saved_vpn_fail_closed {
            let msg = "vpn-fail-closed preference is preserved on disk but macOS-only; not active on this platform".to_string();
            logger.warn(&msg);
            warnings.push(msg);
        }
        if cfg.vpn_fail_closed && !cfg!(target_os = "macos") {
            let msg =
                "--vpn-fail-closed is supported only on macOS; preference ignored".to_string();
            logger.warn(&msg);
            warnings.push(msg);
        }
        if socks_port != 0 && !(1..=65534).contains(&socks_port) {
            return Err(format!(
                "--port must be in range 1..65534, got {}",
                socks_port
            ));
        }
        if clash_enabled {
            crate::settings::validate_host_port(&clash_addr)
                .map_err(|e| format!("invalid Clash API address {:?}: {}", clash_addr, e))?;
        }

        let route = Arc::new(RouteState::new(connector));
        route.set_probe_settings(&urltest_url, &urltest_interval, urltest_tolerance);
        let mut effective = Vec::new();
        {
            let mut seen = BTreeSet::new();
            for l in manual.iter() {
                let t = l.trim().to_string();
                if !t.is_empty() && seen.insert(t.clone()) {
                    effective.push(t);
                }
            }
            for s in &subs {
                for l in &s.links {
                    let t = l.trim().to_string();
                    if !t.is_empty() && seen.insert(t.clone()) {
                        effective.push(t);
                    }
                }
            }
        }
        let effective_count = effective.len();
        route.set_links(effective.clone());
        if !state_doc.selected_proxy.is_empty() {
            let _ = route.restore_selected(&state_doc.selected_proxy);
        }
        route.set_firewall_rules(firewall.clone());
        let process_rules = firewall.iter().filter(|r| !r.process.is_empty()).count();
        if process_rules > 0 {
            let msg = format!(
                "firewall has {} process-scoped rule(s); process attribution is best-effort and unresolved process block rules fail closed",
                process_rules
            );
            logger.warn(&msg);
            warnings.push(msg);
        }

        let (shutdown_tx, _) = watch::channel(false);
        let proxy = Arc::new(ProxyManager::new(route.clone(), logger.clone()));
        let proxy_addr = {
            let p = if socks_port == 0 { 1080 } else { socks_port };
            format!("127.0.0.1:{}", p)
        };
        let fetcher: Arc<dyn SubscriptionFetcher> =
            Arc::new(HttpFetcher::new(&format!("127.0.0.1:{}", {
                let socks = if socks_port == 0 { 1080 } else { socks_port };
                if socks_port == 0 { 2080 } else { socks + 1 }
            })));

        let logger_clone = logger.clone();
        logger_clone.info(&format!(
            "singctl {} service state initialized ({} effective server(s))",
            crate::VERSION,
            effective_count
        ));
        let _ = proxy_addr;

        let vpn = Arc::new(VpnManager::new(cfg.config_dir.clone(), vpn_deps_provider));
        let svc = Arc::new(Service {
            config_dir: cfg.config_dir.clone(),
            store,
            logger,
            route,
            proxy,
            vpn,
            fetcher,
            engine_available,
            settings: Mutex::new(RuntimeSettings {
                socks_port,
                clash_enabled,
                clash_addr,
                clash_secret,
                urltest_url,
                urltest_interval,
                urltest_tolerance,
                autostart_mode,
                vpn_fail_closed,
                extra: settings_extra,
            }),
            manual: Mutex::new(manual),
            subs: Mutex::new(subs),
            firewall: Mutex::new(firewall),
            mode: Mutex::new("off".into()),
            mode_lock: AsyncMutex::new(()),
            started_at: now_rfc3339(),
            warnings: Mutex::new(warnings),
            clash_flag_secret: cfg.clash_secret.clone(),
            save_profile: AtomicBool::new(!cfg.no_save),
            state_doc: Mutex::new(state_doc),
            probe_task: Mutex::new(None),
            refresher_task: Mutex::new(None),
            update_task: Mutex::new(None),
            net_watch_task: Mutex::new(None),
            shutdown_tx,
            shutdown_flag: AtomicBool::new(false),
            advertise: AtomicBool::new(false),
            log_path: if cfg.log_to_stdout {
                String::new()
            } else {
                cfg.config_dir.join("singbox.log").display().to_string()
            },
        });
        Ok(svc)
    }

    pub fn enable_advertisement(&self) {
        self.advertise.store(true, Ordering::SeqCst);
        self.update_advertisement();
    }

    pub fn update_advertisement(&self) {
        if !self.advertise.load(Ordering::SeqCst) {
            return;
        }
        let raw_mode = self.mode_label();
        // A VPN data plane that failed is honestly advertised as off, never
        // as a protected VPN mode.
        let mode = if raw_mode == "vpn" && !self.vpn.is_active() {
            "off".to_string()
        } else {
            raw_mode
        };
        let (clash_addr, clash_secret) = {
            let s = self.settings.lock().unwrap();
            if s.clash_enabled {
                (s.clash_addr.clone(), s.clash_secret.clone())
            } else {
                (String::new(), String::new())
            }
        };
        let inst = Instance {
            pid: std::process::id() as i32,
            mode,
            log_path: self.log_path.clone(),
            control_socket: control::socket_path(&self.config_dir).display().to_string(),
            clash_api_addr: clash_addr,
            clash_secret,
            started_at: self.started_at.clone(),
        };
        if let Err(e) = control::write_instance(&self.config_dir, &inst) {
            self.logger
                .warn(&format!("update instance advertisement failed: {}", e));
        }
    }

    pub fn mode_label(&self) -> String {
        self.mode.lock().unwrap().clone()
    }

    pub fn warning(&self) -> String {
        self.warnings.lock().unwrap().join("; ")
    }

    pub fn warnings_snapshot(&self) -> Vec<String> {
        self.warnings.lock().unwrap().clone()
    }

    pub fn add_warning(&self, msg: &str) {
        self.logger.warn(msg);
        self.warnings.lock().unwrap().push(msg.to_string());
    }

    pub async fn start_background(self: &Arc<Self>) {
        // Subscription refresher
        {
            let svc = self.clone();
            let mut rx = self.shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {
                            if svc.any_subscription_due() {
                                let _ = svc.refresh_subscriptions_inner(Duration::from_secs(120)).await;
                            }
                        }
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                    }
                }
            });
            *self.refresher_task.lock().unwrap() = Some(handle);
        }
        // URLTest probe loop
        {
            let svc = self.clone();
            let mut rx = self.shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let mut last_gen = svc.route.generation();
                let mut last_probe = Instant::now()
                    .checked_sub(Duration::from_secs(3600))
                    .unwrap_or_else(Instant::now);
                let mut last_wall = std::time::SystemTime::now();
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                    }
                    if !(svc.proxy.is_running() && svc.mode_label() == "proxy") {
                        last_probe = Instant::now();
                        continue;
                    }
                    let generation = svc.route.generation();
                    let (url, interval, tol) = svc.route.probe_settings();
                    let wall = std::time::SystemTime::now();
                    let woke_from_sleep = wall
                        .duration_since(last_wall)
                        .map(|d| d > interval + Duration::from_secs(300))
                        .unwrap_or(false);
                    last_wall = wall;
                    if woke_from_sleep {
                        // Sleep/wake: reset probe cache and old connections.
                        svc.proxy.reset_paths();
                        svc.route.reset_probes();
                    }
                    if generation != last_gen {
                        last_gen = generation;
                        last_probe = Instant::now()
                            .checked_sub(interval)
                            .unwrap_or_else(Instant::now);
                    }
                    if last_probe.elapsed() >= interval {
                        last_probe = Instant::now();
                        svc.run_probe_round(&url, tol, generation).await;
                    }
                }
            });
            *self.probe_task.lock().unwrap() = Some(handle);
        }
        // OS network-change/wake watcher: resets active connections, probes
        // and engine generation. Disabled in hermetic tests via env.
        if let Some(handle) =
            crate::network_watch::spawn(self.clone(), self.shutdown_tx.subscribe())
        {
            *self.net_watch_task.lock().unwrap() = Some(handle);
        }
        // Scheduled update check: startup + periodic. Never installs.
        {
            trigger_auto_update_check(&self.config_dir);
            let mut rx = self.shutdown_tx.subscribe();
            let dir = self.config_dir.clone();
            let handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(6 * 3600)) => {
                            trigger_auto_update_check(&dir);
                        }
                        _ = rx.changed() => {
                            if *rx.borrow() { break; }
                        }
                    }
                }
            });
            *self.update_task.lock().unwrap() = Some(handle);
        }
    }

    /// Apply a detected OS network/wake change: bump the engine network
    /// generation (clears engine DNS/pool state), close active proxy
    /// connections, reset URLTest probes, and invalidate stale probe results.
    pub fn handle_network_change(&self, reason: &str) -> u64 {
        let engine_gen = crate::engine_bridge::notify_network_reset(reason);
        self.proxy.reset_paths();
        if self.vpn.is_active() {
            self.vpn.request_reset();
        }
        let route_gen = self.route.bump_generation();
        self.logger.info(&format!(
            "network reset ({}): active connections closed, probes reset (engine generation {}, route generation {})",
            reason, engine_gen, route_gen
        ));
        engine_gen
    }

    async fn run_probe_round(&self, url: &str, tol: i32, generation: u64) {
        let links = self.route.links();
        if links.len() < 2 {
            return;
        }
        let mut set = tokio::task::JoinSet::new();
        for (idx, link) in links.into_iter().enumerate() {
            let connector = self.route.connector.clone();
            let url = url.to_string();
            set.spawn(async move {
                let res = probe_link(connector, &link, &url, Duration::from_secs(5)).await;
                (idx, res)
            });
        }
        let mut results: Vec<(usize, ProbeResult)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(v) = joined {
                results.push(v);
            }
        }
        if self.route.generation() != generation {
            // Stale result from a previous profile/settings generation must
            // not affect the current status.
            return;
        }
        for (idx, res) in results {
            self.route.apply_probe(idx, res, tol);
        }
    }

    pub async fn shutdown(&self) {
        if self.shutdown_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.shutdown_tx.send(true);
        let _guard = self.mode_lock.lock().await;
        if let Err(e) = self.vpn.stop().await {
            self.logger.warn(&format!("shutdown VPN teardown: {}", e));
            self.add_warning(&format!("shutdown VPN teardown: {}", e));
        }
        self.proxy.stop_async().await;
        *self.mode.lock().unwrap() = "off".into();
        for err in platform_shutdown_restore(&self.config_dir) {
            self.logger.warn(&format!("shutdown restore: {}", err));
        }
        for slot in [
            &self.probe_task,
            &self.refresher_task,
            &self.update_task,
            &self.net_watch_task,
        ] {
            if let Some(h) = slot.lock().unwrap().take() {
                h.abort();
            }
        }
        self.logger.close();
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    fn manual_links(&self) -> Vec<String> {
        self.manual.lock().unwrap().clone()
    }

    pub fn effective_links(&self) -> Vec<String> {
        let manual = self.manual.lock().unwrap().clone();
        let subs = self.subs.lock().unwrap().clone();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for l in manual.iter() {
            let t = l.trim().to_string();
            if !t.is_empty() && seen.insert(t.clone()) {
                out.push(t);
            }
        }
        for s in &subs {
            for l in &s.links {
                let t = l.trim().to_string();
                if !t.is_empty() && seen.insert(t.clone()) {
                    out.push(t);
                }
            }
        }
        out
    }

    fn subscription_owning(&self, raw: &str) -> Option<String> {
        let raw = raw.trim();
        for m in self.manual.lock().unwrap().iter() {
            if m.trim() == raw {
                return None;
            }
        }
        for s in self.subs.lock().unwrap().iter() {
            if s.links.iter().any(|l| l.trim() == raw) {
                return Some(s.label());
            }
        }
        None
    }

    fn persist_manual(&self) {
        if !self.save_profile.load(Ordering::SeqCst) {
            return;
        }
        let manual = self.manual.lock().unwrap().join("\n");
        if let Err(e) = self.store.save_profile(&manual) {
            self.logger.warn(&e);
        }
    }

    async fn apply_effective_links(&self, preserve_mode: bool) -> Result<(), String> {
        let _guard = self.mode_lock.lock().await;
        let effective = self.effective_links();
        self.route.set_links(effective.clone());
        self.proxy.reset_paths();
        if preserve_mode && self.mode_label() == "vpn" {
            if let Err(e) = self.vpn.stop().await {
                let msg = format!("VPN teardown during profile update failed: {}", e);
                self.add_warning(&msg);
                *self.mode.lock().unwrap() = "off".into();
                self.update_state_mode("off");
                self.update_advertisement();
                return Err(msg);
            }
            *self.mode.lock().unwrap() = "off".into();
            self.update_state_mode("off");
            if !effective.is_empty() {
                let fail_closed = self.settings.lock().unwrap().vpn_fail_closed;
                match self.start_vpn_locked(fail_closed).await {
                    Ok(()) => {
                        *self.mode.lock().unwrap() = "vpn".into();
                        self.update_state_mode("vpn");
                    }
                    Err(e) => {
                        self.update_advertisement();
                        return Err(e);
                    }
                }
            }
            self.update_advertisement();
        } else if preserve_mode && self.mode_label() == "proxy" {
            if effective.is_empty() {
                // Last key/subscription removed: stop the proxy entirely.
                if let Err(e) = platform_sysproxy_suspend(&self.config_dir) {
                    let msg = format!("system proxy suspend failed: {}", e);
                    self.add_warning(&msg);
                    return Err(msg);
                }
                self.proxy.stop_async().await;
                *self.mode.lock().unwrap() = "off".into();
                self.update_state_mode("off");
                self.update_advertisement();
            } else {
                // Ensure proxy listeners are up (live links already updated).
                if !self.proxy.is_running() {
                    self.start_proxy_locked().await?;
                }
            }
        }
        Ok(())
    }

    pub fn mark_active_mode_off(&self) {
        self.update_state_mode("off");
    }

    fn update_state_mode(&self, mode: &str) {
        let mut doc = self.state_doc.lock().unwrap();
        doc.active_mode = mode.to_string();
        let extra = doc.extra.clone();
        let snapshot = StateDoc {
            selected_proxy: doc.selected_proxy.clone(),
            active_mode: doc.active_mode.clone(),
            extra,
        };
        drop(doc);
        let _ = self.store.save_state(&snapshot);
    }

    fn save_state_selected(&self, selected: &str) {
        let mut doc = self.state_doc.lock().unwrap();
        doc.selected_proxy = selected.to_string();
        let snapshot = StateDoc {
            selected_proxy: doc.selected_proxy.clone(),
            active_mode: doc.active_mode.clone(),
            extra: doc.extra.clone(),
        };
        drop(doc);
        if let Err(e) = self.store.save_state(&snapshot) {
            self.logger.warn(&format!("persist proxy selection: {}", e));
        }
    }

    fn current_settings(&self) -> Settings {
        let s = self.settings.lock().unwrap();
        Settings {
            socks_port: s.socks_port,
            clash_enabled: s.clash_enabled,
            clash_addr: if s.clash_enabled {
                s.clash_addr.clone()
            } else {
                String::new()
            },
            urltest_url: s.urltest_url.clone(),
            urltest_interval: s.urltest_interval.clone(),
            urltest_tolerance: s.urltest_tolerance,
            save_profile: self.save_profile.load(Ordering::SeqCst),
            autostart_mode: s.autostart_mode.clone(),
            vpn_fail_closed: if cfg!(target_os = "macos") {
                Some(s.vpn_fail_closed)
            } else {
                None
            },
            extra: s.extra.clone(),
        }
    }

    fn persist_settings(&self, s: &Settings) -> Result<(), String> {
        self.store.save_settings(s)?;
        self.store.save_autostart_mode(&s.autostart_mode)?;
        if cfg!(target_os = "macos")
            && let Some(v) = s.vpn_fail_closed
        {
            self.store.save_vpn_fail_closed(v)?;
        }
        Ok(())
    }

    async fn start_proxy_locked(&self) -> Result<(), String> {
        if !self.engine_available {
            return Err(ENGINE_UNAVAILABLE_MESSAGE.to_string());
        }
        let effective = self.effective_links();
        if effective.is_empty() {
            return Err("no key or subscription configured — load a key first".into());
        }
        let (socks_port, http_port, clash) = {
            let s = self.settings.lock().unwrap();
            let socks = if s.socks_port == 0 {
                1080
            } else {
                s.socks_port
            };
            let http = if s.socks_port == 0 {
                2080
            } else {
                s.socks_port + 1
            };
            let clash = if s.clash_enabled {
                Some((s.clash_addr.clone(), s.clash_secret.clone()))
            } else {
                None
            };
            (socks, http, clash)
        };
        self.proxy.start(socks_port, http_port, clash).await?;
        self.route.bump_generation();
        *self.mode.lock().unwrap() = "proxy".into();
        self.update_state_mode("proxy");
        self.update_advertisement();
        if let Err(e) = platform_sysproxy_resume(&self.config_dir) {
            let msg = format!("system proxy resume failed: {}", e);
            self.add_warning(&msg);
            // Never leave listeners running or claim proxy mode after a
            // failed activation hook.
            self.proxy.stop_async().await;
            *self.mode.lock().unwrap() = "off".into();
            self.update_state_mode("off");
            self.update_advertisement();
            return Err(msg);
        }
        Ok(())
    }

    async fn start_vpn_locked(&self, fail_closed: bool) -> Result<(), String> {
        if !self.engine_available {
            return Err(format!(
                "{}: {}",
                VPN_UNAVAILABLE_PREFIX, ENGINE_UNAVAILABLE_MESSAGE
            ));
        }
        let effective = self.effective_links();
        if effective.is_empty() {
            return Err("no key or subscription configured — load a key first".into());
        }
        let mut params = VpnStartParams::new(self.route.clone(), self.logger.clone(), effective);
        params.fail_closed_enabled = cfg!(target_os = "macos") && fail_closed;
        self.vpn.start(params).await
    }

    pub async fn set_mode(&self, mode: &str) -> Result<(), String> {
        let arg = mode.trim();
        let lower = arg.to_ascii_lowercase();
        let _guard = self.mode_lock.lock().await;
        if !self.engine_available && lower == "proxy" {
            return Err(ENGINE_UNAVAILABLE_MESSAGE.to_string());
        }
        match lower.as_str() {
            "off" => {
                if let Err(e) = platform_sysproxy_suspend(&self.config_dir) {
                    let msg = format!("system proxy suspend failed: {}", e);
                    self.add_warning(&msg);
                    return Err(msg);
                }
                let mut vpn_err = None;
                if let Err(e) = self.vpn.stop().await {
                    let msg = format!("VPN teardown failed: {}", e);
                    self.add_warning(&msg);
                    vpn_err = Some(msg);
                }
                *self.mode.lock().unwrap() = "stopping".into();
                self.proxy.stop_async().await;
                self.route.reset_probes();
                *self.mode.lock().unwrap() = "off".into();
                self.update_state_mode("off");
                self.update_advertisement();
                match vpn_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
            "proxy" => {
                if self.mode_label() == "vpn" || self.vpn.is_active() {
                    if let Err(e) = self.vpn.stop().await {
                        let msg = format!("VPN teardown before proxy failed: {}", e);
                        self.add_warning(&msg);
                        *self.mode.lock().unwrap() = "off".into();
                        self.update_state_mode("off");
                        self.update_advertisement();
                        return Err(msg);
                    }
                    *self.mode.lock().unwrap() = "off".into();
                    self.update_state_mode("off");
                }
                if self.proxy.is_running() && self.mode_label() == "proxy" {
                    return Ok(());
                }
                // Ensure any prior state is stopped cleanly before binding.
                if self.proxy.is_running() {
                    self.proxy.stop_async().await;
                }
                match self.start_proxy_locked().await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        *self.mode.lock().unwrap() = "off".into();
                        self.update_state_mode("off");
                        self.update_advertisement();
                        Err(e)
                    }
                }
            }
            "vpn" => {
                if self.vpn.is_active() && self.mode_label() == "vpn" {
                    return Ok(());
                }
                if self.proxy.is_running() || self.mode_label() == "proxy" {
                    if let Err(e) = platform_sysproxy_suspend(&self.config_dir) {
                        let msg = format!("system proxy suspend failed: {}", e);
                        self.add_warning(&msg);
                        return Err(msg);
                    }
                    self.proxy.stop_async().await;
                    *self.mode.lock().unwrap() = "off".into();
                    self.update_state_mode("off");
                }
                let fail_closed = self.settings.lock().unwrap().vpn_fail_closed;
                match self.start_vpn_locked(fail_closed).await {
                    Ok(()) => {
                        *self.mode.lock().unwrap() = "vpn".into();
                        self.update_state_mode("vpn");
                        self.update_advertisement();
                        Ok(())
                    }
                    Err(e) => {
                        *self.mode.lock().unwrap() = "off".into();
                        self.update_state_mode("off");
                        self.update_advertisement();
                        Err(e)
                    }
                }
            }
            _ => Err(format!("unknown mode {:?}", arg)),
        }
    }

    pub async fn apply_autostart(&self) -> Result<(), String> {
        let am = self.settings.lock().unwrap().autostart_mode.clone();
        match am.as_str() {
            "proxy" => {
                if let Err(e) = self.set_mode("proxy").await {
                    let _ = self.set_mode("off").await;
                    return Err(format!("apply autostart mode \"proxy\": {}", e));
                }
                Ok(())
            }
            "vpn" => {
                let e = self.set_mode("vpn").await.err().unwrap_or_default();
                let _ = self.set_mode("off").await;
                Err(format!("apply autostart mode \"vpn\": {}", e))
            }
            _ => Ok(()),
        }
    }

    async fn add_link(&self, raw: &str) -> Result<(), String> {
        let profiles = protocol::parse_manual_blob(raw).map_err(|e| redact_secrets(&e))?;
        let mut manual = self.manual.lock().unwrap().clone();
        for p in profiles {
            manual.push(p.raw);
        }
        *self.manual.lock().unwrap() = manual;
        self.persist_manual();
        self.apply_effective_links(true).await
    }

    async fn delete_link(&self, index: i32) -> Result<(), String> {
        let links = self.effective_links();
        if index < 0 || index as usize >= links.len() {
            return Err(format!("invalid key index: {}", index));
        }
        let target = links[index as usize].clone();
        if let Some(owner) = self.subscription_owning(&target) {
            return Err(format!(
                "this server comes from subscription {:?}; remove the subscription instead — a refresh would bring the server straight back",
                owner
            ));
        }
        let mut manual = self.manual_links();
        manual.retain(|l| l.trim() != target.trim());
        *self.manual.lock().unwrap() = manual;
        self.persist_manual();
        self.apply_effective_links(true).await
    }

    async fn rename_link(&self, index: i32, name: &str) -> Result<(), String> {
        let links = self.effective_links();
        if index < 0 || index as usize >= links.len() {
            return Err(format!("invalid key index: {}", index));
        }
        let raw = links[index as usize].clone();
        if let Some(owner) = self.subscription_owning(&raw) {
            return Err(format!(
                "this server comes from subscription {:?} and is named by the panel; a refresh would overwrite the new name",
                owner
            ));
        }
        let renamed = protocol::set_label(&raw, name).map_err(|e| redact_secrets(&e))?;
        let mut manual = self.manual_links();
        for item in manual.iter_mut() {
            if item.trim() == raw.trim() {
                *item = renamed.clone();
                break;
            }
        }
        *self.manual.lock().unwrap() = manual;
        self.persist_manual();
        self.apply_effective_links(true).await
    }

    pub(crate) fn subscriptions_snapshot(&self) -> Vec<Subscription> {
        self.subs.lock().unwrap().clone()
    }

    fn persist_subscriptions(&self) {
        let subs = self.subs.lock().unwrap().clone();
        if let Err(e) = self.store.save_subscriptions(&subs) {
            self.logger.warn(&e);
        }
    }

    async fn fetch_into(
        &self,
        fetcher: &Arc<dyn SubscriptionFetcher>,
        record: &mut Subscription,
    ) -> Result<(), String> {
        match fetcher.fetch(&record.url).await {
            Err(e) => {
                record.last_error = e.clone();
                Err(e)
            }
            Ok(res) => {
                if let Err(perr) = protocol::parse_all(&res.links) {
                    let msg = redact_secrets(&perr);
                    record.last_error = msg.clone();
                    return Err(format!(
                        "subscription {} returned unusable links: {}",
                        record.url, msg
                    ));
                }
                let old_meta_extra = record.meta.extra.clone();
                record.links = res.links;
                let mut new_meta = res.meta;
                for (k, v) in old_meta_extra {
                    new_meta.extra.entry(k).or_insert(v);
                }
                if !new_meta.title.is_empty() {
                    record.title = new_meta.title.clone();
                }
                record.meta = new_meta;
                record.last_update = now_rfc3339();
                record.last_error.clear();
                Ok(())
            }
        }
    }

    pub(crate) async fn add_subscription(&self, raw: &str) -> Result<(), String> {
        let raw = raw.trim();
        crate::store::validate_sub_url(raw)?;
        if self.subs.lock().unwrap().iter().any(|s| s.url == raw) {
            return Err(format!("subscription already added: {}", raw));
        }
        let fetcher = self.fetcher.clone();
        let mut record = Subscription {
            url: raw.to_string(),
            title: String::new(),
            added_at: now_rfc3339(),
            last_update: crate::sub::ZERO_TIME.to_string(),
            last_error: String::new(),
            links: Vec::new(),
            meta: crate::sub::Meta::default(),
            extra: Map::new(),
        };
        self.fetch_into(&fetcher, &mut record).await?;
        {
            let mut subs = self.subs.lock().unwrap();
            if subs.iter().any(|s| s.url == raw) {
                return Err(format!("subscription already added: {}", raw));
            }
            subs.push(record);
        }
        self.persist_subscriptions();
        self.apply_effective_links(true).await
    }

    async fn remove_subscription(&self, raw: &str) -> Result<(), String> {
        let raw = raw.trim();
        let found = {
            let mut subs = self.subs.lock().unwrap();
            let before = subs.len();
            subs.retain(|s| s.url != raw);
            subs.len() != before
        };
        if !found {
            return Err(format!("no such subscription: {}", raw));
        }
        self.persist_subscriptions();
        self.apply_effective_links(true).await
    }

    async fn refresh_subscriptions_inner(
        &self,
        budget: Duration,
    ) -> Result<(usize, Option<String>), String> {
        let fetcher = self.fetcher.clone();
        let current = self.subscriptions_snapshot();
        if current.is_empty() {
            return Ok((0, None));
        }
        let fut = async {
            let mut current = current;
            let mut changed = 0usize;
            let mut first_err: Option<String> = None;
            for rec in current.iter_mut() {
                let before = rec.links.join("\n");
                if let Err(e) = self.fetch_into(&fetcher, rec).await {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
                if rec.links.join("\n") != before {
                    changed += 1;
                }
            }
            // Re-match by URL rather than index: the user may have changed
            // the subscription list while fetches were in flight.
            {
                let mut subs = self.subs.lock().unwrap();
                for updated in current.iter() {
                    if let Some(slot) = subs.iter_mut().find(|s| s.url == updated.url) {
                        *slot = updated.clone();
                    }
                }
            }
            self.persist_subscriptions();
            if changed > 0
                && let Err(e) = self.apply_effective_links(true).await
            {
                return (changed, Some(first_err.unwrap_or(e)));
            }
            (changed, first_err)
        };
        match tokio::time::timeout(budget, fut).await {
            Ok((changed, err)) => Ok((changed, err)),
            Err(_) => Err(format!(
                "subscription refresh timed out after {}s",
                budget.as_secs()
            )),
        }
    }

    async fn refresh_subscriptions(&self) -> Result<usize, String> {
        let (changed, first_err) = self
            .refresh_subscriptions_inner(Duration::from_secs(120))
            .await
            .map_err(|e| redact_secrets(&e))?;
        if let Some(e) = first_err
            && changed == 0
        {
            return Err(redact_secrets(&e));
        }
        Ok(changed)
    }

    fn any_subscription_due(&self) -> bool {
        let now = std::time::SystemTime::now();
        let subs = self.subs.lock().unwrap();
        for s in subs.iter() {
            match s.due_at() {
                None => return true,
                Some(due) => {
                    if now >= due {
                        return true;
                    }
                }
            }
        }
        false
    }

    async fn apply_settings(&self, s: Settings) -> Result<(), String> {
        s.validate()?;
        let _guard = self.mode_lock.lock().await;
        let old = self.current_settings();
        let autostart = if s.autostart_mode.is_empty() {
            old.autostart_mode.clone()
        } else {
            s.autostart_mode.clone()
        };
        let clash_enabled = s.clash_enabled || (!s.clash_addr.trim().is_empty() && s.clash_enabled);
        let clash_addr = if s.clash_enabled {
            s.clash_addr.trim().to_string()
        } else {
            String::new()
        };
        if s.clash_enabled && clash_addr.is_empty() {
            return Err("Clash API is enabled but clash address is empty".into());
        }
        let vpn_fail_closed = match s.vpn_fail_closed {
            Some(true) => {
                if !cfg!(target_os = "macos") {
                    return Err("VPN fail-closed protection is supported only on macOS".into());
                }
                true
            }
            Some(false) => false,
            None => old.vpn_fail_closed.unwrap_or(false),
        };
        let secret = {
            let cur = self.settings.lock().unwrap().clash_secret.clone();
            if s.clash_enabled {
                if cur.is_empty() {
                    self.clash_flag_secret
                        .clone()
                        .unwrap_or_else(|| random_hex(16))
                } else {
                    cur
                }
            } else {
                cur
            }
        };
        let requested = Settings {
            socks_port: s.socks_port,
            clash_enabled,
            clash_addr: clash_addr.clone(),
            urltest_url: s.urltest_url.clone(),
            urltest_interval: s.urltest_interval.clone(),
            urltest_tolerance: s.urltest_tolerance,
            save_profile: self.save_profile.load(Ordering::SeqCst),
            autostart_mode: autostart.clone(),
            vpn_fail_closed: if cfg!(target_os = "macos") {
                Some(vpn_fail_closed)
            } else {
                None
            },
            extra: old.extra.clone(),
        };
        // Persist before mutating runtime state; a save error leaves live
        // behavior unchanged.
        self.persist_settings(&requested)?;
        {
            let mut rt = self.settings.lock().unwrap();
            rt.socks_port = requested.socks_port;
            rt.clash_enabled = requested.clash_enabled;
            rt.clash_addr = clash_addr;
            rt.clash_secret = secret;
            rt.urltest_url = requested.urltest_url.clone();
            rt.urltest_interval = requested.urltest_interval.clone();
            rt.urltest_tolerance = requested.urltest_tolerance;
            rt.autostart_mode = autostart;
            rt.vpn_fail_closed = vpn_fail_closed;
            rt.extra = requested.extra.clone();
        }
        self.route.set_probe_settings(
            &requested.urltest_url,
            &requested.urltest_interval,
            requested.urltest_tolerance,
        );
        self.route.bump_generation();
        let prev = self.mode_label();
        if prev == "stopping" {
            return Ok(());
        }
        if prev == "proxy" && !self.effective_links().is_empty() {
            // Reload live listeners with the new port/API settings.
            if let Err(e) = platform_sysproxy_suspend(&self.config_dir) {
                let msg = format!("system proxy suspend failed: {}", e);
                self.add_warning(&msg);
                return Err(msg);
            }
            self.proxy.stop_async().await;
            *self.mode.lock().unwrap() = "off".into();
            if let Err(e) = self.start_proxy_locked().await {
                // Fail closed: settings are persisted, mode is off.
                self.logger.warn(&format!(
                    "re-enable proxy after settings change failed: {}",
                    e
                ));
                self.update_state_mode("off");
                return Err(e);
            }
        } else if prev == "vpn" {
            if let Err(e) = self.vpn.stop().await {
                let msg = format!("VPN teardown during settings update failed: {}", e);
                self.add_warning(&msg);
            }
            *self.mode.lock().unwrap() = "off".into();
            self.update_state_mode("off");
            if !self.effective_links().is_empty() {
                match self.start_vpn_locked(vpn_fail_closed).await {
                    Ok(()) => {
                        *self.mode.lock().unwrap() = "vpn".into();
                        self.update_state_mode("vpn");
                    }
                    Err(e) => {
                        self.update_state_mode("off");
                        self.update_advertisement();
                        return Err(e);
                    }
                }
            }
            self.update_advertisement();
        } else if prev == "off" {
            self.update_advertisement();
        }
        Ok(())
    }

    fn firewall_list(&self) -> Vec<Rule> {
        self.firewall.lock().unwrap().clone()
    }

    fn firewall_add(&self, mut rule: Rule) -> Result<Rule, String> {
        if rule.id.is_empty() {
            rule.id = Store::new_rule_id();
        }
        rule.validate()?;
        let mut rules = self.firewall.lock().unwrap().clone();
        if rules.iter().any(|r| r.id == rule.id) {
            return Err(format!("firewall: rule id {:?} already exists", rule.id));
        }
        rules.push(rule.clone());
        self.store.save_firewall_rules(&rules)?;
        // Keep optimistic in-memory state only after successful save.
        let mut guard = self.firewall.lock().unwrap();
        *guard = rules.clone();
        drop(guard);
        self.route.set_firewall_rules(rules.clone());
        if !rule.process.is_empty() && rule.action == "block" {
            self.add_warning(
                "process-scoped firewall block rule added; local process attribution is best-effort and unresolved connections fail closed",
            );
        }
        Ok(rule)
    }

    fn firewall_remove(&self, id: &str) -> Result<(), String> {
        let id = id.trim();
        let mut rules = self.firewall.lock().unwrap().clone();
        let before = rules.len();
        rules.retain(|r| r.id != id);
        if rules.len() == before {
            return Err(format!("no such firewall rule: {}", id));
        }
        self.store.save_firewall_rules(&rules)?;
        *self.firewall.lock().unwrap() = rules.clone();
        self.route.set_firewall_rules(rules);
        Ok(())
    }

    pub fn status(&self) -> Status {
        let raw_mode = self.mode_label();
        let mut warning = self.warning();
        let mut mode = raw_mode.clone();
        let mut phys_iface = String::new();
        let mut protection_active = false;
        let mut vpn_fail_closed = false;
        if raw_mode == "vpn" {
            let live = self.vpn.status();
            phys_iface = live.phys_iface.clone();
            protection_active = live.protection_active;
            vpn_fail_closed = live.fail_closed_enabled;
            if !live.warning.is_empty() {
                if !warning.is_empty() {
                    warning.push_str("; ");
                }
                warning.push_str(&live.warning);
            }
            if !live.active {
                mode = "off".into();
                self.update_advertisement();
            }
        }
        Status {
            pid: std::process::id() as i32,
            mode,
            started_at: self.started_at.clone(),
            version: crate::VERSION.to_string(),
            cisco_active: false,
            proxy_bypass: false,
            phys_iface,
            netext_supported: cfg!(target_os = "macos"),
            netext_available: false,
            warning,
            protection_active,
            vpn_fail_closed,
        }
    }
}

fn parse_i32_arg(what: &str, arg: &str) -> Result<i32, String> {
    arg.trim()
        .parse::<i32>()
        .map_err(|e| format!("{} {:?}: {}", what, arg, e))
}

/// Register all 43 control verbs on the server. Platform-owned verbs
/// (SYSPROXY-*, PROC-*, APP-*) forward the exact unframed payload from
/// singctl-platform when linked.
pub fn register_handlers(svc: &Arc<Service>, srv: &Server) {
    // --- Service ---
    {
        let s = svc.clone();
        srv.handle("STATUS", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let st = s.status();
                serde_json::to_string(&st).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("STOP", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let svc2 = s.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    svc2.request_shutdown();
                });
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("MODE", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                s.set_mode(&arg).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("SETTINGS-GET", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                serde_json::to_string(&s.current_settings()).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("SETTINGS-SET", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let settings: Settings =
                    serde_json::from_str(&arg).map_err(|e| format!("bad settings json: {}", e))?;
                s.apply_settings(settings).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("CONSOLE-POLL", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let since: i64 = arg.trim().parse().unwrap_or(0);
                let entries = s.logger.console_since(since);
                serde_json::to_string(&entries).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("TRAFFIC", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let clash_enabled = {
                    let st = s.settings.lock().unwrap();
                    st.clash_enabled && !st.clash_addr.trim().is_empty()
                };
                if !clash_enabled {
                    return serde_json::to_string(&Traffic::default()).map_err(|e| e.to_string());
                }
                if s.proxy.is_running() {
                    let (up, down) = s.proxy.traffic();
                    return serde_json::to_string(&Traffic { up, down }).map_err(|e| e.to_string());
                }
                if s.vpn.is_active() {
                    let (up, down) = s.vpn.traffic();
                    return serde_json::to_string(&Traffic { up, down }).map_err(|e| e.to_string());
                }
                Err("clash api: local API is not running (no proxy/VPN mode)".into())
            })
        });
    }

    // --- Profiles / keys ---
    {
        let s = svc.clone();
        srv.handle("KEYS-GET", move |_arg| {
            let s = s.clone();
            Box::pin(async move { Ok(s.effective_links().join("\n")) })
        });
    }
    {
        let s = svc.clone();
        srv.handle("KEYS-ADD", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                s.add_link(&arg).await?;
                Ok("OK".into())
            })
        });
    }
    {
        use base64::Engine as _;
        let s = svc.clone();
        srv.handle("KEYS-ADD-CONFIG", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(arg.trim())
                    .map_err(|e| format!("bad base64: {}", e))?;
                let text = String::from_utf8(decoded)
                    .map_err(|_| "bad base64: config is not valid UTF-8".to_string())?;
                s.add_link(&text).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("KEYS-REMOVE", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let idx = parse_i32_arg("bad index", &arg)?;
                s.delete_link(idx).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("KEYS-RENAME", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let trimmed = arg.trim();
                let (idx_s, name) = match trimmed.split_once(' ') {
                    Some((a, b)) => (a, b),
                    None => (trimmed, ""),
                };
                let idx = idx_s
                    .parse::<i32>()
                    .map_err(|e| format!("bad index {:?}: {}", idx_s, e))?;
                s.rename_link(idx, name).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("SUB-LIST", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let subs = s.subscriptions_snapshot();
                serde_json::to_string(&subs).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("SUB-ADD", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                s.add_subscription(&arg).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("SUB-REMOVE", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                s.remove_subscription(&arg).await?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("SUB-UPDATE", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let changed = s.refresh_subscriptions().await?;
                Ok(changed.to_string())
            })
        });
    }

    // --- Failover proxy group ---
    {
        let s = svc.clone();
        srv.handle("PROXY-GROUP", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                if s.effective_links().len() < 2 {
                    let g = crate::failover::ProxyGroup {
                        available: false,
                        auto: false,
                        selected: String::new(),
                        members: Vec::new(),
                    };
                    return serde_json::to_string(&g).map_err(|e| e.to_string());
                }
                let clash_disabled = {
                    let st = s.settings.lock().unwrap();
                    !st.clash_enabled || st.clash_addr.trim().is_empty()
                };
                if clash_disabled {
                    return Err(
                        "the Clash API is disabled; enable it in settings to select a proxy".into(),
                    );
                }
                let g = s.route.group();
                serde_json::to_string(&g).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("PROXY-SELECT", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let tag = arg.trim().to_string();
                let links = s.effective_links();
                if links.len() < 2 {
                    return Err("proxy selection needs more than one server loaded".into());
                }
                let mut valid = vec!["auto".to_string()];
                for i in 0..links.len() {
                    valid.push(format!("proxy-{}", i));
                }
                if tag != "auto" {
                    match crate::failover::parse_tag_index(&tag) {
                        Some(i) if i < links.len() => {}
                        _ => {
                            return Err(format!(
                                "unknown proxy {:?}; valid members: {}",
                                tag,
                                valid.join(", ")
                            ));
                        }
                    }
                }
                let clash_disabled = {
                    let st = s.settings.lock().unwrap();
                    !st.clash_enabled || st.clash_addr.trim().is_empty()
                };
                if clash_disabled {
                    return Err(
                        "the Clash API is disabled; enable it in settings to select a proxy".into(),
                    );
                }
                s.route.select(&tag)?;
                s.save_state_selected(&tag);
                Ok("OK".into())
            })
        });
    }

    // --- Platform-owned verbs ---
    for verb in PLATFORM_VERBS {
        let s = svc.clone();
        let v = verb.to_string();
        srv.handle(verb, move |arg| {
            let s = s.clone();
            let v = v.clone();
            Box::pin(async move {
                let needs_mode = matches!(
                    v.as_str(),
                    "PROC-ROUTE" | "PROC-RESTART" | "PROC-LAUNCH" | "APP-ROUTE" | "APP-LAUNCH"
                );
                if needs_mode && !(s.proxy.is_running() && s.mode_label() == "proxy") {
                    return Err("start PROXY or VPN mode first, then route a process".into());
                }
                let dir = s.config_dir.clone();
                let verb_for_task = v.clone();
                let res = tokio::task::spawn_blocking(move || {
                    platform_handle(&verb_for_task, &arg, &dir)
                })
                .await
                .map_err(|e| format!("{}: platform task failed: {}", v, e))?;
                res.map_err(|e| redact_secrets(&e))
            })
        });
    }

    // --- Connections / firewall ---
    {
        let s = svc.clone();
        srv.handle("CONNECTIONS", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let (mode_running, api_enabled) = {
                    let st = s.settings.lock().unwrap();
                    (
                        s.proxy.is_running() && s.mode_label() == "proxy",
                        st.clash_enabled && !st.clash_addr.trim().is_empty(),
                    )
                };
                let payload: ConnectionsPayload =
                    s.proxy.connections_payload(mode_running, api_enabled);
                serde_json::to_string(&payload).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("CONNECTION-CLOSE", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let clash_disabled = {
                    let st = s.settings.lock().unwrap();
                    !st.clash_enabled || st.clash_addr.trim().is_empty()
                };
                if clash_disabled {
                    return Err(
                        "the Clash API is disabled; enable it in settings to manage connections"
                            .into(),
                    );
                }
                s.proxy.close_connection(arg.trim())?;
                Ok("OK".into())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("FIREWALL-LIST", move |_arg| {
            let s = s.clone();
            Box::pin(async move {
                let rules = s.firewall_list();
                serde_json::to_string(&rules).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("FIREWALL-ADD", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                let rule: Rule = serde_json::from_str(&arg)
                    .map_err(|e| format!("bad firewall rule json: {}", e))?;
                let added = s.firewall_add(rule)?;
                serde_json::to_string(&added).map_err(|e| e.to_string())
            })
        });
    }
    {
        let s = svc.clone();
        srv.handle("FIREWALL-REMOVE", move |arg| {
            let s = s.clone();
            Box::pin(async move {
                s.firewall_remove(&arg)?;
                Ok("OK".into())
            })
        });
    }
}

pub fn prepare_shutdown_signal() {}

/// Helper for ctl CLI output/application of remote headless mode.
pub async fn remote_apply_mode(socket: &std::path::Path, mode: &str) -> Result<(), String> {
    let sock = socket.to_path_buf();
    let mode = mode.to_string();
    tokio::task::spawn_blocking(move || control::request(&sock, "MODE", &mode))
        .await
        .map_err(|e| e.to_string())?
        .map(|_| ())
}

pub fn write_json_atomic(path: &std::path::Path, value: &serde_json::Value) -> Result<(), String> {
    let bytes = go_json_pretty(value)?;
    atomic_write(path, &bytes, 0o600).map_err(|e| e.to_string())
}
