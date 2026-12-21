use crate::dns::{DnsBackend, LinuxResolvectlDnsBackend, MacDnsBackend};
use crate::files::FILE_MODE;
use crate::files::atomic_write;
use crate::neetext::{
    ExtensionControl, ExtensionState, FileExtensionControl, SystemExtensionsCtlProbe,
    UnsupportedExtension, default_app_group_config_path,
};
use crate::netstate::CommandNetworkSource;
use crate::netstate::TargetOs;
use crate::osrun::{CommandRunner, SystemRunner};
use crate::process::{
    AppStore, LaunchUser, LinuxProcProcessProvider, MacProcessProvider, ProcInfo, ProcRouter,
    ProcessLauncher, ProcessProvider, ProcessSignals, ProxyEndpoints, SystemLauncher,
    SystemSignals,
};
use crate::sysproxy::backend::{
    GnomeBackend, MacPortDiagnostics, NetworksetupBackend, PortDiagnostics, SystemProxyBackend,
    UnsupportedBackend, UnsupportedPortDiagnostics,
};
use crate::sysproxy::config::{Mode, parse_ini};
use crate::sysproxy::manager::Manager;
use crate::vpn::{VpnOsController, VpnShutdownReport};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub struct PlatformDeps {
    pub os: TargetOs,
    pub backend: Arc<dyn SystemProxyBackend>,
    pub port_diag: Option<Arc<dyn PortDiagnostics>>,
    pub extension: Arc<dyn ExtensionControl>,
    pub provider: Arc<dyn ProcessProvider>,
    pub launcher: Arc<dyn ProcessLauncher>,
    pub signals: Arc<dyn ProcessSignals>,
    pub proxy: ProxyEndpoints,
    pub launch_user: Option<LaunchUser>,
    pub vpn: Option<Arc<VpnOsController>>,
}

pub struct Platform {
    config_dir: PathBuf,
    os: TargetOs,
    manager: Arc<Manager>,
    had_sysproxy_config: bool,
    router: ProcRouter,
    store: AppStore,
    provider: Arc<dyn ProcessProvider>,
    extension: Arc<dyn ExtensionControl>,
    vpn: Option<Arc<VpnOsController>>,
}

#[derive(Clone, Debug, Default)]
pub struct PlatformShutdownReport {
    pub sysproxy_restored: bool,
    pub vpn: Option<VpnShutdownReport>,
    pub errors: Vec<String>,
}

