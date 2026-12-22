//! Worker-thread bridge between GPUI and blocking control/update operations.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::control::ControlClient;
use crate::types::*;
use crate::update::{RelaunchTarget, UpdateRunner, validate_token};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    LoadOverview,
    LoadProxies,
    LoadSysProxy,
    LoadConnections,
    LoadApps,
    LoadKeys,
    LoadLogs { console_since: i32 },
    LoadSettings,
    SetMode(String),
    StopService,
    SelectProxy(String),
    SysProxySetMode(String),
    SysProxyImport(String),
    SysProxyReclaimPort,
    CloseConnection(String),
    AddFirewall(FirewallRule),
    RemoveFirewall(String),
    AppRoute(String),
    AppUnroute(String),
    AppSetEnabled { bundle_id: String, enabled: bool },
    AppRemove(String),
    AppLaunch(String),
    ProcRoute(i32),
    ProcUnroute(i32),
    ProcKill(i32),
    ProcRestart(i32),
    ProcLaunch(Vec<String>),
    AddKey(String),
    AddConfig(String),
    RemoveKey(usize),
    RenameKey { index: usize, name: String },
    AddSubscription(String),
    RemoveSubscription(String),
    UpdateSubscriptions,
    SaveSettings(Settings),
    UpdateCheck { auto: bool },
    UpdateLater(String),
    UpdateSkip(String),
    UpdateInstall(String),
    OpenReleaseUrl(String),
}

impl Request {
    pub fn is_mutation(&self) -> bool {
        !matches!(
            self,
            Request::LoadOverview
                | Request::LoadProxies
                | Request::LoadSysProxy
                | Request::LoadConnections
                | Request::LoadApps
                | Request::LoadKeys
                | Request::LoadLogs { .. }
                | Request::LoadSettings
                | Request::UpdateCheck { .. }
        )
    }