impl Platform {
    pub fn new(config_dir: impl Into<PathBuf>, deps: PlatformDeps) -> Result<Self, String> {
        let config_dir = config_dir.into();
        crate::files::ensure_private_dir(&config_dir)?;
        let manager = Arc::new(
            Manager::new_with_diag(deps.backend, deps.port_diag).with_journal(&config_dir)?,
        );
        let ini_path = config_dir.join("sysproxy.ini");
        let mut had_sysproxy_config = false;
        if let Some(bytes) = crate::files::read_limited(&ini_path, crate::files::MAX_STATE_BYTES)? {
            had_sysproxy_config = true;
            let cfg = parse_ini(&bytes).map_err(|e| {
                format!(
                    "sysproxy: corrupt persisted config {}: {e}; original preserved — fix or restore it",
                    ini_path.display()
                )
            })?;
            manager.load_saved_config(cfg)?;
        }
        let store = AppStore::new(&config_dir);
        store.load()?;
        let router = ProcRouter::new(
            deps.os,
            deps.extension.clone(),
            deps.provider.clone(),
            deps.launcher,
            deps.signals,
            deps.proxy,
            deps.launch_user,
        );
        Ok(Self {
            config_dir,
            os: deps.os,
            manager,
            had_sysproxy_config,
            router,
            store,
            provider: deps.provider,
            extension: deps.extension,
            vpn: deps.vpn,
        })
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn os(&self) -> TargetOs {
        self.os
    }

    pub fn sysproxy(&self) -> &Arc<Manager> {
        &self.manager
    }

    pub fn router(&self) -> &ProcRouter {
        &self.router
    }

    pub fn app_store(&self) -> &AppStore {
        &self.store
    }

    pub fn extension_status(&self) -> crate::neetext::ExtensionStatus {
        self.extension.status()
    }

    pub fn vpn_controller(&self) -> Option<&Arc<VpnOsController>> {
        self.vpn.as_ref()
    }

    /// Explicit startup hook for the daemon: if a persisted sysproxy.ini (or
    /// crash ownership journal) exists, reapply/restore it before serving.
    /// Best-effort in daemon terms: returns the error for the caller to log.
    pub fn restore_sysproxy_on_startup(&self) -> Result<bool, String> {
        if !self.had_sysproxy_config && !self.manager.has_owned_state() {
            return Ok(false);
        }
        let cfg = self.manager.config();
        self.manager.restore(cfg)?;
        if self.manager.config().mode != Mode::Off {
            self.persist_sysproxy_config()?;
        }
        Ok(true)
    }

    fn persist_sysproxy_config(&self) -> Result<(), String> {
        let path = self.config_dir.join("sysproxy.ini");
        let data = self.manager.config_ini();
        atomic_write(&path, data.as_bytes(), FILE_MODE)
    }

    pub fn handle(&self, verb: &str, arg: &str) -> Result<String, String> {
        let verb = verb.trim();
        match verb {
            "SYSPROXY-STATUS"
            | "SYSPROXY-SET"
            | "SYSPROXY-CONFIG"
            | "SYSPROXY-IMPORT"
            | "SYSPROXY-RECLAIM-PORT" => self.handle_sysproxy(verb, arg),
            "PROC-LIST" | "PROC-LIST-ROUTED" | "PROC-ROUTE" | "PROC-UNROUTE" | "PROC-KILL"
            | "PROC-RESTART" | "PROC-LAUNCH" => self.handle_proc(verb, arg),
            "APP-LIST" | "APP-LIST-ROUTED" | "APP-ROUTE" | "APP-UNROUTE" | "APP-LIST-PROXIED"
            | "APP-LAUNCH" | "APP-SET-ENABLED" | "APP-REMOVE" => self.handle_app(verb, arg),
            _ => Err(format!("platform: unsupported platform command {verb:?}")),
        }
    }

    fn handle_sysproxy(&self, verb: &str, arg: &str) -> Result<String, String> {
        match verb {
            "SYSPROXY-STATUS" => {
                let st = self.manager.status();
                serde_json::to_string(&st).map_err(|e| format!("sysproxy: marshal status: {e}"))
            }
            "SYSPROXY-CONFIG" => Ok(self.manager.config_ini()),
            "SYSPROXY-SET" => {
                #[derive(Deserialize)]
                struct Patch {
                    #[serde(default)]
                    mode: Option<Mode>,
                    #[serde(default)]
                    host: Option<String>,
                    #[serde(default)]
                    port: Option<u16>,
                    #[serde(default)]
                    service: Option<String>,
                    #[serde(default)]
                    pac_port: Option<u16>,
                    #[serde(default)]
                    bypass_plain_hostnames: Option<bool>,
                    #[serde(default)]
                    proxy: Option<Vec<String>>,
                    #[serde(default)]
                    direct: Option<Vec<String>>,
                }
                let patch: Patch = serde_json::from_str(arg)
                    .map_err(|e| format!("bad sysproxy config json: {e}"))?;
                let mut cfg = self.manager.config();
                if let Some(v) = patch.mode {
                    cfg.mode = v;
                }
                if let Some(v) = patch.host {
                    cfg.host = v;
                }
                if let Some(v) = patch.port {
                    cfg.port = v;
                }
                if let Some(v) = patch.service {
                    cfg.service = v;
                }
                if let Some(v) = patch.pac_port {
                    cfg.pac_port = v;
                }
                if let Some(v) = patch.bypass_plain_hostnames {
                    cfg.bypass_plain_hostnames = v;
                }
                if let Some(v) = patch.proxy {
                    cfg.proxy = v;
                }
                if let Some(v) = patch.direct {
                    cfg.direct = v;
                }
                self.manager.apply(cfg)?;
                self.persist_sysproxy_config().map_err(|e| {
                    format!("sysproxy: applied to OS but failed to persist config: {e}")
                })?;
                Ok("OK".to_string())
            }
            "SYSPROXY-IMPORT" => {
                let cleaned: String = arg
                    .trim()
                    .chars()
                    .filter(|c| *c != '\r' && *c != '\n')
                    .collect();
                use base64::Engine as _;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(cleaned.as_bytes())
                    .map_err(|e| format!("bad base64: {e}"))?;
                self.manager.import(&data)?;
                self.persist_sysproxy_config().map_err(|e| {
                    format!("sysproxy: applied to OS but failed to persist config: {e}")
                })?;
                Ok("OK".to_string())
            }
            "SYSPROXY-RECLAIM-PORT" => {
                self.manager.reclaim_port()?;
                Ok("OK".to_string())
            }
            _ => Err(format!("platform: unknown sysproxy verb {verb}")),
        }
    }

    fn parse_pid(arg: &str) -> Result<u32, String> {
        let trimmed = arg.trim();
        let pid: i64 = trimmed
            .parse()
            .map_err(|e| format!("bad pid {arg:?}: {e}"))?;
        if pid <= 0 || pid > u32::MAX as i64 {
            return Err(format!("bad pid {arg:?}: out of range"));
        }
        Ok(pid as u32)
    }

    fn handle_proc(&self, verb: &str, arg: &str) -> Result<String, String> {
        match verb {
            "PROC-LIST" => {
                let rows: Vec<ProcInfo> = self.provider.list_processes()?;
                serde_json::to_string(&rows)
                    .map_err(|e| format!("proclist: marshal process list: {e}"))
            }
            "PROC-LIST-ROUTED" => {
                let rows = self.router.list_routed();
                serde_json::to_string(&rows)
                    .map_err(|e| format!("procproxy: marshal routed list: {e}"))
            }
            "PROC-ROUTE" => {
                let pid = Self::parse_pid(arg)?;
                self.router.add_pid(pid, &self.store)?;
                Ok("OK".to_string())
            }
            "PROC-UNROUTE" => {
                let pid = Self::parse_pid(arg)?;
                self.router.unroute(pid, &self.store)?;
                Ok("OK".to_string())
            }
            "PROC-KILL" => {
                let pid = Self::parse_pid(arg)?;
                self.router.kill(pid, &self.store)?;
                Ok("OK".to_string())
            }
            "PROC-RESTART" => {
                let pid = Self::parse_pid(arg)?;
                let new_pid = self.router.restart(pid, &self.store)?;
                Ok(new_pid.to_string())
            }
            "PROC-LAUNCH" => {
                let argv: Vec<String> =
                    serde_json::from_str(arg).map_err(|e| format!("bad argv json: {e}"))?;
                let pid = self.router.launch(&argv, &self.store)?;
                Ok(pid.to_string())
            }
            _ => Err(format!("platform: unknown proc verb {verb}")),
        }
    }

    fn handle_app(&self, verb: &str, arg: &str) -> Result<String, String> {
        match verb {
            "APP-LIST" => {
                let rows = self.provider.list_applications()?;
                serde_json::to_string(&rows).map_err(|e| format!("app: marshal applications: {e}"))
            }
            "APP-LIST-ROUTED" => {
                let rows = self.router.list_routed_apps();
                serde_json::to_string(&rows).map_err(|e| format!("app: marshal routed apps: {e}"))
            }
            "APP-ROUTE" => {
                let bundle = arg.trim();
                self.router
                    .route_app(bundle, &self.store, self.provider.as_ref())?;
                Ok("OK".to_string())
            }
            "APP-UNROUTE" => {
                let bundle = arg.trim();
                self.router.unroute_app(bundle, &self.store)?;
                Ok("OK".to_string())
            }
            "APP-LIST-PROXIED" => {
                let entries = self.store.list();
                if entries.is_empty() {
                    return Ok("[]".to_string());
                }
                let rows = self.provider.list_processes()?;
                let wanted: HashSet<&str> = entries.iter().map(|e| e.bundle_id.as_str()).collect();
                let mut running: HashMap<String, bool> = HashMap::new();
                for row in rows {
                    if let Some(id) = self.provider.bundle_id_for_pid(row.pid)
                        && wanted.contains(id.as_str())
                    {
                        running.insert(id, true);
                    }
                }
                let out: Vec<crate::process::ProxiedApp> = entries
                    .into_iter()
                    .map(|mut e| {
                        e.running = running.contains_key(&e.bundle_id);
                        e
                    })
                    .collect();
                serde_json::to_string(&out).map_err(|e| format!("app: marshal proxied apps: {e}"))
            }
            "APP-LAUNCH" => {
                let app_path = arg.trim();
                if app_path.is_empty() {
                    return Err("empty app path".to_string());
                }
                if self.os != TargetOs::MacOs {
                    return Err(
                        "per-app routing is not supported on this platform (macOS system extension required)"
                            .to_string(),
                    );
                }
                self.router.check_extension_ready()?;
                let path = Path::new(app_path);
                let is_app_bundle = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(".app"))
                    .unwrap_or(false);
                let exe = if is_app_bundle {
                    crate::neetext::mac_bundle_exe(path).ok_or_else(|| {
                        format!(
                            "app launch failed: {} has no executable under Contents/MacOS",
                            app_path
                        )
                    })?
                } else {
                    path.to_path_buf()
                };
                let pre_id = crate::neetext::bundle_id_for_path(path)
                    .or_else(|| crate::neetext::bundle_id_for_path(&exe));
                let argv = vec![exe.to_string_lossy().into_owned()];
                let pid = self.router.launch(&argv, &self.store)?;
                let id = pre_id
                    .or_else(|| self.provider.bundle_id_for_pid(pid))
                    .ok_or_else(|| {
                        format!(
                            "app launched (PID {pid}), but its bundle ID could not be resolved — extension capture was not activated"
                        )
                    })?;
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(app_path)
                    .trim_end_matches(".app")
                    .to_string();
                self.store.upsert(&id, &name, true).map_err(|e| {
                    format!("app launched (PID {pid}) but store update failed: {e}")
                })?;
                if let Err(e) = self.router.recompute_targets(&self.store) {
                    return Err(format!(
                        "app launched (PID {pid}) but extension target update failed: {e}"
                    ));
                }
                Ok(pid.to_string())
            }
            "APP-SET-ENABLED" => {
                #[derive(Deserialize)]
                struct Req {
                    #[serde(rename = "bundleID")]
                    bundle_id: String,
                    enabled: bool,
                }
                let req: Req = serde_json::from_str(arg)
                    .map_err(|e| format!("bad app-set-enabled json: {e}"))?;
                self.router.check_per_app_supported()?;
                self.store.set_enabled(&req.bundle_id, req.enabled)?;
                self.router.recompute_targets(&self.store)?;
                Ok("OK".to_string())
            }
            "APP-REMOVE" => {
                let bundle = arg.trim();
                self.router.check_per_app_supported()?;
                self.router.unroute_live_bundle(bundle);
                self.store.remove(bundle)?;
                self.router.recompute_targets(&self.store)?;
                Ok("OK".to_string())
            }
            _ => Err(format!("platform: unknown app verb {verb}")),
        }
    }