    /// Coarse pending-operation key used to disable duplicate controls while
    /// a worker request is active.
    pub fn pending_key(&self) -> &'static str {
        match self {
            Request::LoadOverview => "load-overview",
            Request::LoadProxies => "load-proxies",
            Request::LoadSysProxy => "load-sysproxy",
            Request::LoadConnections => "load-connections",
            Request::LoadApps => "load-apps",
            Request::LoadKeys => "load-keys",
            Request::LoadLogs { .. } => "load-logs",
            Request::LoadSettings => "load-settings",
            Request::SetMode(_) => "set-mode",
            Request::StopService => "stop-service",
            Request::SelectProxy(_) => "select-proxy",
            Request::SysProxySetMode(_) => "sysproxy-mode",
            Request::SysProxyImport(_) => "sysproxy-import",
            Request::SysProxyReclaimPort => "sysproxy-reclaim",
            Request::CloseConnection(_) => "close-connection",
            Request::AddFirewall(_) => "firewall-add",
            Request::RemoveFirewall(_) => "firewall-remove",
            Request::AppRoute(_) => "app-route",
            Request::AppUnroute(_) => "app-route",
            Request::AppSetEnabled { .. } => "app-set-enabled",
            Request::AppRemove(_) => "app-remove",
            Request::AppLaunch(_) => "app-launch",
            Request::ProcRoute(_) => "proc-route",
            Request::ProcUnroute(_) => "proc-route",
            Request::ProcKill(_) => "proc-kill",
            Request::ProcRestart(_) => "proc-restart",
            Request::ProcLaunch(_) => "proc-launch",
            Request::AddKey(_) => "add-key",
            Request::AddConfig(_) => "add-config",
            Request::RemoveKey(_) => "remove-key",
            Request::RenameKey { .. } => "rename-key",
            Request::AddSubscription(_) => "add-subscription",
            Request::RemoveSubscription(_) => "remove-subscription",
            Request::UpdateSubscriptions => "update-subscriptions",
            Request::SaveSettings(_) => "save-settings",
            Request::UpdateCheck { .. } => "update-check",
            Request::UpdateLater(_) => "update-later",
            Request::UpdateSkip(_) => "update-skip",
            Request::UpdateInstall(_) => "update-install",
            Request::OpenReleaseUrl(_) => "open-release-url",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationKind {
    Mode,
    StopService,
    SelectProxy,
    SysProxySetMode,
    SysProxyImport,
    SysProxyReclaimPort,
    CloseConnection,
    AddFirewall,
    RemoveFirewall,
    AppRoute,
    AppUnroute,
    AppSetEnabled,
    AppRemove,
    AppLaunch,
    ProcRoute,
    ProcUnroute,
    ProcKill,
    ProcRestart,
    ProcLaunch,
    AddKey,
    AddConfig,
    RemoveKey,
    RenameKey,
    AddSubscription,
    RemoveSubscription,
    UpdateSubscriptions,
    SaveSettings,
    OpenReleaseUrl,
}

impl OperationKind {
    pub fn pending_key(&self) -> &'static str {
        match self {
            OperationKind::Mode => "set-mode",
            OperationKind::StopService => "stop-service",
            OperationKind::SelectProxy => "select-proxy",
            OperationKind::SysProxySetMode => "sysproxy-mode",
            OperationKind::SysProxyImport => "sysproxy-import",
            OperationKind::SysProxyReclaimPort => "sysproxy-reclaim",
            OperationKind::CloseConnection => "close-connection",
            OperationKind::AddFirewall => "firewall-add",
            OperationKind::RemoveFirewall => "firewall-remove",
            OperationKind::AppRoute | OperationKind::AppUnroute => "app-route",
            OperationKind::AppSetEnabled => "app-set-enabled",
            OperationKind::AppRemove => "app-remove",
            OperationKind::AppLaunch => "app-launch",
            OperationKind::ProcRoute | OperationKind::ProcUnroute => "proc-route",
            OperationKind::ProcKill => "proc-kill",
            OperationKind::ProcRestart => "proc-restart",
            OperationKind::ProcLaunch => "proc-launch",
            OperationKind::AddKey => "add-key",
            OperationKind::AddConfig => "add-config",
            OperationKind::RemoveKey => "remove-key",
            OperationKind::RenameKey => "rename-key",
            OperationKind::AddSubscription => "add-subscription",
            OperationKind::RemoveSubscription => "remove-subscription",
            OperationKind::UpdateSubscriptions => "update-subscriptions",
            OperationKind::SaveSettings => "save-settings",
            OperationKind::OpenReleaseUrl => "open-release-url",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateActionKind {
    Install,
    Later,
    Skip,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    Overview(Result<OverviewData, String>),
    Proxies(Result<ProxiesData, String>),
    SysProxy(Result<SysProxyData, String>),
    Connections(Result<ConnectionsData, String>),
    Apps(Result<AppsData, String>),
    Keys(Result<KeysData, String>),
    Logs(Result<LogsData, String>),
    Settings(Result<Settings, String>),
    UpdateCheck {
        auto: bool,
        result: Result<UpdateCheck, String>,
    },
    UpdateAction {
        kind: UpdateActionKind,
        result: Result<UpdateActionReply, String>,
    },
    Operation {
        kind: OperationKind,
        result: Result<String, String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverviewData {
    pub status: DaemonStatus,
    pub traffic: Option<Traffic>,
    pub group: Option<ProxyGroup>,
    pub keys: Option<Vec<String>>,
    pub settings: Option<Settings>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProxiesData {
    pub group: Result<ProxyGroup, String>,
    pub keys: Result<Vec<String>, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SysProxyData {
    pub status: Result<SysProxyStatus, String>,
    pub config: Result<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionsData {
    pub payload: Result<ConnectionsPayload, String>,
    pub rules: Result<Vec<FirewallRule>, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppsData {
    pub status: Result<DaemonStatus, String>,
    pub apps: Result<Vec<Application>, String>,
    pub routed_apps: Result<Vec<String>, String>,
    pub procs: Result<Vec<ProcInfo>, String>,
    pub routed_pids: Result<Vec<i32>, String>,
    pub proxied: Result<Vec<ProxiedApp>, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct KeysData {
    pub keys: Result<Vec<String>, String>,
    pub subscriptions: Result<Vec<Subscription>, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogsData {
    pub console: Result<Vec<ConsoleLine>, String>,
    pub log: Result<Vec<String>, String>,
}

/// Progress emitted by the direct updater. The raw English updater message is
/// intentionally omitted; the UI maps `stage` to localized labels and renders
/// numeric download progress from these bounded fields only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateProgressEvent {
    pub stage: String,
    pub downloaded: Option<u64>,
    pub total: Option<u64>,
}

pub type UpdateProgressSink = Arc<dyn Fn(UpdateProgressEvent) + Send + Sync>;

/// Confirmed installation backend. Production uses singctl-update's direct
/// API (`ProductionUpdateInstaller`); synthetic CLI helpers use the
/// `UpdateRunner` implementation, which supports progress only as an
/// indeterminate phase.
pub trait ConfirmedUpdateInstaller: Send + Sync + 'static {
    fn install(
        &self,
        token: &str,
        cancel: Arc<AtomicBool>,
        progress: UpdateProgressSink,
    ) -> Result<UpdateActionReply, String>;
}

/// Production direct installer. Only progress/cancel are layered onto the
/// unmodified `RuntimeOptions::production()` trust settings.
pub struct ProductionUpdateInstaller;

impl ConfirmedUpdateInstaller for ProductionUpdateInstaller {
    fn install(
        &self,
        token: &str,
        cancel: Arc<AtomicBool>,
        progress: UpdateProgressSink,
    ) -> Result<UpdateActionReply, String> {
        let options = production_install_options(progress, cancel);
        let reply = singctl_update::install(options, token);
        Ok(UpdateActionReply {
            status: reply.status,
            message: reply.message,
            relaunch_started: false,
        })
    }
}

/// CLI bridge retained for check/later/skip and synthetic helper mocks in
/// tests. It cannot report progress or cancel mid-download.
impl ConfirmedUpdateInstaller for UpdateRunner {
    fn install(
        &self,
        token: &str,
        _cancel: Arc<AtomicBool>,
        _progress: UpdateProgressSink,
    ) -> Result<UpdateActionReply, String> {
        UpdateRunner::install(self, token)
    }
}

fn production_install_options(
    progress: UpdateProgressSink,
    cancel: Arc<AtomicBool>,
) -> singctl_update::RuntimeOptions {
    let mut options = singctl_update::RuntimeOptions::production();
    options.progress = Some(Arc::new(move |event: singctl_update::UpdateProgress| {
        progress(UpdateProgressEvent {
            stage: event.stage,
            downloaded: event.downloaded,
            total: event.total,
        });
    }));
    options.cancel = Some(cancel);
    options
}

pub trait BackendService: Send + Sync + 'static {
    fn execute(&self, request: Request) -> Response;

    fn register_update_cancel(&self, _token: &str, _flag: Arc<AtomicBool>) {}

    fn drain_update_progress(&self) -> Vec<UpdateProgressEvent> {
        Vec::new()
    }
}

/// Real backend: control socket, on-demand daemon start and current executable
/// update CLI.
pub struct RealService {
    control: ControlClient,
    updates: UpdateRunner,
    installer: Arc<dyn ConfirmedUpdateInstaller>,
    update_progress: Arc<Mutex<VecDeque<UpdateProgressEvent>>>,
    pending_cancel: Mutex<Option<(String, Arc<AtomicBool>)>>,
    daemon_program: Option<PathBuf>,
    daemon_timeout: Duration,
    daemon_poll: Duration,
    relaunch_target_override: Option<PathBuf>,
    daemon_launch_lock: Mutex<()>,
}

impl RealService {
    pub fn new(config_dir: std::path::PathBuf) -> Self {
        let updates = UpdateRunner::from_current_exe();
        let installer: Arc<dyn ConfirmedUpdateInstaller> = Arc::new(ProductionUpdateInstaller);
        Self::assemble(
            config_dir,
            updates,
            installer,
            std::env::current_exe().ok(),
            None,
            Duration::from_secs(10),
            Duration::from_millis(100),
        )
    }

    /// Synthetic CLI-helper constructor: check/later/skip and install use the
    /// supplied CLI runner (no direct progress/cancel; tests/mocks only).
    pub fn with_update_runner(config_dir: std::path::PathBuf, updates: UpdateRunner) -> Self {
        let installer: Arc<dyn ConfirmedUpdateInstaller> = Arc::new(updates.clone());
        Self::assemble(
            config_dir,
            updates,
            installer,
            std::env::current_exe().ok(),
            None,
            Duration::from_secs(10),
            Duration::from_millis(100),
        )
    }

    /// Explicit components for isolated embedding/tests. `daemon_program` is
    /// launched with `--daemon`; `relaunch_target` overrides `current_exe()` as
    /// the captured GUI executable path for updates. Uses the CLI runner for
    /// install; replace it via [`Self::with_confirmed_installer`] to test the
    /// direct progress/cancel path.
    pub fn with_runtime(
        config_dir: std::path::PathBuf,
        updates: UpdateRunner,
        daemon_program: Option<PathBuf>,
        relaunch_target: Option<PathBuf>,
        daemon_timeout: Duration,
        daemon_poll: Duration,
    ) -> Self {
        let installer: Arc<dyn ConfirmedUpdateInstaller> = Arc::new(updates.clone());
        Self::assemble(
            config_dir,
            updates,
            installer,
            daemon_program,
            relaunch_target,
            daemon_timeout,
            daemon_poll,
        )
    }

    fn assemble(
        config_dir: std::path::PathBuf,
        updates: UpdateRunner,
        installer: Arc<dyn ConfirmedUpdateInstaller>,
        daemon_program: Option<PathBuf>,
        relaunch_target: Option<PathBuf>,
        daemon_timeout: Duration,
        daemon_poll: Duration,
    ) -> Self {
        Self {
            control: ControlClient::new(config_dir),
            updates,
            installer,
            update_progress: Arc::new(Mutex::new(VecDeque::new())),
            pending_cancel: Mutex::new(None),
            daemon_program,
            daemon_timeout,
            daemon_poll,
            relaunch_target_override: relaunch_target,
            daemon_launch_lock: Mutex::new(()),
        }
    }

    pub fn with_confirmed_installer(
        mut self,
        installer: Arc<dyn ConfirmedUpdateInstaller>,
    ) -> Self {
        self.installer = installer;
        self
    }

    /// Runs a control mutation. If the first attempt fails because the socket
    /// is definitively absent, starts `singctl --daemon` on demand in this
    /// worker and retries once. Read-only polling/startup never calls this.
    fn control_action<T>(
        &self,
        action: impl Fn(&ControlClient) -> Result<T, String>,
    ) -> Result<T, String> {
        match self.control.socket_state() {
            crate::control::SocketState::Alive => action(&self.control),
            crate::control::SocketState::Absent => {
                self.start_daemon_for_action()?;
                action(&self.control)
            }
            crate::control::SocketState::Unknown(err) => Err(err),
        }
    }

    fn start_daemon_for_action(&self) -> Result<(), String> {
        if matches!(
            self.control.socket_state(),
            crate::control::SocketState::Alive
        ) {
            return Ok(());
        }
        let _guard = self
            .daemon_launch_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Another worker may have started the daemon while we waited.
        match self.control.socket_state() {
            crate::control::SocketState::Alive => return Ok(()),
            crate::control::SocketState::Unknown(err) => return Err(err),
            crate::control::SocketState::Absent => {}
        }
        let program = self.daemon_program.as_ref().ok_or_else(|| {
            "Служба Singctl не запущена, а путь к исполняемому файлу Singctl неизвестен. Запустите службу вручную.".to_string()
        })?;
        let meta = std::fs::symlink_metadata(program).map_err(|e| {
            format!(
                "Служба Singctl не запущена, а исполняемый файл {} недоступен: {e}",
                program.display()
            )
        })?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "Служба Singctl не запущена, а путь {} не является исполняемым файлом",
                program.display()
            ));
        }
        let mut cmd = std::process::Command::new(program);
        cmd.arg("--daemon")
            .env("SINGCTL_CONFIG_DIR", self.control.config_dir());
        // Never propagate key material or daemon-internal env through the GUI.
        for name in [
            "SINGCTL_KEY",
            "SINGCTL_KEYS",
            "SINGCTL_SUB",
            "SINGCTL_CLASH_SECRET",
            "SINGCTL_DAEMON_CHILD",
            "SINGCTL_DAEMON_LOCK_FD",
            "SINGCTL_DAEMON_CLASH_SECRET",
            "SINGCTL_GUI_SAFE_OFF",
            "SINGCTL_DAEMON_OFF",
        ] {
            cmd.env_remove(name);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Не удалось запустить службу Singctl ({} --daemon): {e}",
                program.display()
            )
        })?;
        let started = Instant::now();
        let mut exited: Option<std::process::ExitStatus> = None;
        let mut failed_exit_at: Option<Instant> = None;
        loop {
            match self.control.socket_state() {
                crate::control::SocketState::Alive => {
                    if exited.is_none() && child.try_wait().ok().flatten().is_none() {
                        let _ = thread::Builder::new()
                            .name("singctl-daemon-reaper".into())
                            .spawn(move || {
                                let _ = child.wait();
                            });
                    }
                    return Ok(());
                }
                crate::control::SocketState::Unknown(err) => return Err(err),
                crate::control::SocketState::Absent => {}
            }
            if exited.is_none()
                && let Ok(Some(status)) = child.try_wait()
            {
                exited = Some(status);
            }
            if let Some(status) = exited
                && !status.success()
            {
                // Another launcher (e.g. the root process) may hold the
                // lifetime lock while its daemon is still coming up. Give a
                // brief grace period for that socket before failing.
                let failed_at = *failed_exit_at.get_or_insert_with(Instant::now);
                if failed_at.elapsed() >= Duration::from_millis(250) {
                    return Err(format!(
                        "Служба Singctl не запустилась: --daemon завершился с кодом {:?}. Проверьте сохранённый профиль и журнал службы.",
                        status.code()
                    ));
                }
            }
            if started.elapsed() >= self.daemon_timeout {
                if exited.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(format!(
                    "Служба Singctl не ответила на {} за {} с после --daemon",
                    self.control.socket().display(),
                    self.daemon_timeout.as_secs()
                ));
            }
            thread::sleep(self.daemon_poll);
        }
    }

    fn install_with_relaunch(
        &self,
        token: &str,
        config_dir: &std::path::Path,
    ) -> Result<UpdateActionReply, String> {
        // Capture and verify the installed executable BEFORE replacement.
        // Linux /proc/self/exe can later report a deleted path; this target is
        // canonical and normalized up front.
        let target = match &self.relaunch_target_override {
            Some(path) => RelaunchTarget::capture_from_path(path),
            None => RelaunchTarget::capture_current(),
        }
        .map_err(|e| {
            format!("Не удалось определить установленный исполняемый файл Singctl для перезапуска; установка не начата: {e}")
        })?;
        self.update_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let cancel = self
            .pending_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|(registered, _)| registered == token)
            .map(|(_, flag)| flag)
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let progress_queue = self.update_progress.clone();
        let progress: UpdateProgressSink = Arc::new(move |event| {
            let mut queue = progress_queue.lock().unwrap_or_else(|e| e.into_inner());
            if queue.len() >= 64 {
                queue.pop_front();
            }
            queue.push_back(event);
        });
        let mut reply = self.installer.install(token, cancel, progress)?;
        if reply.status != "installed" {
            return Ok(reply);
        }
        // The updater already preserved/restarted the daemon as appropriate.
        // Never touch service state here. Only after verifying the new file and
        // successfully spawning the new GUI may the UI close the old window.
        match target
            .verify_after_install()
            .and_then(|_| target.spawn_new_gui(Some(config_dir)))
        {
            Ok(()) => {
                reply.relaunch_started = true;
                let base = reply.message.trim();
                reply.message = if base.is_empty() {
                    "Обновление установлено. Новый Singctl запущен.".into()
                } else {
                    format!("{base} Новый Singctl запущен.")
                };
            }
            Err(err) => {
                reply.relaunch_started = false;
                let base = reply.message.trim();
                let suffix = format!(
                    "Обновление установлено, но новый Singctl не запущен: {err}. Закройте это окно и запустите Singctl вручную."
                );
                reply.message = if base.is_empty() {
                    suffix
                } else {
                    format!("{base} {suffix}")
                };
            }
        }
        Ok(reply)
    }

    fn operation(&self, request: Request) -> Response {
        match request {
            Request::SetMode(mode) => {
                let kind = OperationKind::Mode;
                if !matches!(mode.as_str(), "off" | "proxy" | "vpn") {
                    return op(kind, Err(format!("неизвестный режим: {mode:?}")));
                }
                let result = if mode == "off" {
                    // Never start a missing daemon merely to stop it.
                    self.control.set_mode("off")
                } else {
                    self.control_action(|c| c.set_mode(&mode))
                };
                op(
                    kind,
                    result.map(|_| match mode.as_str() {
                        "off" => "Подключение остановлено".into(),
                        "proxy" => "Прокси включён".into(),
                        "vpn" => "VPN включён".into(),
                        _ => "Режим изменён".into(),
                    }),
                )
            }
            Request::StopService => op(
                OperationKind::StopService,
                self.control
                    .stop_service()
                    .map(|_| "Служба Singctl остановлена".into()),
            ),
            Request::SelectProxy(tag) => op(
                OperationKind::SelectProxy,
                self.control_action(|c| c.proxy_select(&tag)).map(|_| {
                    if tag == "auto" {
                        "Автоматический выбор включён".into()
                    } else {
                        "Сервер закреплён".into()
                    }
                }),
            ),
            Request::SysProxySetMode(mode) => {
                let kind = OperationKind::SysProxySetMode;
                if !matches!(mode.as_str(), "off" | "exclude" | "include") {
                    return op(
                        kind,
                        Err(format!("неизвестный режим системного прокси: {mode:?}")),
                    );
                }
                op(
                    kind,
                    self.control_action(|c| c.sysproxy_set_mode(&mode))
                        .map(|_| "Режим системного прокси применён".into()),
                )
            }
            Request::SysProxyImport(text) => {
                let kind = OperationKind::SysProxyImport;
                if text.trim().is_empty() {
                    return op(kind, Err("Введите правила для импорта".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.sysproxy_import(&text))
                        .map(|_| "Правила импортированы и применены".into()),
                )
            }
            Request::SysProxyReclaimPort => op(
                OperationKind::SysProxyReclaimPort,
                self.control
                    .sysproxy_reclaim_port()
                    .map(|_| "Старый агент PAC остановлен, порт освобождён".into()),
            ),
            Request::CloseConnection(id) => {
                let kind = OperationKind::CloseConnection;
                if id.trim().is_empty() {
                    return op(kind, Err("Не указан идентификатор соединения".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.close_connection(&id))
                        .map(|_| "Соединение закрыто".into()),
                )
            }
            Request::AddFirewall(rule) => {
                let kind = OperationKind::AddFirewall;
                let rule = match normalize_firewall_rule(rule) {
                    Ok(rule) => rule,
                    Err(err) => return op(kind, Err(err)),
                };
                op(
                    kind,
                    self.control_action(|c| c.firewall_add(&rule))
                        .map(|_| "Правило добавлено".into()),
                )
            }
            Request::RemoveFirewall(id) => {
                let kind = OperationKind::RemoveFirewall;
                if id.trim().is_empty() {
                    return op(kind, Err("Не указан идентификатор правила".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.firewall_remove(&id))
                        .map(|_| "Правило удалено".into()),
                )
            }
            Request::AppRoute(bundle) => op(
                OperationKind::AppRoute,
                self.control_action(|c| c.app_route(&bundle))
                    .map(|_| "Приложение направлено через прокси".into()),
            ),
            Request::AppUnroute(bundle) => op(
                OperationKind::AppUnroute,
                self.control_action(|c| c.app_unroute(&bundle))
                    .map(|_| "Правило приложения снято".into()),
            ),
            Request::AppSetEnabled { bundle_id, enabled } => op(
                OperationKind::AppSetEnabled,
                self.control_action(|c| c.app_set_enabled(&bundle_id, enabled))
                    .map(|_| {
                        if enabled {
                            "Приложение включено в маршрутизацию".into()
                        } else {
                            "Приложение отключено".into()
                        }
                    }),
            ),
            Request::AppRemove(bundle) => op(
                OperationKind::AppRemove,
                self.control_action(|c| c.app_remove(&bundle))
                    .map(|_| "Приложение удалено из списка".into()),
            ),
            Request::AppLaunch(bundle) => op(
                OperationKind::AppLaunch,
                self.control_action(|c| c.app_launch(&bundle))
                    .map(|pid| format!("Приложение запущено (PID {pid})")),
            ),
            Request::ProcRoute(pid) => op(
                OperationKind::ProcRoute,
                self.control_action(|c| c.proc_route(pid))
                    .map(|_| format!("Процесс {pid} направлен через прокси")),
            ),
            Request::ProcUnroute(pid) => op(
                OperationKind::ProcUnroute,
                self.control_action(|c| c.proc_unroute(pid))
                    .map(|_| format!("Маршрут процесса {pid} снят")),
            ),
            Request::ProcKill(pid) => op(
                OperationKind::ProcKill,
                self.control_action(|c| c.proc_kill(pid))
                    .map(|_| format!("Процесс {pid} завершён")),
            ),
            Request::ProcRestart(pid) => op(
                OperationKind::ProcRestart,
                self.control_action(|c| c.proc_restart(pid))
                    .map(|new_pid| format!("Процесс перезапущен (PID {new_pid})")),
            ),
            Request::ProcLaunch(argv) => {
                let kind = OperationKind::ProcLaunch;
                if argv.is_empty() {
                    return op(kind, Err("Укажите команду для запуска".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.proc_launch(&argv))
                        .map(|pid| format!("Команда запущена (PID {pid})")),
                )
            }
            Request::AddKey(link) => {
                let kind = OperationKind::AddKey;
                let link = link.trim();
                if link.is_empty() {
                    return op(kind, Err("Вставьте ссылку ключа".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.keys_add(link))
                        .map(|_| "Ключ добавлен".into()),
                )
            }
            Request::AddConfig(config) => {
                let kind = OperationKind::AddConfig;
                if config.trim().is_empty() {
                    return op(kind, Err("Вставьте конфигурацию WireGuard".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.keys_add_config(&config))
                        .map(|_| "Конфигурация добавлена".into()),
                )
            }
            Request::RemoveKey(index) => op(
                OperationKind::RemoveKey,
                self.control_action(|c| c.keys_remove(index))
                    .map(|_| "Ключ удалён".into()),
            ),
            Request::RenameKey { index, name } => {
                let kind = OperationKind::RenameKey;
                if name.trim().is_empty() {
                    return op(kind, Err("Введите новое название ключа".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.keys_rename(index, &name))
                        .map(|_| "Ключ переименован".into()),
                )
            }
            Request::AddSubscription(url) => {
                let kind = OperationKind::AddSubscription;
                let url = url.trim();
                if url.is_empty() {
                    return op(kind, Err("Введите URL подписки".into()));
                }
                op(
                    kind,
                    self.control_action(|c| c.sub_add(url))
                        .map(|_| "Подписка добавлена".into()),
                )
            }
            Request::RemoveSubscription(url) => op(
                OperationKind::RemoveSubscription,
                self.control_action(|c| c.sub_remove(&url))
                    .map(|_| "Подписка удалена".into()),
            ),
            Request::UpdateSubscriptions => op(
                OperationKind::UpdateSubscriptions,
                self.control_action(|c| c.sub_update()).map(|changed| {
                    if changed > 0 {
                        format!("Подписки обновлены, изменений: {changed}")
                    } else {
                        "Подписки проверены, изменений нет".into()
                    }
                }),
            ),
            Request::SaveSettings(settings) => op(
                OperationKind::SaveSettings,
                self.control_action(|c| c.settings_set(&settings))
                    .map(|_| "Настройки применены".into()),
            ),
            Request::OpenReleaseUrl(url) => {
                op(OperationKind::OpenReleaseUrl, open_release_url(&url))
            }
            _ => op(
                OperationKind::Mode,
                Err("внутренняя ошибка маршрутизации запроса".into()),
            ),
        }
    }
}

fn op(kind: OperationKind, result: Result<String, String>) -> Response {
    Response::Operation { kind, result }
}

fn normalize_firewall_rule(mut rule: FirewallRule) -> Result<FirewallRule, String> {
    if !matches!(rule.action.as_str(), "block" | "allow") {
        return Err("Действие правила должно быть block или allow".into());
    }
    let fields = [
        rule.domain.as_deref().unwrap_or("").trim().to_string(),
        rule.cidr.as_deref().unwrap_or("").trim().to_string(),
        rule.process.as_deref().unwrap_or("").trim().to_string(),
    ];
    if fields.iter().filter(|v| !v.is_empty()).count() != 1 {
        return Err("Правило должно задавать ровно одно: домен, CIDR или процесс".into());
    }
    rule.domain = (!fields[0].is_empty()).then(|| fields[0].clone());
    rule.cidr = (!fields[1].is_empty()).then(|| fields[1].clone());
    rule.process = (!fields[2].is_empty()).then(|| fields[2].clone());
    Ok(rule)
}

/// Only release pages in the project's own GitHub repository may be opened.
pub fn validate_release_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() || url.len() > 512 || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Некорректная ссылка на релиз".into());
    }
    let allowed = url.starts_with("https://github.com/ZeiZel/singctl-proxy/releases");
    if !allowed {
        return Err("Ссылка не относится к релизам ZeiZel/singctl-proxy".into());
    }
    Ok(())
}

fn open_release_url(url: &str) -> Result<String, String> {
    validate_release_url(url)?;
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Err("Открытие ссылок поддерживается только на macOS и Linux".into());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        std::process::Command::new(program)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| "Ссылка на релиз открыта в браузере".into())
            .map_err(|e| format!("Не удалось открыть ссылку: {e}"))
    }
}

impl BackendService for RealService {
    fn register_update_cancel(&self, token: &str, flag: Arc<AtomicBool>) {
        *self
            .pending_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((token.to_string(), flag));
    }

    fn drain_update_progress(&self) -> Vec<UpdateProgressEvent> {
        self.update_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    fn execute(&self, request: Request) -> Response {
        match request {
            Request::LoadOverview => Response::Overview((|| {
                let status = self.control.status()?;
                let traffic = self.control.traffic().ok();
                let group = self.control.proxy_group().ok();
                let keys = self.control.keys_get().ok();
                let settings = self.control.settings_get().ok();
                Ok(OverviewData {
                    status,
                    traffic,
                    group,
                    keys,
                    settings,
                })
            })()),
            Request::LoadProxies => Response::Proxies(Ok(ProxiesData {
                group: self.control.proxy_group(),
                keys: self.control.keys_get(),
            })),
            Request::LoadSysProxy => Response::SysProxy(Ok(SysProxyData {
                status: self.control.sysproxy_status(),
                config: self.control.sysproxy_config(),
            })),
            Request::LoadConnections => Response::Connections(Ok(ConnectionsData {
                payload: self.control.connections(),
                rules: self.control.firewall_list(),
            })),
            Request::LoadApps => Response::Apps(Ok(AppsData {
                status: self.control.status(),
                apps: self.control.app_list(),
                routed_apps: self.control.app_list_routed(),
                procs: self.control.proc_list(),
                routed_pids: self.control.proc_list_routed(),
                proxied: self.control.app_list_proxied(),
            })),
            Request::LoadKeys => Response::Keys(Ok(KeysData {
                keys: self.control.keys_get(),
                subscriptions: self.control.sub_list(),
            })),
            Request::LoadLogs { console_since } => Response::Logs(Ok(LogsData {
                console: self.control.console_poll(console_since),
                log: self.control.read_log_tail(),
            })),
            Request::LoadSettings => Response::Settings(self.control.settings_get()),
            Request::UpdateCheck { auto } => Response::UpdateCheck {
                auto,
                result: self.updates.check(auto),
            },
            Request::UpdateInstall(token) => {
                if let Err(e) = validate_token(&token) {
                    return Response::UpdateAction {
                        kind: UpdateActionKind::Install,
                        result: Err(e),
                    };
                }
                Response::UpdateAction {
                    kind: UpdateActionKind::Install,
                    result: self.install_with_relaunch(&token, self.control.config_dir()),
                }
            }
            Request::UpdateLater(token) => Response::UpdateAction {
                kind: UpdateActionKind::Later,
                result: self.updates.later(&token),
            },
            Request::UpdateSkip(token) => Response::UpdateAction {
                kind: UpdateActionKind::Skip,
                result: self.updates.skip(&token),
            },
            other => self.operation(other),
        }
    }
}

/// Worker pool used by the GPUI view. Requests run on named OS threads so a
/// slow subscription refresh can never block STATUS polling or the UI loop.
pub struct WorkerPool {
    service: Arc<dyn BackendService>,
    completions: Arc<Mutex<Vec<(u64, Response)>>>,
    active: Arc<(Mutex<usize>, Condvar)>,
    max_active: usize,
}

impl WorkerPool {
    pub fn new(service: Arc<dyn BackendService>) -> Self {
        Self {
            service,
            completions: Arc::new(Mutex::new(Vec::new())),
            active: Arc::new((Mutex::new(0), Condvar::new())),
            max_active: 12,
        }
    }

    pub fn dispatch(&self, epoch: u64, request: Request) -> bool {
        {
            let (lock, _) = &*self.active;
            let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *active >= self.max_active {
                return false;
            }
            *active += 1;
        }
        let service = self.service.clone();
        let completions = self.completions.clone();
        let active = self.active.clone();
        let spawned = thread::Builder::new()
            .name("singctl-ui-worker".into())
            .spawn(move || {
                let response = service.execute(request);
                completions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((epoch, response));
                let (lock, cvar) = &*active;
                let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                *count = count.saturating_sub(1);
                cvar.notify_all();
            });
        if spawned.is_err() {
            let (lock, cvar) = &*self.active;
            let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            cvar.notify_all();
            return false;
        }
        true
    }

    pub fn drain(&self) -> Vec<(u64, Response)> {
        std::mem::take(&mut *self.completions.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn register_update_cancel(&self, token: &str, flag: Arc<AtomicBool>) {
        self.service.register_update_cancel(token, flag);
    }

    pub fn drain_update_progress(&self) -> Vec<UpdateProgressEvent> {
        self.service.drain_update_progress()
    }

    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.active;
        let deadline = Instant::now() + timeout;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, result) = cvar
                .wait_timeout(count, remaining)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if result.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }
}

/// Backend used when the config directory cannot be resolved. Every request
/// fails closed with the concrete configuration error.
pub struct UnavailableService {
    message: String,
}

impl UnavailableService {
    pub fn new(message: String) -> Self {
        Self { message }
    }
}

impl BackendService for UnavailableService {
    fn execute(&self, request: Request) -> Response {
        let error = self.message.clone();
        match request {
            Request::UpdateCheck { auto } => Response::UpdateCheck {
                auto,
                result: Err(error),
            },
            Request::UpdateInstall(_) | Request::UpdateLater(_) | Request::UpdateSkip(_) => {
                let kind = match request {
                    Request::UpdateInstall(_) => UpdateActionKind::Install,
                    Request::UpdateLater(_) => UpdateActionKind::Later,
                    _ => UpdateActionKind::Skip,
                };
                Response::UpdateAction {
                    kind,
                    result: Err(error),
                }
            }
            Request::LoadSettings => Response::Settings(Err(error)),
            Request::LoadOverview => Response::Overview(Err(error)),
            Request::LoadProxies => Response::Proxies(Err(error)),
            Request::LoadSysProxy => Response::SysProxy(Err(error)),
            Request::LoadConnections => Response::Connections(Err(error)),
            Request::LoadApps => Response::Apps(Err(error)),
            Request::LoadKeys => Response::Keys(Err(error)),
            Request::LoadLogs { .. } => Response::Logs(Err(error)),
            _ => Response::Operation {
                kind: OperationKind::Mode,
                result: Err(error),
            },
        }
    }
}

/// Deterministic synthetic backend for `SINGCTL_UI_PREVIEW=1`. It is always
/// labelled as preview in the UI and never touches sockets, files or networks.
pub struct PreviewService;

impl BackendService for PreviewService {
    fn execute(&self, request: Request) -> Response {
        let status = DaemonStatus {
            pid: 4242,
            mode: "proxy".into(),
            started_at: "2026-12-21T10:00:00Z".into(),
            netext_supported: cfg!(target_os = "macos"),
            netext_available: false,
            vpn_fail_closed: true,
            ..Default::default()
        };
        let settings = Settings {
            socks_port: 1080,
            clash_enabled: true,
            clash_addr: "127.0.0.1:9090".into(),
            url_test_url: "http://www.gstatic.com/generate_204".into(),
            url_test_interval: "3m".into(),
            url_test_tolerance: 50,
            save_profile: true,
            autostart_mode: "proxy".into(),
            vpn_fail_closed: Some(true),
        };
        let group = || ProxyGroup {
            available: true,
            auto: false,
            selected: "proxy-1".into(),
            members: vec![
                ProxyMember {
                    tag: "proxy-0".into(),
                    index: 0,
                    name: "Финляндия · Хельсинки".into(),
                    delay: 42,
                    error: None,
                },
                ProxyMember {
                    tag: "proxy-1".into(),
                    index: 1,
                    name:
                        "Германия · Франкфурт (очень длинное название сервера для проверки обрезки)"
                            .into(),
                    delay: 37,
                    error: None,
                },
                ProxyMember {
                    tag: "proxy-2".into(),
                    index: 2,
                    name: "Нидерланды · Амстердам".into(),
                    delay: 0,
                    error: Some("timeout".into()),
                },
                ProxyMember {
                    tag: "proxy-3".into(),
                    index: 3,
                    name: "Турция · Стамбул".into(),
                    delay: 118,
                    error: None,
                },
            ],
        };
        let links = || {
            vec![
                "vless://demo-secret-0001@fi.example.test:443#demo".to_string(),
                "vless://demo-secret-0002@de.example.test:443#demo".to_string(),
                "vless://demo-secret-0003@nl.example.test:443#demo".to_string(),
            ]
        };
        let subscriptions = || {
            vec![Subscription {
                url: "https://panel.example.test/sub?token=demo-secret".into(),
                title: "Рабочая подписка".into(),
                added_at: "2026-12-01T09:00:00Z".into(),
                last_update: "2026-12-21T09:45:00Z".into(),
                last_error: String::new(),
                links: vec!["vless://demo-secret-0001@fi.example.test:443#demo".into()],
                meta: SubscriptionMeta {
                    title: "Рабочая подписка".into(),
                    total: 100 * 1024 * 1024 * 1024,
                    upload: 4 * 1024 * 1024 * 1024,
                    download: 21 * 1024 * 1024 * 1024,
                    ..Default::default()
                },
            }]
        };
        let denied = |kind: OperationKind| Response::Operation {
            kind,
            result: Err("Режим предпросмотра: действие не отправлено службе".into()),
        };
        match request {
            Request::LoadOverview => Response::Overview(Ok(OverviewData {
                status,
                traffic: Some(Traffic { up: 148_000_000, down: 1_240_000_000 }),
                group: Some(group()),
                keys: Some(links()),
                settings: Some(settings),
            })),
            Request::LoadProxies => Response::Proxies(Ok(ProxiesData { group: Ok(group()), keys: Ok(links()) })),
            Request::LoadSettings => Response::Settings(Ok(settings)),
            Request::LoadSysProxy => Response::SysProxy(Ok(SysProxyData {
                status: Ok(SysProxyStatus {
                    mode: "exclude".into(),
                    saved_mode: "exclude".into(),
                    service: "Wi-Fi".into(),
                    pac_url: "http://127.0.0.1:43121/proxy.pac".into(),
                    pac_server_up: true,
                    domain_count: 9,
                }),
                config: Ok("[settings]\nmode = exclude\nservice = Wi-Fi\nhost = 127.0.0.1\nport = 2080\nbypass_plain_hostnames = true\n\n[proxy]\n*.github.com\n\n[direct]\n*.ru\n*.local\n10.0.0.0/8\n".into()),
            })),
            Request::LoadConnections => Response::Connections(Ok(ConnectionsData {
                payload: Ok(ConnectionsPayload {
                    state: "active".into(),
                    rows: vec![
                        ConnectionRow { id: "demo-conn-1".into(), app: "Safari".into(), process: "Safari".into(), host: "example.org".into(), port: "443".into(), network: "tcp".into(), rule: "match".into(), chain: vec!["proxy".into(), "proxy-1".into()], upload: 14_200, download: 380_500, start: "2026-12-21T11:20:00Z".into() },
                        ConnectionRow { id: "demo-conn-2".into(), app: "Telegram".into(), process: "Telegram".into(), host: "149.154.167.50".into(), port: "443".into(), network: "tcp".into(), rule: "final".into(), chain: vec!["proxy".into(), "proxy-1".into()], upload: 4_100, download: 62_000, start: "2026-12-21T11:21:00Z".into() },
                    ],
                    apps: vec![ConnectionAppTotal { app: "Safari".into(), upload: 14_200, download: 380_500, count: 1 }, ConnectionAppTotal { app: "Telegram".into(), upload: 4_100, download: 62_000, count: 1 }],
                    dests: vec![ConnectionDestTotal { host: "example.org".into(), upload: 14_200, download: 380_500, count: 1 }],
                    detail: None,
                }),
                rules: Ok(vec![FirewallRule { id: "rule-1".into(), action: "block".into(), domain: Some("ads.example.test".into()), ..Default::default() }]),
            })),
            Request::LoadApps => Response::Apps(Ok(AppsData {
                status: Ok(status),
                apps: Ok(vec![Application { name: "Safari".into(), bundle_id: "com.apple.Safari".into(), running: true, pids: vec![501] }]),
                routed_apps: Ok(vec!["com.apple.Safari".into()]),
                procs: Ok(vec![ProcInfo { pid: 501, name: "Safari".into(), ports: ":443".into(), children: 3 }]),
                routed_pids: Ok(vec![501]),
                proxied: Ok(vec![ProxiedApp { bundle_id: "com.apple.Safari".into(), name: "Safari".into(), enabled: true, running: true }]),
            })),
            Request::LoadKeys => Response::Keys(Ok(KeysData { keys: Ok(links()), subscriptions: Ok(subscriptions()) })),
            Request::LoadLogs { .. } => Response::Logs(Ok(LogsData {
                console: Ok(vec![ConsoleLine { id: 1, pid: 501, app: "Safari".into(), stream: "stdout".into(), text: "Демонстрационная строка вывода приложения".into() }]),
                log: Ok(vec![
                    "INFO[0001] inbound/tun started".into(),
                    "WARN[0002] urltest: node proxy-2 timeout".into(),
                    "ERROR[0003] demo error line".into(),
                ]),
            })),
            Request::UpdateCheck { auto } => Response::UpdateCheck {
                auto,
                result: Ok(UpdateCheck {
                    status: "available".into(),
                    version: "1.19.0".into(),
                    current: crate::VERSION.into(),
                    size: 28_700_000,
                    notes: "Исправлена проверка обновлений, ускорен запуск и обновлены правила системного прокси.".into(),
                    url: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0".into(),
                    token: "preview-offer-token".into(),
                    message: String::new(),
                    ..Default::default()
                }),
            },
            Request::UpdateLater(_) => Response::UpdateAction {
                kind: UpdateActionKind::Later,
                result: Ok(UpdateActionReply { status: "deferred".into(), message: "Предпросмотр: выбор не сохранён".into(), relaunch_started: false }),
            },
            Request::UpdateSkip(_) => Response::UpdateAction {
                kind: UpdateActionKind::Skip,
                result: Ok(UpdateActionReply { status: "deferred".into(), message: "Предпросмотр: выбор не сохранён".into(), relaunch_started: false }),
            },
            Request::UpdateInstall(_) => Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply { status: "error".into(), message: "Предпросмотр: установка не выполнялась".into(), relaunch_started: false }),
            },
            Request::SetMode(_) => denied(OperationKind::Mode),
            Request::StopService => denied(OperationKind::StopService),
            Request::SelectProxy(_) => denied(OperationKind::SelectProxy),
            Request::SysProxySetMode(_) => denied(OperationKind::SysProxySetMode),
            Request::SysProxyImport(_) => denied(OperationKind::SysProxyImport),
            Request::SysProxyReclaimPort => denied(OperationKind::SysProxyReclaimPort),
            Request::CloseConnection(_) => denied(OperationKind::CloseConnection),
            Request::AddFirewall(_) => denied(OperationKind::AddFirewall),
            Request::RemoveFirewall(_) => denied(OperationKind::RemoveFirewall),
            Request::AppRoute(_) => denied(OperationKind::AppRoute),
            Request::AppUnroute(_) => denied(OperationKind::AppUnroute),
            Request::AppSetEnabled { .. } => denied(OperationKind::AppSetEnabled),
            Request::AppRemove(_) => denied(OperationKind::AppRemove),
            Request::AppLaunch(_) => denied(OperationKind::AppLaunch),
            Request::ProcRoute(_) => denied(OperationKind::ProcRoute),
            Request::ProcUnroute(_) => denied(OperationKind::ProcUnroute),
            Request::ProcKill(_) => denied(OperationKind::ProcKill),
            Request::ProcRestart(_) => denied(OperationKind::ProcRestart),
            Request::ProcLaunch(_) => denied(OperationKind::ProcLaunch),
            Request::AddKey(_) => denied(OperationKind::AddKey),
            Request::AddConfig(_) => denied(OperationKind::AddConfig),
            Request::RemoveKey(_) => denied(OperationKind::RemoveKey),
            Request::RenameKey { .. } => denied(OperationKind::RenameKey),
            Request::AddSubscription(_) => denied(OperationKind::AddSubscription),
            Request::RemoveSubscription(_) => denied(OperationKind::RemoveSubscription),
            Request::UpdateSubscriptions => denied(OperationKind::UpdateSubscriptions),
            Request::SaveSettings(_) => denied(OperationKind::SaveSettings),
            Request::OpenReleaseUrl(_) => denied(OperationKind::OpenReleaseUrl),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Settings;
    use crate::update::UpdateRunner;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Condvar;
    use std::time::Instant;

    fn fake_control_server(
        dir: &std::path::Path,
        replies: &[&'static str],
    ) -> (thread::JoinHandle<Vec<String>>, std::path::PathBuf) {
        let listener = UnixListener::bind(dir.join("control.sock")).unwrap();
        let replies: Vec<&'static str> = replies.to_vec();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = captured.clone();
        let handle = thread::spawn(move || {
            for reply in replies {
                // Ignore liveness-probe connections that connect and close
                // without sending a command.
                loop {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut buf = [0u8; 65536];
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        continue;
                    }
                    let line = String::from_utf8_lossy(&buf[..n]).trim_end().to_string();
                    captured_thread.lock().unwrap().push(line);
                    stream.write_all(reply.as_bytes()).unwrap();
                    break;
                }
            }
            captured.lock().unwrap().clone()
        });
        (handle, dir.join("control.sock"))
    }

    fn dummy_update_runner(dir: &std::path::Path) -> UpdateRunner {
        UpdateRunner::with_program(dir.join("no-update-program-in-this-test"))
    }

    #[test]
    fn real_service_reads_117_contract_over_loopback_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let replies = [
            r#"{"pid":77,"mode":"proxy","started_at":"2026-12-21T10:00:00Z","netext_supported":true,"netext_available":false}"#,
            r#"{"up":120,"down":3400}"#,
            r#"{"available":true,"auto":false,"selected":"proxy-0","members":[{"tag":"proxy-0","index":0,"name":"Тест","delay":35}]}"#,
            "vless://secret@example.test:443#A\nvless://secret2@example.test:443#B",
            r#"{"SocksPort":1080,"ClashEnabled":true,"ClashAddr":"127.0.0.1:9090","URLTestURL":"http://example.test/204","URLTestInterval":"3m","URLTestTolerance":50,"SaveProfile":false,"AutostartMode":"proxy","VPNFailClosed":true}"#,
        ];
        let (server, _socket) = fake_control_server(tmp.path(), &replies);
        let svc = RealService::with_update_runner(
            tmp.path().to_path_buf(),
            dummy_update_runner(tmp.path()),
        );
        let response = svc.execute(Request::LoadOverview);
        let commands = server.join().unwrap();
        assert_eq!(
            commands,
            [
                "STATUS",
                "TRAFFIC",
                "PROXY-GROUP",
                "KEYS-GET",
                "SETTINGS-GET"
            ]
        );
        match response {
            Response::Overview(Ok(data)) => {
                assert_eq!(data.status.pid, 77);
                assert_eq!(data.status.mode, "proxy");
                assert_eq!(data.traffic.unwrap().down, 3400);
                assert_eq!(data.group.unwrap().members[0].name, "Тест");
                assert_eq!(data.keys.unwrap().len(), 2);
                assert_eq!(data.settings.unwrap().vpn_fail_closed, Some(true));
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn real_service_mutations_use_exact_verbs_and_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _) = fake_control_server(tmp.path(), &["OK\n", "ERR daemon refused\n"]);
        let svc = RealService::with_update_runner(
            tmp.path().to_path_buf(),
            dummy_update_runner(tmp.path()),
        );
        let ok = svc.execute(Request::SetMode("vpn".into()));
        match ok {
            Response::Operation {
                kind: OperationKind::Mode,
                result: Ok(_),
            } => {}
            other => panic!("unexpected: {other:?}"),
        }
        let err = svc.execute(Request::CloseConnection("conn-1".into()));
        match err {
            Response::Operation {
                kind: OperationKind::CloseConnection,
                result: Err(e),
            } => {
                assert_eq!(e, "daemon refused");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let commands = server.join().unwrap();
        assert_eq!(commands[0], "MODE vpn");
        assert_eq!(commands[1], "CONNECTION-CLOSE conn-1");
    }

    #[test]
    fn add_firewall_rejects_ambiguous_rule_before_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let svc = RealService::with_update_runner(
            tmp.path().to_path_buf(),
            dummy_update_runner(tmp.path()),
        );
        let rule = FirewallRule {
            id: String::new(),
            action: "block".into(),
            domain: Some("a.test".into()),
            cidr: Some("10.0.0.0/8".into()),
            process: None,
        };
        match svc.execute(Request::AddFirewall(rule)) {
            Response::Operation {
                kind: OperationKind::AddFirewall,
                result: Err(e),
            } => {
                assert!(e.contains("ровно одно"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    struct GatedService {
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl BackendService for GatedService {
        fn execute(&self, request: Request) -> Response {
            match request {
                Request::LoadOverview => {
                    let (lock, cvar) = &*self.gate;
                    let mut open = lock.lock().unwrap();
                    while !*open {
                        open = cvar.wait(open).unwrap();
                    }
                    Response::Overview(Err("slow-done".into()))
                }
                Request::LoadSettings => Response::Settings(Ok(Settings::default())),
                _ => Response::Operation {
                    kind: OperationKind::Mode,
                    result: Ok("ok".into()),
                },
            }
        }
    }

    #[test]
    fn worker_pool_keeps_fast_requests_unblocked_by_slow_one() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let pool = WorkerPool::new(Arc::new(GatedService { gate: gate.clone() }));
        assert!(pool.dispatch(0, Request::LoadOverview));
        assert!(pool.dispatch(0, Request::LoadSettings));
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while seen.is_empty() && Instant::now() < deadline {
            seen.extend(pool.drain().into_iter().map(|(_, r)| r));
            thread::sleep(Duration::from_millis(5));
        }
        assert!(seen.iter().any(|r| matches!(r, Response::Settings(Ok(_)))));
        assert!(!seen.iter().any(|r| matches!(r, Response::Overview(_))));
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        assert!(pool.wait_idle(Duration::from_secs(2)));
        seen.extend(pool.drain().into_iter().map(|(_, r)| r));
        assert!(
            seen.iter()
                .any(|r| matches!(r, Response::Overview(Err(e)) if e == "slow-done"))
        );
    }

    #[test]
    fn preview_backend_is_synthetic_and_denies_real_mutations() {
        let svc = PreviewService;
        match svc.execute(Request::LoadOverview) {
            Response::Overview(Ok(data)) => {
                assert_eq!(data.status.pid, 4242);
                assert!(data.status.mode == "proxy");
            }
            other => panic!("unexpected: {other:?}"),
        }
        match svc.execute(Request::SetMode("off".into())) {
            Response::Operation {
                kind: OperationKind::Mode,
                result: Err(e),
            } => {
                assert!(e.contains("предпросмотра"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match svc.execute(Request::OpenReleaseUrl(
            "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0".into(),
        )) {
            Response::Operation {
                kind: OperationKind::OpenReleaseUrl,
                result: Err(e),
            } => assert!(e.contains("предпросмотра")),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(svc.drain_update_progress().is_empty());
    }

    #[test]
    fn unavailable_service_fails_closed_with_specific_error() {
        let svc = UnavailableService::new("SINGCTL_CONFIG_DIR не задан".into());
        match svc.execute(Request::LoadOverview) {
            Response::Overview(Err(e)) => assert!(e.contains("SINGCTL_CONFIG_DIR")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn release_url_allowlist_rejects_foreign_hosts_and_schemes() {
        assert!(
            validate_release_url("https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0")
                .is_ok()
        );
        assert!(
            validate_release_url("https://evil.example/ZeiZel/singctl-proxy/releases").is_err()
        );
        assert!(validate_release_url("http://github.com/ZeiZel/singctl-proxy/releases").is_err());
        assert!(
            validate_release_url("https://github.com/ZeiZel/singctl-proxy/releases --flag")
                .is_err()
        );
        assert!(validate_release_url("").is_err());
    }

    fn write_exec(path: &std::path::Path, body: &str) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn wait_for_file(path: &std::path::Path, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn gui_marker_script(marker: &std::path::Path) -> String {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}.args\"\nprintf '%s\\n' \"$SINGCTL_CONFIG_DIR\" > \"{}.env\"\n",
            marker.display(),
            marker.display()
        )
    }

    #[test]
    fn update_install_relaunches_verified_new_gui_and_reports_started() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        fs::create_dir_all(&config).unwrap();
        let gui = tmp.path().join("bin").join("singctl");
        write_exec(&gui, "#!/bin/sh\nexit 0\n");
        let marker = tmp.path().join("relaunch-marker");
        let new_script = gui_marker_script(&marker);
        let helper = tmp.path().join("fake-update-helper");
        // Simulate the real updater replacing the installed executable before
        // reporting installed.
        write_exec(
            &helper,
            &format!(
                "#!/bin/sh\ncat > \"{}\" <<'NEWGUI'\n{}NEWGUI\nchmod 700 \"{}\"\nprintf '%s\\n' '{{\"status\":\"installed\",\"message\":\"Обновлено\"}}'\n",
                gui.display(),
                new_script,
                gui.display()
            ),
        );
        let svc = RealService::with_runtime(
            config.clone(),
            UpdateRunner::with_program(helper),
            None,
            Some(gui.clone()),
            Duration::from_millis(100),
            Duration::from_millis(10),
        );
        match svc.execute(Request::UpdateInstall("digest-1".into())) {
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(reply),
            } => {
                assert_eq!(reply.status, "installed");
                assert!(reply.relaunch_started);
                assert!(reply.message.contains("Новый Singctl запущен"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        let args = wait_for_file(
            &tmp.path().join("relaunch-marker.args"),
            Duration::from_secs(2),
        );
        let env = wait_for_file(
            &tmp.path().join("relaunch-marker.env"),
            Duration::from_secs(2),
        );
        assert_eq!(args, "gui\n");
        assert_eq!(env, format!("{}\n", config.display()));
        let mode = fs::metadata(&gui).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o111, 0o700 & 0o111);
    }

    #[test]
    fn update_failure_or_postpone_never_relaunches() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let gui = tmp.path().join("bin").join("singctl");
        let marker = tmp.path().join("must-not-run");
        write_exec(&gui, &gui_marker_script(&marker));
        for (verb, reply) in [
            (
                "error",
                "printf '%s\\n' '{\"status\":\"error\",\"message\":\"сбой установки\"}'; exit 1",
            ),
            (
                "deferred",
                "printf '%s\\n' '{\"status\":\"deferred\",\"message\":\"позже\"}'",
            ),
        ] {
            let helper = tmp.path().join(format!("fake-{verb}-helper"));
            let body = format!(
                "#!/bin/sh\ncase \"$2\" in install) {};; later) {};; *) exit 9;; esac\n",
                reply, reply
            );
            write_exec(&helper, &body);
            let svc = RealService::with_runtime(
                config.clone(),
                UpdateRunner::with_program(helper),
                None,
                Some(gui.clone()),
                Duration::from_millis(100),
                Duration::from_millis(10),
            );
            let request = if verb == "error" {
                Request::UpdateInstall("tok-1".into())
            } else {
                Request::UpdateLater("tok-1".into())
            };
            match svc.execute(request) {
                Response::UpdateAction {
                    result: Ok(reply), ..
                } => {
                    assert!(!reply.relaunch_started);
                    assert_ne!(reply.status, "installed");
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        // Successful install whose post-replacement file vanished must not
        // claim relaunch started.
        let helper = tmp.path().join("fake-delete-helper");
        write_exec(
            &helper,
            &format!(
                "#!/bin/sh\nrm -f \"{}\"\nprintf '%s\\n' '{{\"status\":\"installed\",\"message\":\"Установлено\"}}'\n",
                gui.display()
            ),
        );
        let svc = RealService::with_runtime(
            config,
            UpdateRunner::with_program(helper),
            None,
            Some(gui),
            Duration::from_millis(100),
            Duration::from_millis(10),
        );
        match svc.execute(Request::UpdateInstall("tok-1".into())) {
            Response::UpdateAction {
                result: Ok(reply), ..
            } => {
                assert_eq!(reply.status, "installed");
                assert!(!reply.relaunch_started);
                assert!(reply.message.contains("не запущен"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        thread::sleep(Duration::from_millis(80));
        assert!(!marker.exists());
    }

    #[test]
    fn missing_relaunch_target_fails_before_install_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let called = tmp.path().join("update-helper-called");
        let helper = tmp.path().join("fake-helper");
        write_exec(
            &helper,
            &format!(
                "#!/bin/sh\nprintf called > \"{}\"\nprintf '%s\\n' '{{\"status\":\"installed\",\"message\":\"x\"}}'\n",
                called.display()
            ),
        );
        let svc = RealService::with_runtime(
            config,
            UpdateRunner::with_program(helper),
            None,
            Some(tmp.path().join("missing-gui")),
            Duration::from_millis(100),
            Duration::from_millis(10),
        );
        match svc.execute(Request::UpdateInstall("tok".into())) {
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Err(err),
            } => assert!(err.contains("установка не начата")),
            other => panic!("unexpected: {other:?}"),
        }
        thread::sleep(Duration::from_millis(80));
        assert!(
            !called.exists(),
            "updater must not run when target capture fails"
        );
    }

    #[test]
    fn preview_install_is_error_and_never_claims_relaunch() {
        match PreviewService.execute(Request::UpdateInstall("tok".into())) {
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(reply),
            } => {
                assert_eq!(reply.status, "error");
                assert!(!reply.relaunch_started);
                assert!(reply.message.contains("Предпросмотр"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn read_requests_never_start_missing_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("daemon-started");
        let daemon = tmp.path().join("fake-daemon");
        write_exec(
            &daemon,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$*\" > \"{}\"\nexit 0\n",
                marker.display()
            ),
        );
        let svc = RealService::with_runtime(
            tmp.path().to_path_buf(),
            dummy_update_runner(tmp.path()),
            Some(daemon),
            None,
            Duration::from_millis(100),
            Duration::from_millis(10),
        );
        assert!(matches!(
            svc.execute(Request::LoadOverview),
            Response::Overview(Err(_))
        ));
        assert!(matches!(
            svc.execute(Request::LoadKeys),
            Response::Keys(Ok(KeysData { keys: Err(_), .. }))
        ));
        thread::sleep(Duration::from_millis(60));
        assert!(
            !marker.exists(),
            "read-only polling must not auto-start daemon"
        );
    }

    #[test]
    fn socket_present_action_does_not_start_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("daemon-started");
        let daemon = tmp.path().join("fake-daemon");
        write_exec(
            &daemon,
            &format!("#!/bin/sh\nprintf x > \"{}\"\n", marker.display()),
        );
        let (server, _) = fake_control_server(tmp.path(), &["OK\n"]);
        let svc = RealService::with_runtime(
            tmp.path().to_path_buf(),
            dummy_update_runner(tmp.path()),
            Some(daemon),
            None,
            Duration::from_millis(100),
            Duration::from_millis(10),
        );
        match svc.execute(Request::SetMode("proxy".into())) {
            Response::Operation {
                kind: OperationKind::Mode,
                result: Ok(_),
            } => {}
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(server.join().unwrap(), vec!["MODE proxy"]);
        thread::sleep(Duration::from_millis(50));
        assert!(!marker.exists());
    }

    #[test]
    fn action_starts_daemon_on_demand_and_retries_with_config_env() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let args_marker = tmp.path().join("daemon.args");
        let env_marker = tmp.path().join("daemon.env");
        let daemon = tmp.path().join("fake-daemon");
        write_exec(
            &daemon,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '%s\\n' \"$SINGCTL_CONFIG_DIR\" > \"{}\"\nexit 0\n",
                args_marker.display(),
                env_marker.display()
            ),
        );
        let svc = RealService::with_runtime(
            config.clone(),
            dummy_update_runner(tmp.path()),
            Some(daemon),
            None,
            Duration::from_secs(2),
            Duration::from_millis(10),
        );
        let worker = thread::spawn(move || svc.execute(Request::SetMode("proxy".into())));
        wait_for_file(&args_marker, Duration::from_secs(2));
        assert_eq!(
            wait_for_file(&env_marker, Duration::from_secs(2)),
            format!("{}\n", config.display())
        );
        // Serve the socket that appears after on-demand start: tolerate the
        // liveness probe connection and answer exactly one MODE request.
        let listener = UnixListener::bind(config.join("control.sock")).unwrap();
        let server = thread::spawn(move || {
            let mut got_mode = false;
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && !got_mode {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                match stream.read(&mut buf) {
                    Ok(0) => continue, // socket_state liveness probe
                    Ok(n) => {
                        let line = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                        if line == "MODE proxy" {
                            stream.write_all(b"OK\n").unwrap();
                            got_mode = true;
                        } else {
                            stream.write_all(b"ERR unexpected\n").unwrap();
                        }
                    }
                    Err(_) => continue,
                }
            }
            got_mode
        });
        assert!(
            server.join().unwrap(),
            "daemon retry did not issue MODE proxy"
        );
        match worker.join().unwrap() {
            Response::Operation {
                kind: OperationKind::Mode,
                result: Ok(_),
            } => {}
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            wait_for_file(&args_marker, Duration::from_secs(1)),
            "--daemon\n"
        );
    }

    #[test]
    fn failed_daemon_start_returns_specific_error_without_fake_success() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = tmp.path().join("fake-daemon");
        write_exec(&daemon, "#!/bin/sh\nexit 7\n");
        let svc = RealService::with_runtime(
            tmp.path().to_path_buf(),
            dummy_update_runner(tmp.path()),
            Some(daemon),
            None,
            Duration::from_secs(2),
            Duration::from_millis(10),
        );
        match svc.execute(Request::SetMode("proxy".into())) {
            Response::Operation {
                kind: OperationKind::Mode,
                result: Err(err),
            } => {
                assert!(err.contains("--daemon"));
                assert!(err.contains("Some(7)"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    #[test]
    fn concurrent_actions_start_daemon_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let marker = tmp.path().join("daemon-starts.log");
        let daemon = tmp.path().join("fake-daemon");
        write_exec(
            &daemon,
            &format!(
                "#!/bin/sh\nprintf 'started\\n' >> \"{}\"\nexit 0\n",
                marker.display()
            ),
        );
        let svc = Arc::new(RealService::with_runtime(
            config.clone(),
            dummy_update_runner(tmp.path()),
            Some(daemon),
            None,
            Duration::from_secs(2),
            Duration::from_millis(10),
        ));
        let t1 = {
            let svc = svc.clone();
            thread::spawn(move || svc.execute(Request::SetMode("proxy".into())))
        };
        let t2 = {
            let svc = svc.clone();
            thread::spawn(move || svc.execute(Request::AddKey("vless://a@example.test:443".into())))
        };
        wait_for_file(&marker, Duration::from_secs(2));
        let listener = UnixListener::bind(config.join("control.sock")).unwrap();
        let server = thread::spawn(move || {
            let mut replies = 0;
            let mut lines = Vec::new();
            while replies < 2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                match stream.read(&mut buf) {
                    Ok(0) => continue,
                    Ok(n) => {
                        let line = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                        lines.push(line);
                        stream.write_all(b"OK\n").unwrap();
                        replies += 1;
                    }
                    Err(_) => continue,
                }
            }
            lines
        });
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        let lines = server.join().unwrap();
        assert!(matches!(
            r1,
            Response::Operation {
                kind: OperationKind::Mode,
                result: Ok(_)
            }
        ));
        assert!(matches!(
            r2,
            Response::Operation {
                kind: OperationKind::AddKey,
                result: Ok(_)
            }
        ));
        assert!(lines.contains(&"MODE proxy".to_string()));
        assert!(lines.iter().any(|l| l.starts_with("KEYS-ADD ")));
        let starts = wait_for_file(&marker, Duration::from_secs(1));
        assert_eq!(starts.lines().count(), 1, "daemon must start exactly once");
    }
    struct SyntheticCancelInstaller;

    impl ConfirmedUpdateInstaller for SyntheticCancelInstaller {
        fn install(
            &self,
            _token: &str,
            cancel: Arc<AtomicBool>,
            progress: UpdateProgressSink,
        ) -> Result<UpdateActionReply, String> {
            progress(UpdateProgressEvent {
                stage: "downloading".into(),
                downloaded: Some(0),
                total: Some(100),
            });
            progress(UpdateProgressEvent {
                stage: "downloading".into(),
                downloaded: Some(50),
                total: Some(100),
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cancel.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(UpdateActionReply {
                status: "error".into(),
                message: "Update cancelled before installation; previous version kept".into(),
                relaunch_started: false,
            })
        }
    }

    struct SyntheticUnsafeInstaller {
        gui: PathBuf,
        marker: PathBuf,
    }

    impl ConfirmedUpdateInstaller for SyntheticUnsafeInstaller {
        fn install(
            &self,
            _token: &str,
            cancel: Arc<AtomicBool>,
            progress: UpdateProgressSink,
        ) -> Result<UpdateActionReply, String> {
            progress(UpdateProgressEvent {
                stage: "downloading".into(),
                downloaded: Some(100),
                total: Some(100),
            });
            progress(UpdateProgressEvent {
                stage: "staging".into(),
                downloaded: None,
                total: None,
            });
            progress(UpdateProgressEvent {
                stage: "replacing".into(),
                downloaded: None,
                total: None,
            });
            // Simulate the updater entering the unsafe replacement phase; a
            // cancellation flag arriving now must not turn success into cancel.
            let deadline = Instant::now() + Duration::from_secs(1);
            while !cancel.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            write_exec(&self.gui, &gui_marker_script(&self.marker));
            progress(UpdateProgressEvent {
                stage: "verifying_new_version".into(),
                downloaded: None,
                total: None,
            });
            progress(UpdateProgressEvent {
                stage: "complete".into(),
                downloaded: None,
                total: None,
            });
            Ok(UpdateActionReply {
                status: "installed".into(),
                message: "Updated singctl".into(),
                relaunch_started: false,
            })
        }
    }

    #[test]
    fn production_options_layer_only_progress_and_cancel() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let hits_cb = hits.clone();
        let sink: UpdateProgressSink = Arc::new(move |event| {
            assert_eq!(event.stage, "downloading");
            assert_eq!(event.downloaded, Some(5));
            assert_eq!(event.total, Some(10));
            hits_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let options = production_install_options(sink, cancel.clone());
        assert!(options.progress.is_some());
        assert!(options.cancel.is_some());
        assert!(options.install_target.is_none());
        assert!(options.state_dir.is_none());
        assert!(options.target.is_none());
        assert!(matches!(
            options.trust_key,
            singctl_update::TrustKeySpec::Compiled
        ));
        (options.progress.as_ref().unwrap())(singctl_update::UpdateProgress {
            stage: "downloading".into(),
            message: "raw updater message is not forwarded".into(),
            downloaded: Some(5),
            total: Some(10),
        });
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 1);
        options
            .cancel
            .as_ref()
            .unwrap()
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn direct_installer_progress_is_delivered_and_cancel_prevents_relaunch() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let gui = tmp.path().join("bin").join("singctl");
        let old_body = "#!/bin/sh\nexit 0\n";
        write_exec(&gui, old_body);
        let marker = tmp.path().join("must-not-relaunch");
        write_exec(&marker, "#!/bin/sh\nexit 0\n");
        let svc = Arc::new(
            RealService::with_runtime(
                config,
                dummy_update_runner(tmp.path()),
                None,
                Some(gui.clone()),
                Duration::from_secs(2),
                Duration::from_millis(10),
            )
            .with_confirmed_installer(Arc::new(SyntheticCancelInstaller)),
        );
        let flag = Arc::new(AtomicBool::new(false));
        svc.register_update_cancel("tok-cancel", flag.clone());
        let worker = {
            let svc = svc.clone();
            thread::spawn(move || svc.execute(Request::UpdateInstall("tok-cancel".into())))
        };
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !seen
            .iter()
            .any(|e: &UpdateProgressEvent| e.downloaded == Some(50))
            && Instant::now() < deadline
        {
            seen.extend(svc.drain_update_progress());
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            seen.iter()
                .any(|e| e.stage == "downloading" && e.total == Some(100)),
            "progress callback events must reach the UI queue"
        );
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let response = worker.join().unwrap();
        seen.extend(svc.drain_update_progress());
        match response {
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(reply),
            } => {
                assert_eq!(reply.status, "error");
                assert!(reply.message.contains("cancelled before installation"));
                assert!(!reply.relaunch_started);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&gui).unwrap(), old_body);
        thread::sleep(Duration::from_millis(80));
        assert!(!tmp.path().join("must-not-relaunch.args").exists());
        assert!(!marker.with_extension("args").exists());
    }

    #[test]
    fn late_cancel_after_replacing_is_not_reported_as_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let gui = tmp.path().join("bin").join("singctl");
        write_exec(&gui, "#!/bin/sh\nexit 0\n");
        let marker = tmp.path().join("relaunched");
        let installer = Arc::new(SyntheticUnsafeInstaller {
            gui: gui.clone(),
            marker: marker.clone(),
        });
        let svc = Arc::new(
            RealService::with_runtime(
                config.clone(),
                dummy_update_runner(tmp.path()),
                None,
                Some(gui),
                Duration::from_secs(2),
                Duration::from_millis(10),
            )
            .with_confirmed_installer(installer),
        );
        let flag = Arc::new(AtomicBool::new(false));
        svc.register_update_cancel("tok-unsafe", flag.clone());
        let worker = {
            let svc = svc.clone();
            thread::spawn(move || svc.execute(Request::UpdateInstall("tok-unsafe".into())))
        };
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !seen
            .iter()
            .any(|e: &UpdateProgressEvent| e.stage == "replacing")
            && Instant::now() < deadline
        {
            seen.extend(svc.drain_update_progress());
            thread::sleep(Duration::from_millis(5));
        }
        assert!(seen.iter().any(|e| e.stage == "replacing"));
        // Late cancel flag after replacement began must be ignored by the
        // updater; the result is installed and relaunch proceeds.
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let response = worker.join().unwrap();
        seen.extend(svc.drain_update_progress());
        match response {
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(reply),
            } => {
                assert_eq!(reply.status, "installed");
                assert!(reply.relaunch_started);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(seen.iter().any(|e| e.stage == "complete"));
        let args = wait_for_file(&tmp.path().join("relaunched.args"), Duration::from_secs(2));
        let env = wait_for_file(&tmp.path().join("relaunched.env"), Duration::from_secs(2));
        assert_eq!(args, "gui\n");
        assert_eq!(env, format!("{}\n", config.display()));
    }
}