    /// Complete uninstall/stop cleanup of OS-level changes owned by singctl:
    /// restore our system proxy URL if still ours, restore journaled DNS and
    /// destroy an unambiguous leaked TUN. Never removes config profiles and
    /// reports every failed cleanup instead of pretending success.
    pub fn shutdown_restore(&self) -> PlatformShutdownReport {
        let mut report = PlatformShutdownReport::default();
        match self.manager.release_owned_for_shutdown() {
            Ok(v) => report.sysproxy_restored = v,
            Err(e) => report.errors.push(e),
        }
        if let Err(e) = self.router.cleanup() {
            report.errors.push(e);
        }
        if let Some(vpn) = &self.vpn {
            let v = vpn.shutdown_cleanup();
            report.errors.extend(v.errors.iter().cloned());
            report.vpn = Some(v);
        }
        report
    }
}

/// Raw 1.17 payload dispatch: returns the exact payload string without any
/// control-socket framing or trailing newline. `config_dir` scopes all state
/// and one in-process platform instance is cached per directory.
pub fn handle(verb: &str, arg: &str, config_dir: &Path) -> Result<String, String> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<Platform>>>> = OnceLock::new();
    let key = config_dir.to_path_buf();
    {
        let reg = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
        let guard = reg.lock().unwrap();
        if let Some(p) = guard.get(&key) {
            let p = p.clone();
            drop(guard);
            return p.handle(verb, arg);
        }
    }
    let platform = Arc::new(default_platform(config_dir)?);
    let reg = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = reg.lock().unwrap();
    let entry = guard.entry(key).or_insert_with(|| platform.clone()).clone();
    drop(guard);
    entry.handle(verb, arg)
}

pub fn handle_with(platform: &Platform, verb: &str, arg: &str) -> Result<String, String> {
    platform.handle(verb, arg)
}

fn invoke_home() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    PathBuf::from("/nonexistent-singctl-home")
}

fn config_dir_home(config_dir: &Path) -> Option<PathBuf> {
    // <home>/.config/singctl -> <home>
    let parent = config_dir.parent()?;
    let grand = parent.parent()?;
    if parent.file_name().and_then(|s| s.to_str()) == Some(".config") {
        Some(grand.to_path_buf())
    } else {
        None
    }
}

fn default_launch_user(config_dir: &Path) -> Option<LaunchUser> {
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        return None;
    }
    let user = std::env::var("SUDO_USER").ok()?;
    let uid: u32 = std::env::var("SUDO_UID").ok()?.parse().ok()?;
    let gid: u32 = std::env::var("SUDO_GID").ok()?.parse().ok()?;
    if uid == 0 || user.is_empty() {
        return None;
    }
    // The daemon's config dir is resolved for the invoking user by the shared
    // CLI, so <home>/.config/singctl recovers that user's home without reading
    // passwd or credential files.
    let home = config_dir_home(config_dir)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_default();
    Some(LaunchUser {
        uid,
        gid,
        name: user,
        home: home.to_string_lossy().into_owned(),
    })
}

pub fn default_platform(config_dir: &Path) -> Result<Platform, String> {
    let os = TargetOs::current()?;
    let runner: Arc<dyn CommandRunner> = Arc::new(SystemRunner::new());
    let backend: Arc<dyn SystemProxyBackend> = match os {
        TargetOs::MacOs => Arc::new(NetworksetupBackend::new(runner.clone())),
        TargetOs::Linux => Arc::new(GnomeBackend::new(runner.clone())),
    };
    let diag: Option<Arc<dyn PortDiagnostics>> = match os {
        TargetOs::MacOs => {
            let home = config_dir_home(config_dir).unwrap_or_else(invoke_home);
            Some(Arc::new(MacPortDiagnostics::new(runner.clone(), home)))
        }
        TargetOs::Linux => Some(Arc::new(UnsupportedPortDiagnostics::new(
            "legacy PAC LaunchAgent diagnosis is macOS-only",
        ))),
    };
    let home = config_dir_home(config_dir).unwrap_or_else(invoke_home);
    let extension: Arc<dyn ExtensionControl> = match os {
        TargetOs::MacOs => Arc::new(FileExtensionControl::new(
            Arc::new(SystemExtensionsCtlProbe::new(runner.clone())),
            default_app_group_config_path(&home),
        )),
        TargetOs::Linux => Arc::new(UnsupportedExtension::new(
            "Apple system extension exists only on macOS; per-app launch uses proxy environment variables only",
        )),
    };
    let provider: Arc<dyn ProcessProvider> = match os {
        TargetOs::MacOs => Arc::new(MacProcessProvider::new(runner.clone())),
        TargetOs::Linux => Arc::new(LinuxProcProcessProvider::new("/proc")),
    };
    let dns_backend: Arc<dyn DnsBackend> = match os {
        TargetOs::MacOs => Arc::new(MacDnsBackend::new(runner.clone())),
        TargetOs::Linux => Arc::new(LinuxResolvectlDnsBackend::new(runner.clone())),
    };
    let network_source = Arc::new(CommandNetworkSource::new(runner.clone(), os));
    let vpn = Some(Arc::new(VpnOsController::new(
        runner.clone(),
        os,
        dns_backend,
        network_source,
        config_dir,
    )));
    Platform::new(
        config_dir,
        PlatformDeps {
            os,
            backend,
            port_diag: diag,
            extension,
            provider,
            launcher: Arc::new(SystemLauncher),
            signals: Arc::new(SystemSignals),
            proxy: ProxyEndpoints::default(),
            launch_user: default_launch_user(config_dir),
            vpn,
        },
    )
}

// Keep unused warning away for fail-closed backends in builds where helpers are
// only referenced by tests or downstream wiring.
#[allow(dead_code)]
fn _assert_backend_types(_: UnsupportedBackend, _: ExtensionState) {}

fn _json_probe() -> serde_json::Value {
    json!({})
}
