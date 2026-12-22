//! Pure UI state and actions. No GPUI or OS calls live here, so every state
//! transition and action decision is testable without a display.

use std::collections::{BTreeSet, HashSet};

use crate::backend::{
    AppsData, ConnectionsData, KeysData, LogsData, OperationKind, OverviewData, ProxiesData,
    Request, Response, SysProxyData, UpdateActionKind, UpdateProgressEvent,
};
use crate::control::redact_log_line;
use crate::prefs::{LogLevelFilter, UiPrefs};
use crate::types::*;

pub const MAX_TRAFFIC_SAMPLES: usize = 60;
pub const MAX_RENDERED_LOGS: usize = 2000;
pub const CONNECTION_FILTER_PLACEHOLDER: &str = "Поиск по приложению, адресу, правилу…";
pub const PROXY_SEARCH_PLACEHOLDER: &str = "Поиск сервера…";
pub const KEY_SEARCH_PLACEHOLDER: &str = "Поиск ключа…";
pub const APP_SEARCH_PLACEHOLDER: &str = "Поиск приложения или процесса…";
pub const LOG_SEARCH_PLACEHOLDER: &str = "Поиск по журналу…";
pub const GLOBAL_SEARCH_PLACEHOLDER: &str = "Поиск по разделу…";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Screen {
    Overview,
    Proxies,
    SysProxy,
    Connections,
    Apps,
    Keys,
    Logs,
    Settings,
}

impl Screen {
    pub const ALL: [Screen; 8] = [
        Screen::Overview,
        Screen::Proxies,
        Screen::SysProxy,
        Screen::Connections,
        Screen::Apps,
        Screen::Keys,
        Screen::Logs,
        Screen::Settings,
    ];

    pub fn title_ru(self) -> &'static str {
        match self {
            Screen::Overview => "Обзор",
            Screen::Proxies => "Прокси",
            Screen::SysProxy => "Системный прокси",
            Screen::Connections => "Соединения",
            Screen::Apps => "Приложения",
            Screen::Keys => "Ключи",
            Screen::Logs => "Журнал",
            Screen::Settings => "Настройки",
        }
    }

    pub fn subtitle_ru(self) -> &'static str {
        match self {
            Screen::Overview => "Защита, маршрут и трафик в реальном времени",
            Screen::Proxies => "Выбор сервера и автоматическое переключение",
            Screen::SysProxy => "PAC, правила и состояние системного прокси",
            Screen::Connections => "Активные соединения и правила firewall",
            Screen::Apps => "Маршрутизация приложений и процессов",
            Screen::Keys => "Ключи, конфигурации и подписки",
            Screen::Logs => "События службы и вывод приложений",
            Screen::Settings => "Интерфейс, служба, сеть и обновления",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Screen::Overview => "◉",
            Screen::Proxies => "⇄",
            Screen::SysProxy => "◎",
            Screen::Connections => "☰",
            Screen::Apps => "▦",
            Screen::Keys => "⚿",
            Screen::Logs => "≡",
            Screen::Settings => "⚙",
        }
    }

    pub fn group_ru(self) -> &'static str {
        match self {
            Screen::Overview | Screen::Proxies | Screen::SysProxy => "МАРШРУТИЗАЦИЯ",
            Screen::Connections | Screen::Apps | Screen::Keys => "АКТИВНОСТЬ",
            Screen::Logs | Screen::Settings => "СИСТЕМА",
        }
    }

    pub fn shortcut_digit(self) -> &'static str {
        match self {
            Screen::Overview => "1",
            Screen::Proxies => "2",
            Screen::SysProxy => "3",
            Screen::Connections => "4",
            Screen::Apps => "5",
            Screen::Keys => "6",
            Screen::Logs => "7",
            Screen::Settings => "8",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrafficSample {
    pub up_rate: f64,
    pub down_rate: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub id: u64,
    pub source: String,
    pub level: String,
    pub text: String,
    pub console_id: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddKeyMode {
    Link,
    Config,
    Subscription,
}

impl AddKeyMode {
    pub const ALL: [AddKeyMode; 3] = [
        AddKeyMode::Link,
        AddKeyMode::Config,
        AddKeyMode::Subscription,
    ];
    pub fn label_ru(self) -> &'static str {
        match self {
            AddKeyMode::Link => "Ссылка",
            AddKeyMode::Config => "Конфигурация",
            AddKeyMode::Subscription => "Подписка",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxySort {
    Index,
    Name,
    Latency,
}

impl ProxySort {
    pub const ALL: [ProxySort; 3] = [ProxySort::Index, ProxySort::Name, ProxySort::Latency];
    pub fn label_ru(self) -> &'static str {
        match self {
            ProxySort::Index => "По порядку",
            ProxySort::Name => "По названию",
            ProxySort::Latency => "По задержке",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyRow {
    pub tag: String,
    pub index: i32,
    pub name: String,
    pub delay: i32,
    pub error: Option<String>,
    pub active: bool,
    pub selectable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRow {
    pub index: usize,
    pub protocol: String,
    pub name: String,
    pub display: String,
    pub subscription_owned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    DeleteKey(usize),
    DeleteSubscription(String),
    KillProcess(i32),
    CloseConnection(String),
    StopService,
    RemoveApp(String),
    RemoveFirewall(String),
    SwitchMode(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmDialog {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub destructive: bool,
    pub action: ConfirmAction,
    pub confirm_focused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateStage {
    Preparing,
    Downloading,
    Staging,
    StoppingService,
    Replacing,
    Verifying,
    RestartingService,
    Complete,
    Unknown,
}

impl UpdateStage {
    pub fn from_wire(stage: &str) -> Self {
        match stage {
            "" => UpdateStage::Preparing,
            "downloading" => UpdateStage::Downloading,
            "staging" => UpdateStage::Staging,
            "stopping_service" => UpdateStage::StoppingService,
            "replacing" => UpdateStage::Replacing,
            "verifying_new_version" => UpdateStage::Verifying,
            "restarting_service" => UpdateStage::RestartingService,
            "complete" => UpdateStage::Complete,
            _ => UpdateStage::Unknown,
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            UpdateStage::Preparing => "Подготовка к установке",
            UpdateStage::Downloading => "Загрузка обновления",
            UpdateStage::Staging => "Проверка подписи и подготовка пакета",
            UpdateStage::StoppingService => "Остановка службы",
            UpdateStage::Replacing => "Замена установленной версии",
            UpdateStage::Verifying => "Проверка новой версии",
            UpdateStage::RestartingService => "Перезапуск службы",
            UpdateStage::Complete => "Установка завершена",
            UpdateStage::Unknown => "Выполнение установки",
        }
    }

    /// Cancellation is safe until the updater starts replacing the installed
    /// unit. Unknown future stages fail closed: cancel is disabled.
    pub fn cancel_allowed(self) -> bool {
        matches!(
            self,
            UpdateStage::Preparing
                | UpdateStage::Downloading
                | UpdateStage::Staging
                | UpdateStage::StoppingService
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateProgressState {
    pub stage: UpdateStage,
    pub downloaded: Option<u64>,
    pub total: Option<u64>,
}

impl Default for UpdateProgressState {
    fn default() -> Self {
        Self {
            stage: UpdateStage::Preparing,
            downloaded: None,
            total: None,
        }
    }
}

impl UpdateProgressState {
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total?;
        if total == 0 {
            return None;
        }
        let downloaded = self.downloaded.unwrap_or(0).min(total);
        Some((downloaded as f64 / total as f64) as f32)
    }

    pub fn progress_text_ru(&self) -> Option<String> {
        let total = self.total?;
        let downloaded = self.downloaded?;
        if total == 0 {
            return None;
        }
        let percent = ((downloaded.min(total) as f64 / total as f64) * 100.0).round() as u32;
        Some(format!(
            "{} из {} · {}%",
            format_bytes(downloaded.min(i64::MAX as u64) as i64),
            format_bytes(total.min(i64::MAX as u64) as i64),
            percent
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateFocus {
    Install,
    Later,
    Skip,
    Retry,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Consent,
    Installing,
    Installed(String),
    /// Installation succeeded, but verifying or spawning the new GUI failed.
    /// The old GUI stays open and never auto-closes in this state.
    InstalledNotRestarted(String),
    /// Cancelled before replacement; the updater kept/restored the old version.
    Cancelled(String),
    Error(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateDialogState {
    pub offer: UpdateCheck,
    pub phase: UpdatePhase,
    pub focus: UpdateFocus,
    pub progress: UpdateProgressState,
    pub cancel_requested: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Dialog {
    Update(UpdateDialogState),
    Confirm(ConfirmDialog),
    RenameKey { index: usize, draft: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsDraft {
    pub socks_port: String,
    pub clash_enabled: bool,
    pub clash_addr: String,
    pub url_test_url: String,
    pub url_test_interval: String,
    pub url_test_tolerance: String,
    pub save_profile: bool,
    pub autostart_mode: String,
    pub vpn_fail_closed: Option<bool>,
}

impl SettingsDraft {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            socks_port: s.socks_port.to_string(),
            clash_enabled: s.clash_enabled,
            clash_addr: s.clash_addr.clone(),
            url_test_url: s.url_test_url.clone(),
            url_test_interval: s.url_test_interval.clone(),
            url_test_tolerance: s.url_test_tolerance.to_string(),
            save_profile: s.save_profile,
            autostart_mode: if s.autostart_mode.is_empty() {
                "off".into()
            } else {
                s.autostart_mode.clone()
            },
            vpn_fail_closed: s.vpn_fail_closed,
        }
    }

    pub fn to_settings(&self) -> Result<Settings, String> {
        let socks_port: u16 = self
            .socks_port
            .trim()
            .parse()
            .map_err(|_| "Порт SOCKS должен быть числом от 1 до 65535".to_string())?;
        if socks_port == 0 {
            return Err("Порт SOCKS должен быть от 1 до 65535".into());
        }
        let tolerance: u32 = self
            .url_test_tolerance
            .trim()
            .parse()
            .map_err(|_| "Допуск URLTest должен быть неотрицательным числом".to_string())?;
        if tolerance > 60_000 {
            return Err("Допуск URLTest слишком велик".into());
        }
        let interval = self.url_test_interval.trim();
        if interval.is_empty() {
            return Err("Интервал URLTest не может быть пустым".into());
        }
        if self.clash_enabled && self.clash_addr.trim().is_empty() {
            return Err("Укажите адрес Clash API или отключите API".into());
        }
        if self.clash_enabled && self.clash_addr.contains(char::is_whitespace) {
            return Err("Адрес Clash API не должен содержать пробелы".into());
        }
        if self.url_test_url.trim().is_empty() {
            return Err("Укажите URL для проверки задержки".into());
        }
        if !matches!(self.autostart_mode.as_str(), "off" | "proxy" | "vpn") {
            return Err("Стартовый режим должен быть off, proxy или vpn".into());
        }
        Ok(Settings {
            socks_port,
            clash_enabled: self.clash_enabled,
            clash_addr: self.clash_addr.trim().to_string(),
            url_test_url: self.url_test_url.trim().to_string(),
            url_test_interval: interval.to_string(),
            url_test_tolerance: tolerance,
            save_profile: self.save_profile,
            autostart_mode: self.autostart_mode.clone(),
            vpn_fail_closed: self.vpn_fail_closed,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FollowUp {
    RefreshOverview,
    RefreshProxies,
    RefreshSysProxy,
    RefreshConnections,
    RefreshApps,
    RefreshKeys,
    RefreshLogs,
    RefreshSettings,
}

pub struct UiState {
    pub screen: Screen,
    pub prefs: UiPrefs,
    pub search: String,
    pub daemon_connected: bool,
    pub status: DaemonStatus,
    pub status_error: Option<String>,
    pub status_loaded: bool,
    pub pending_mode: Option<String>,
    pub pending: BTreeSet<&'static str>,
    pub generation: u64,
    pub last_status_at_ms: Option<u64>,
    pub notice: Option<Notice>,

    pub settings: Settings,
    pub settings_loaded: bool,
    pub settings_draft: SettingsDraft,
    pub settings_dirty: bool,
    pub settings_error: Option<String>,
    pub settings_loaded_once: bool,
    pending_settings: Option<Settings>,

    pub traffic: Traffic,
    pub traffic_history: Vec<TrafficSample>,
    pub traffic_total_up: i64,
    pub traffic_total_down: i64,
    last_traffic_totals: Option<(i64, i64)>,
    last_traffic_at_ms: Option<u64>,
    daemon_identity: Option<String>,

    pub group: ProxyGroup,
    pub keys: Vec<String>,
    pub keys_error: Option<String>,
    pub proxies_error: Option<String>,
    pub proxy_search: String,
    pub proxy_available_only: bool,
    pub proxy_sort: ProxySort,
    pending_proxy_select: Option<String>,

    pub sysproxy: SysProxyStatus,
    pub sysproxy_error: Option<String>,
    pub sysproxy_config: String,
    pub sysproxy_draft: String,
    pub sysproxy_draft_dirty: bool,
    pub sysproxy_mode_draft: String,
    pub sysproxy_config_error: Option<String>,
    pub sysproxy_editor_message: Option<String>,

    pub connections: ConnectionsPayload,
    pub connections_error: Option<String>,
    pub connections_loaded: bool,
    pub firewall_rules: Vec<FirewallRule>,
    pub firewall_error: Option<String>,
    pub connection_search: String,
    pub firewall_action: String,
    pub firewall_kind: String,
    pub firewall_value: String,

    pub apps: Vec<Application>,
    pub routed_apps: Vec<String>,
    pub procs: Vec<ProcInfo>,
    pub routed_pids: Vec<i32>,
    pub proxied_apps: Vec<ProxiedApp>,
    pub app_search: String,
    pub apps_error: Option<String>,
    pub apps_loaded: bool,
    pub app_launch_command: String,

    pub keys_loaded: bool,
    pub subscriptions: Vec<Subscription>,
    pub subs_error: Option<String>,
    pub keys_masked: bool,
    pub keys_search: String,
    pub add_key_mode: AddKeyMode,
    pub key_link_draft: String,
    pub key_config_draft: String,
    pub sub_url_draft: String,
    pub keys_error_message: Option<String>,

    pub logs: Vec<LogEntry>,
    pub log_error: Option<String>,
    pub log_search: String,
    pub log_level: LogLevelFilter,
    pub logs_paused: bool,
    pub log_follow: bool,
    pub new_logs_count: usize,
    pub last_console_id: i32,
    next_log_id: u64,
    logs_loaded: bool,

    pub update_last_check: Option<UpdateCheck>,
    pub update_error: Option<String>,
    pub update_result_text: Option<String>,
    pub last_auto_check_ms: Option<u64>,
    queued_update_offer: Option<(UpdateCheck, bool)>,
    update_relaunch_requested: bool,
    deferred_tokens: HashSet<String>,
    skipped_tokens: HashSet<String>,
    skipped_versions: HashSet<String>,

    pub dialog: Option<Dialog>,
}

impl UiState {
    pub fn new(prefs: UiPrefs) -> Self {
        Self {
            screen: Screen::Overview,
            log_follow: prefs.log_follow,
            log_level: prefs.log_level,
            prefs,
            search: String::new(),
            daemon_connected: false,
            status: DaemonStatus::default(),
            status_error: None,
            status_loaded: false,
            pending_mode: None,
            pending: BTreeSet::new(),
            generation: 0,
            last_status_at_ms: None,
            notice: None,
            settings: Settings::default(),
            settings_loaded: false,
            settings_draft: SettingsDraft::from_settings(&Settings::default()),
            settings_dirty: false,
            settings_error: None,
            settings_loaded_once: false,
            pending_settings: None,
            traffic: Traffic::default(),
            traffic_history: Vec::new(),
            traffic_total_up: 0,
            traffic_total_down: 0,
            last_traffic_totals: None,
            last_traffic_at_ms: None,
            daemon_identity: None,
            group: ProxyGroup::default(),
            keys: Vec::new(),
            keys_error: None,
            proxies_error: None,
            proxy_search: String::new(),
            proxy_available_only: false,
            proxy_sort: ProxySort::Index,
            pending_proxy_select: None,
            sysproxy: SysProxyStatus::default(),
            sysproxy_error: None,
            sysproxy_config: String::new(),
            sysproxy_draft: String::new(),
            sysproxy_draft_dirty: false,
            sysproxy_mode_draft: "off".into(),
            sysproxy_config_error: None,
            sysproxy_editor_message: None,
            connections: ConnectionsPayload::default(),
            connections_error: None,
            connections_loaded: false,
            firewall_rules: Vec::new(),
            firewall_error: None,
            connection_search: String::new(),
            firewall_action: "block".into(),
            firewall_kind: "domain".into(),
            firewall_value: String::new(),
            apps: Vec::new(),
            routed_apps: Vec::new(),
            procs: Vec::new(),
            routed_pids: Vec::new(),
            proxied_apps: Vec::new(),
            app_search: String::new(),
            apps_error: None,
            apps_loaded: false,
            app_launch_command: String::new(),
            keys_loaded: false,
            subscriptions: Vec::new(),
            subs_error: None,
            keys_masked: true,
            keys_search: String::new(),
            add_key_mode: AddKeyMode::Link,
            key_link_draft: String::new(),
            key_config_draft: String::new(),
            sub_url_draft: String::new(),
            keys_error_message: None,
            logs: Vec::new(),
            log_error: None,
            log_search: String::new(),
            logs_paused: false,
            new_logs_count: 0,
            last_console_id: 0,
            next_log_id: 1,
            logs_loaded: false,
            update_last_check: None,
            update_error: None,
            update_result_text: None,
            last_auto_check_ms: None,
            queued_update_offer: None,
            update_relaunch_requested: false,
            deferred_tokens: HashSet::new(),
            skipped_tokens: HashSet::new(),
            skipped_versions: HashSet::new(),
            dialog: None,
        }
    }

    pub fn is_pending(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    pub fn begin_request(&mut self, request: &Request) -> Option<u64> {
        let key = request.pending_key();
        if self.pending.contains(key) {
            return None;
        }
        self.pending.insert(key);
        if request.is_mutation() {
            self.generation = self.generation.wrapping_add(1);
        }
        if let Request::SetMode(target) = request {
            self.pending_mode = Some(target.clone());
            self.notice = None;
        }
        if let Request::SaveSettings(settings) = request {
            self.pending_settings = Some(settings.clone());
        }
        if let Request::SelectProxy(tag) = request {
            self.pending_proxy_select = Some(tag.clone());
        }
        Some(self.generation)
    }

    pub fn set_screen(&mut self, screen: Screen) {
        self.screen = screen;
        self.search.clear();
        self.notice = None;
    }

    /// The mode shown to the user: optimistic target while a switch is in
    /// flight, otherwise the last daemon-confirmed mode. Offline wins.
    pub fn effective_mode(&self) -> &str {
        if !self.daemon_connected {
            return "offline";
        }
        if let Some(target) = &self.pending_mode {
            return target;
        }
        match self.status.mode.as_str() {
            "" => "off",
            other => other,
        }
    }

    pub fn protection_title(&self) -> &'static str {
        if !self.daemon_connected {
            return "Служба недоступна";
        }
        if self.pending_mode.is_some() {
            return "Переключение режима…";
        }
        match self.status.mode.as_str() {
            "proxy" => "Прокси включён",
            "vpn" => "VPN включён",
            "off" | "" => "Защита выключена",
            "stopping" => "Остановка…",
            "protecting" => "VPN потерян — блокировка (best effort)",
            "vpn-lost" => "VPN потерян — защита НЕ активна",
            _ => "Состояние не подтверждено",
        }
    }

    pub fn protection_detail(&self) -> String {
        if !self.daemon_connected {
            return self.status_error.clone().unwrap_or_else(|| {
                "Нет соединения со службой Singctl. Запустите службу и обновите состояние.".into()
            });
        }
        if let Some(target) = &self.pending_mode {
            return format!("Ожидаем подтверждения режима «{}».", mode_label_ru(target));
        }
        match self.status.mode.as_str() {
            "proxy" => "Служба подтверждает режим «Прокси». Через локальный прокси идут только приложения, явно направленные на него; проверьте выбранный сервер выше.".into(),
            "vpn" => "Служба сообщает режим VPN. Маршрутизация выполняется туннелем Singctl; при потере VPN или недоступности узла защита не гарантируется — смотрите предупреждения службы.".into(),
            "off" | "" => "Трафик не направляется через Singctl.".into(),
            "stopping" => "Маршрутизация останавливается; дождитесь состояния «Выкл».".into(),
            "protecting" => "Аварийный блокирующий TUN активен после потери VPN. Он перехватывает только пакеты, попавшие в него; полной защиты DNS/всего трафика и при падении процесса нет.".into(),
            "vpn-lost" => "VPN потерян, блокировка не активна — трафик НЕ защищён. Повторите подключение VPN или выключите режим.".into(),
            _ => "Режим не подтверждён службой.".into(),
        }
    }

    pub fn primary_action(&self) -> (&'static str, Option<&'static str>) {
        if !self.daemon_connected {
            return ("Подключиться", Some("proxy"));
        }
        match self.effective_mode() {
            "vpn" | "proxy" => ("Остановить", Some("off")),
            "offline" => ("Подключиться", Some("proxy")),
            _ => ("Включить прокси", Some("proxy")),
        }
    }

    pub fn telemetry_is_stale(&self) -> bool {
        !self.daemon_connected
            || self.pending_mode.is_some()
            || !self.status.is_routing()
            || self.status.is_transitional()
    }

    pub fn apply_response(&mut self, epoch: u64, response: Response, now_ms: u64) -> Vec<FollowUp> {
        let mut follow = Vec::new();
        match response {
            Response::Overview(result) => {
                self.pending.remove("load-overview");
                let stale = epoch < self.generation;
                if stale && result.is_ok() {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_overview(data, now_ms),
                    Err(err) => {
                        if self.pending_mode.is_none() {
                            self.daemon_connected = false;
                            self.status_error = Some(err);
                            self.status_loaded = true;
                            self.last_status_at_ms = Some(now_ms);
                        }
                    }
                }
            }
            Response::Proxies(result) => {
                self.pending.remove("load-proxies");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_proxies(data),
                    Err(err) => {
                        self.proxies_error = Some(err.clone());
                        self.keys_error = Some(err);
                    }
                }
            }
            Response::SysProxy(result) => {
                self.pending.remove("load-sysproxy");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_sysproxy(data),
                    Err(err) => {
                        self.sysproxy_error = Some(err.clone());
                        self.sysproxy_config_error = Some(err);
                    }
                }
            }
            Response::Connections(result) => {
                self.pending.remove("load-connections");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_connections(data),
                    Err(err) => {
                        self.connections_loaded = true;
                        self.connections_error = Some(err.clone());
                        self.firewall_error = Some(err);
                    }
                }
            }
            Response::Apps(result) => {
                self.pending.remove("load-apps");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_apps(data),
                    Err(err) => {
                        self.apps_loaded = true;
                        self.apps_error = Some(err);
                    }
                }
            }
            Response::Keys(result) => {
                self.pending.remove("load-keys");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_keys(data),
                    Err(err) => {
                        self.keys_loaded = true;
                        self.keys_error = Some(err.clone());
                        self.subs_error = Some(err);
                    }
                }
            }
            Response::Logs(result) => {
                self.pending.remove("load-logs");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(data) => self.apply_logs(data),
                    Err(err) => self.log_error = Some(err),
                }
            }
            Response::Settings(result) => {
                self.pending.remove("load-settings");
                if epoch < self.generation {
                    return follow;
                }
                match result {
                    Ok(settings) => {
                        self.set_loaded_settings(settings);
                        self.settings_error = None;
                    }
                    Err(err) => self.settings_error = Some(err),
                }
            }
            Response::UpdateCheck { auto, result } => {
                self.pending.remove("update-check");
                self.apply_update_check(auto, result, now_ms);
            }
            Response::UpdateAction { kind, result } => {
                match kind {
                    UpdateActionKind::Install => {
                        self.pending.remove("update-install");
                    }
                    UpdateActionKind::Later => {
                        self.pending.remove("update-later");
                    }
                    UpdateActionKind::Skip => {
                        self.pending.remove("update-skip");
                    }
                }
                self.apply_update_action(kind, result);
            }
            Response::Operation { kind, result } => {
                self.pending.remove(kind.pending_key());
                follow.extend(self.apply_operation(kind, result));
            }
        }
        follow
    }

    fn apply_overview(&mut self, data: OverviewData, now_ms: u64) {
        let status = data.status;
        let identity = format!("{}:{}", status.pid, status.started_at);
        if self.daemon_identity.as_deref() != Some(&identity) {
            self.daemon_identity = Some(identity);
            self.reset_traffic();
            self.last_console_id = 0;
        }
        self.daemon_connected = status.is_running();
        self.status_error = if self.daemon_connected {
            None
        } else {
            Some("Служба не сообщила активный PID".into())
        };
        self.status_loaded = true;
        self.last_status_at_ms = Some(now_ms);
        if self.pending_mode.is_none() {
            self.status = status;
        } else {
            self.status.warning = status.warning;
            self.status.protection_active = status.protection_active;
            self.status.vpn_fail_closed = status.vpn_fail_closed;
        }
        if let Some(traffic) = data.traffic {
            self.apply_traffic(traffic, now_ms);
        }
        if let Some(group) = data.group {
            self.group = group;
            self.proxies_error = None;
        }
        if let Some(keys) = data.keys {
            self.keys = keys;
            self.keys_error = None;
        }
        if let Some(settings) = data.settings {
            self.set_loaded_settings(settings);
        }
    }

    fn set_loaded_settings(&mut self, settings: Settings) {
        self.settings_loaded = true;
        self.settings_loaded_once = true;
        if !self.settings_dirty {
            self.settings_draft = SettingsDraft::from_settings(&settings);
        }
        self.settings = settings;
    }

    fn apply_traffic(&mut self, traffic: Traffic, now_ms: u64) {
        if !self.daemon_connected || !self.status.is_routing() || self.pending_mode.is_some() {
            return;
        }
        let delta_up = self
            .last_traffic_totals
            .map(|(u, d)| (traffic.up - u, traffic.down - d));
        let dt_ms = self.last_traffic_at_ms.map(|t| now_ms.saturating_sub(t));
        match (delta_up, dt_ms) {
            (Some((du, dd)), Some(dt)) if dt > 0 && du >= 0 && dd >= 0 => {
                let secs = dt as f64 / 1000.0;
                self.traffic_history.push(TrafficSample {
                    up_rate: du as f64 / secs,
                    down_rate: dd as f64 / secs,
                });
                if self.traffic_history.len() > MAX_TRAFFIC_SAMPLES {
                    let excess = self.traffic_history.len() - MAX_TRAFFIC_SAMPLES;
                    self.traffic_history.drain(0..excess);
                }
            }
            (Some((du, dd)), Some(_)) if du < 0 || dd < 0 => {
                // Daemon restarted its counters: restart the graph baseline.
                self.traffic_history.clear();
            }
            _ => {}
        }
        self.last_traffic_totals = Some((traffic.up, traffic.down));
        self.last_traffic_at_ms = Some(now_ms);
        self.traffic_total_up = traffic.up;
        self.traffic_total_down = traffic.down;
        self.traffic = traffic;
    }

    fn reset_traffic(&mut self) {
        self.traffic_history.clear();
        self.traffic = Traffic::default();
        self.traffic_total_up = 0;
        self.traffic_total_down = 0;
        self.last_traffic_totals = None;
        self.last_traffic_at_ms = None;
    }

    pub fn current_rates(&self) -> TrafficSample {
        self.traffic_history
            .last()
            .copied()
            .unwrap_or(TrafficSample {
                up_rate: 0.0,
                down_rate: 0.0,
            })
    }

    fn apply_proxies(&mut self, data: ProxiesData) {
        match data.group {
            Ok(group) => {
                self.group = group;
                self.proxies_error = None;
            }
            Err(err) => self.proxies_error = Some(err),
        }
        match data.keys {
            Ok(keys) => {
                self.keys = keys;
                self.keys_error = None;
            }
            Err(err) => self.keys_error = Some(err),
        }
    }

    fn apply_sysproxy(&mut self, data: SysProxyData) {
        match data.status {
            Ok(status) => {
                self.sysproxy = status;
                self.sysproxy_error = None;
                if !self.sysproxy_draft_dirty {
                    self.sysproxy_mode_draft = self.sysproxy.desired_mode().to_string();
                }
            }
            Err(err) => self.sysproxy_error = Some(err),
        }
        match data.config {
            Ok(config) => {
                self.sysproxy_config = config.clone();
                self.sysproxy_config_error = None;
                if !self.sysproxy_draft_dirty {
                    self.sysproxy_draft = config;
                }
            }
            Err(err) => self.sysproxy_config_error = Some(err),
        }
    }

    fn apply_connections(&mut self, data: ConnectionsData) {
        self.connections_loaded = true;
        match data.payload {
            Ok(payload) => {
                self.connections = payload;
                self.connections_error = None;
            }
            Err(err) => self.connections_error = Some(err),
        }
        match data.rules {
            Ok(rules) => {
                self.firewall_rules = rules;
                self.firewall_error = None;
            }
            Err(err) => self.firewall_error = Some(err),
        }
    }

    fn apply_apps(&mut self, data: AppsData) {
        self.apps_loaded = true;
        let mut errors = Vec::new();
        match data.status {
            Ok(status) => {
                if self.pending_mode.is_none() {
                    self.status = status;
                }
            }
            Err(e) => errors.push(e),
        }
        match data.apps {
            Ok(apps) => self.apps = apps,
            Err(e) => errors.push(format!("Список приложений: {e}")),
        }
        match data.routed_apps {
            Ok(apps) => self.routed_apps = apps,
            Err(e) => errors.push(format!("Маршрутизируемые приложения: {e}")),
        }
        match data.procs {
            Ok(procs) => self.procs = procs,
            Err(e) => errors.push(format!("Список процессов: {e}")),
        }
        match data.routed_pids {
            Ok(pids) => self.routed_pids = pids,
            Err(e) => errors.push(format!("Маршрутизируемые процессы: {e}")),
        }
        match data.proxied {
            Ok(apps) => self.proxied_apps = apps,
            Err(e) => errors.push(format!("Постоянный список приложений: {e}")),
        }
        self.apps_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join(" · "))
        };
    }

    fn apply_keys(&mut self, data: KeysData) {
        self.keys_loaded = true;
        match data.keys {
            Ok(keys) => {
                self.keys = keys;
                self.keys_error = None;
            }
            Err(err) => self.keys_error = Some(err),
        }
        match data.subscriptions {
            Ok(subs) => {
                self.subscriptions = subs;
                self.subs_error = None;
            }
            Err(err) => self.subs_error = Some(err),
        }
    }

    fn apply_logs(&mut self, data: LogsData) {
        self.logs_loaded = true;
        if self.logs_paused {
            return;
        }
        let mut errors = Vec::new();
        let mut appended = 0usize;
        let mut log_replaced = false;

        match data.log {
            Ok(lines) => {
                // Daemon log lines are replaced as a bounded snapshot.
                self.logs.retain(|entry| entry.console_id.is_some());
                for line in lines {
                    let (level, text) = parse_log_level(&line);
                    self.logs.push(LogEntry {
                        id: self.next_log_id,
                        source: "Демон".into(),
                        level: level.to_string(),
                        text: redact_log_line(&text),
                        console_id: None,
                    });
                    self.next_log_id += 1;
                }
                log_replaced = true;
            }
            Err(err) => errors.push(err),
        }

        match data.console {
            Ok(lines) => {
                for line in lines {
                    if line.id <= self.last_console_id {
                        continue;
                    }
                    self.last_console_id = line.id.max(self.last_console_id);
                    let source = if line.app.is_empty() {
                        format!("Приложение {}", line.pid)
                    } else {
                        format!("Приложение {}", line.app)
                    };
                    let level = match line.stream.as_str() {
                        "stderr" | "exit" => "warn",
                        _ => "info",
                    };
                    self.logs.push(LogEntry {
                        id: self.next_log_id,
                        source,
                        level: level.into(),
                        text: redact_log_line(&line.text),
                        console_id: Some(line.id),
                    });
                    self.next_log_id += 1;
                    appended += 1;
                }
            }
            Err(err) => errors.push(err),
        }
        self.logs.sort_by_key(|entry| entry.id);
        if self.logs.len() > MAX_RENDERED_LOGS {
            let excess = self.logs.len() - MAX_RENDERED_LOGS;
            self.logs.drain(0..excess);
        }
        if log_replaced || appended > 0 {
            if !self.log_follow {
                self.new_logs_count = self
                    .new_logs_count
                    .saturating_add(appended.max(if log_replaced { 1 } else { 0 }));
            } else {
                self.new_logs_count = 0;
            }
        }
        self.log_error = if errors.is_empty() {
            None
        } else {
            let unique: BTreeSet<_> = errors.into_iter().collect();
            Some(unique.into_iter().collect::<Vec<_>>().join(" · "))
        };
    }

    pub fn logs_since_id(&self) -> i32 {
        self.last_console_id
    }

    pub fn logs_loaded(&self) -> bool {
        self.logs_loaded
    }

    pub fn set_logs_paused(&mut self, paused: bool) {
        self.logs_paused = paused;
        if !paused {
            self.log_error = None;
        }
    }

    pub fn set_log_follow(&mut self, follow: bool) {
        self.log_follow = follow;
        if follow {
            self.new_logs_count = 0;
        }
    }

    pub fn set_log_level(&mut self, level: LogLevelFilter) {
        self.log_level = level;
        self.prefs.log_level = level;
    }

    pub fn filtered_logs(&self) -> Vec<&LogEntry> {
        let query = self.log_search.trim().to_lowercase();
        self.logs
            .iter()
            .filter(|entry| self.log_level.matches(&entry.level))
            .filter(|entry| {
                query.is_empty()
                    || entry.text.to_lowercase().contains(&query)
                    || entry.source.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn filtered_log_text(&self) -> String {
        self.filtered_logs()
            .into_iter()
            .map(|entry| {
                format!(
                    "[{}] {} {}",
                    entry.source,
                    entry.level.to_uppercase(),
                    entry.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn apply_operation(
        &mut self,
        kind: OperationKind,
        result: Result<String, String>,
    ) -> Vec<FollowUp> {
        let mut follow = Vec::new();
        match result {
            Ok(message) => {
                self.notice = Some(Notice {
                    kind: NoticeKind::Success,
                    text: message,
                });
                match &kind {
                    OperationKind::Mode => {
                        if let Some(target) = self.pending_mode.take() {
                            self.status.mode = target.clone();
                            self.daemon_connected = true;
                            self.status_error = None;
                            if target == "off" {
                                self.reset_traffic();
                            }
                        }
                        follow.push(FollowUp::RefreshOverview);
                    }
                    OperationKind::StopService => {
                        self.daemon_connected = false;
                        self.status = DaemonStatus::default();
                        self.pending_mode = None;
                        self.reset_traffic();
                        follow.push(FollowUp::RefreshOverview);
                    }
                    OperationKind::SelectProxy => {
                        if let Some(tag) = self.pending_proxy_select.take() {
                            if tag == "auto" {
                                self.group.auto = true;
                            } else {
                                self.group.auto = false;
                                self.group.selected = tag;
                            }
                        }
                        follow.push(FollowUp::RefreshProxies);
                    }
                    OperationKind::SysProxySetMode
                    | OperationKind::SysProxyImport
                    | OperationKind::SysProxyReclaimPort => {
                        self.sysproxy_draft_dirty = false;
                        self.sysproxy_editor_message = None;
                        follow.push(FollowUp::RefreshSysProxy);
                    }
                    OperationKind::CloseConnection
                    | OperationKind::AddFirewall
                    | OperationKind::RemoveFirewall => {
                        follow.push(FollowUp::RefreshConnections);
                    }
                    OperationKind::AppRoute
                    | OperationKind::AppUnroute
                    | OperationKind::AppSetEnabled
                    | OperationKind::AppRemove
                    | OperationKind::AppLaunch
                    | OperationKind::ProcRoute
                    | OperationKind::ProcUnroute
                    | OperationKind::ProcKill
                    | OperationKind::ProcRestart
                    | OperationKind::ProcLaunch => {
                        follow.push(FollowUp::RefreshApps);
                    }
                    OperationKind::AddKey | OperationKind::AddConfig => {
                        self.key_link_draft.clear();
                        self.key_config_draft.clear();
                        self.keys_error_message = None;
                        follow.push(FollowUp::RefreshKeys);
                        follow.push(FollowUp::RefreshProxies);
                    }
                    OperationKind::RemoveKey
                    | OperationKind::RenameKey
                    | OperationKind::AddSubscription
                    | OperationKind::RemoveSubscription
                    | OperationKind::UpdateSubscriptions => {
                        self.sub_url_draft.clear();
                        self.keys_error_message = None;
                        follow.push(FollowUp::RefreshKeys);
                        follow.push(FollowUp::RefreshProxies);
                    }
                    OperationKind::SaveSettings => {
                        if let Some(settings) = self.pending_settings.take() {
                            self.settings = settings;
                            self.settings_draft = SettingsDraft::from_settings(&self.settings);
                        }
                        self.settings_dirty = false;
                        self.settings_error = None;
                        follow.push(FollowUp::RefreshOverview);
                    }
                    OperationKind::OpenReleaseUrl => {}
                }
            }
            Err(err) => {
                let prefix = match kind {
                    OperationKind::Mode | OperationKind::StopService => {
                        self.pending_mode = None;
                        "Не удалось изменить режим"
                    }
                    OperationKind::SaveSettings => "Не удалось применить настройки",
                    OperationKind::AddKey | OperationKind::AddConfig => "Не удалось добавить ключ",
                    OperationKind::AddSubscription => "Не удалось добавить подписку",
                    OperationKind::UpdateSubscriptions => "Не удалось обновить подписки",
                    OperationKind::SysProxySetMode
                    | OperationKind::SysProxyImport
                    | OperationKind::SysProxyReclaimPort => "Системный прокси",
                    OperationKind::AddFirewall => "Не удалось добавить правило",
                    _ => "Операция не выполнена",
                };
                let text = format!("{prefix}: {err}");
                if kind == OperationKind::SelectProxy {
                    self.pending_proxy_select = None;
                }
                if matches!(
                    kind,
                    OperationKind::SysProxySetMode
                        | OperationKind::SysProxyImport
                        | OperationKind::SysProxyReclaimPort
                ) {
                    self.sysproxy_editor_message = Some(format!("Не выполнено: {err}"));
                }
                if matches!(kind, OperationKind::SaveSettings) {
                    self.settings_error = Some(text.clone());
                }
                if matches!(
                    kind,
                    OperationKind::AddKey
                        | OperationKind::AddConfig
                        | OperationKind::AddSubscription
                        | OperationKind::RemoveKey
                        | OperationKind::RenameKey
                        | OperationKind::RemoveSubscription
                        | OperationKind::UpdateSubscriptions
                ) {
                    self.keys_error_message = Some(text.clone());
                }
                self.notice = Some(Notice {
                    kind: NoticeKind::Error,
                    text,
                });
            }
        }
        follow
    }

    // --- Proxies -------------------------------------------------------------

    pub fn proxy_rows(&self) -> Vec<ProxyRow> {
        let query = self.proxy_search.trim().to_lowercase();
        let mut rows: Vec<ProxyRow> = if self.group.available && !self.group.members.is_empty() {
            self.group
                .members
                .iter()
                .map(|m| ProxyRow {
                    tag: m.tag.clone(),
                    index: m.index,
                    name: m.name.clone(),
                    delay: m.delay,
                    error: m.error.clone(),
                    active: m.tag == self.group.selected,
                    selectable: true,
                })
                .collect()
        } else {
            let single = self.keys.len() == 1;
            self.keys
                .iter()
                .enumerate()
                .map(|(index, link)| ProxyRow {
                    tag: format!("key-{index}"),
                    index: index as i32,
                    name: link_display_name(link, self.keys_masked),
                    delay: 0,
                    error: Some(if single {
                        "единственный сервер; задержка не измерена".into()
                    } else {
                        "группа failover недоступна".into()
                    }),
                    active: single && index == 0,
                    selectable: false,
                })
                .collect()
        };
        rows.retain(|row| query.is_empty() || row.name.to_lowercase().contains(&query));
        if self.proxy_available_only {
            rows.retain(|row| row.delay > 0 && row.error.is_none());
        }
        match self.proxy_sort {
            ProxySort::Index => rows.sort_by_key(|row| row.index),
            ProxySort::Name => rows.sort_by_key(|a| a.name.to_lowercase()),
            ProxySort::Latency => rows.sort_by(|a, b| {
                let ak = if a.delay > 0 { a.delay } else { i32::MAX };
                let bk = if b.delay > 0 { b.delay } else { i32::MAX };
                ak.cmp(&bk).then_with(|| a.index.cmp(&b.index))
            }),
        }
        rows
    }

    pub fn max_proxy_delay(&self) -> i32 {
        self.proxy_rows()
            .iter()
            .filter(|r| r.delay > 0)
            .map(|r| r.delay)
            .max()
            .unwrap_or(0)
    }

    pub fn select_proxy(&mut self, tag: &str) -> Option<Request> {
        if self.pending.contains("select-proxy") {
            return None;
        }
        if tag != "auto" && !self.group.members.iter().any(|m| m.tag == tag) {
            self.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: "Выбранный сервер отсутствует в текущей группе".into(),
            });
            return None;
        }
        let tag = tag.to_string();
        let req = Request::SelectProxy(tag);
        let epoch = self.begin_request(&req)?;
        self.generation = epoch;
        Some(req)
    }

    pub fn auto_select_proxy_request(&self) -> Option<Request> {
        if self.group.available
            && self.pending_mode.is_none()
            && !self.pending.contains("select-proxy")
        {
            Some(Request::SelectProxy("auto".into()))
        } else {
            None
        }
    }

    // --- System proxy --------------------------------------------------------

    pub fn validate_sysproxy_draft(&mut self) -> Result<(), String> {
        match validate_sysproxy_text(&self.sysproxy_draft) {
            Ok(lines) => {
                self.sysproxy_editor_message = Some(format!("Проверка пройдена: строк {lines}"));
                Ok(())
            }
            Err(err) => {
                self.sysproxy_editor_message = Some(format!("Ошибка проверки: {err}"));
                Err(err)
            }
        }
    }

    pub fn apply_sysproxy_draft_request(&mut self) -> Option<Request> {
        if let Err(err) = validate_sysproxy_text(&self.sysproxy_draft) {
            self.sysproxy_editor_message = Some(format!("Ошибка проверки: {err}"));
            return None;
        }
        let req = Request::SysProxyImport(self.sysproxy_draft.clone());
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn cancel_sysproxy_draft(&mut self) {
        self.sysproxy_draft = self.sysproxy_config.clone();
        self.sysproxy_draft_dirty = false;
        self.sysproxy_editor_message = None;
        self.sysproxy_mode_draft = self.sysproxy.desired_mode().to_string();
        self.notice = Some(Notice {
            kind: NoticeKind::Info,
            text: "Несохранённые изменения системного прокси отменены".into(),
        });
    }

    pub fn apply_sysproxy_mode_request(&mut self) -> Option<Request> {
        let mode = self.sysproxy_mode_draft.clone();
        if !matches!(mode.as_str(), "off" | "exclude" | "include") {
            self.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: "Выберите режим: выкл, исключение или включение".into(),
            });
            return None;
        }
        let req = Request::SysProxySetMode(mode);
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn mark_sysproxy_draft_dirty(&mut self) {
        self.sysproxy_draft_dirty = true;
        self.sysproxy_editor_message = None;
    }

    // --- Connections ---------------------------------------------------------

    pub fn filtered_connections(&self) -> Vec<&ConnectionRow> {
        let query = self.connection_search.trim().to_lowercase();
        self.connections
            .rows
            .iter()
            .filter(|row| {
                query.is_empty()
                    || [
                        row.app.as_str(),
                        row.process.as_str(),
                        row.host.as_str(),
                        row.port.as_str(),
                        row.network.as_str(),
                        row.rule.as_str(),
                        &row.chain.join(" "),
                    ]
                    .iter()
                    .any(|v| v.to_lowercase().contains(&query))
            })
            .collect()
    }

    pub fn connections_empty_message(&self) -> Option<String> {
        if let Some(err) = &self.connections_error {
            return Some(format!("Не удалось получить соединения: {err}"));
        }
        if !self.connections_loaded {
            return Some("Загрузка соединений…".into());
        }
        match self.connections.state.as_str() {
            "no_mode" => Some("Режим прокси или VPN не запущен — соединений нет.".into()),
            "api_disabled" => {
                Some("Clash API отключён в настройках — список соединений недоступен.".into())
            }
            "api_unreachable" => Some(format!(
                "Clash API недоступен{}",
                self.connections
                    .detail
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default()
            )),
            "idle" => Some("Режим активен, но активных соединений сейчас нет.".into()),
            "active" if self.filtered_connections().is_empty() => {
                Some("Нет соединений, подходящих под фильтр.".into())
            }
            _ => None,
        }
    }

    pub fn build_firewall_rule(&mut self) -> Result<FirewallRule, String> {
        let value = self.firewall_value.trim();
        if !matches!(self.firewall_action.as_str(), "block" | "allow") {
            return Err("Действие должно быть block или allow".into());
        }
        if value.is_empty() {
            return Err("Укажите домен, CIDR или имя процесса".into());
        }
        if value.contains(char::is_whitespace) {
            return Err("Значение правила не должно содержать пробелы".into());
        }
        let mut rule = FirewallRule {
            id: String::new(),
            action: self.firewall_action.clone(),
            domain: None,
            cidr: None,
            process: None,
        };
        match self.firewall_kind.as_str() {
            "domain" => rule.domain = Some(value.to_string()),
            "cidr" => {
                validate_ipv4_cidr(value)?;
                rule.cidr = Some(value.to_string());
            }
            "process" => rule.process = Some(value.to_string()),
            _ => return Err("Выберите тип правила: домен, CIDR или процесс".into()),
        }
        Ok(rule)
    }

    pub fn add_firewall_request(&mut self) -> Option<Request> {
        match self.build_firewall_rule() {
            Ok(rule) => {
                let req = Request::AddFirewall(rule);
                self.begin_request(&req)?;
                self.firewall_value.clear();
                Some(req)
            }
            Err(err) => {
                self.notice = Some(Notice {
                    kind: NoticeKind::Error,
                    text: err,
                });
                None
            }
        }
    }

    pub fn request_close_connection(&mut self, id: &str) {
        if id.is_empty() || self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Закрыть соединение?".into(),
            message: "Активное соединение будет разорвано. Приложение сможет открыть его заново."
                .into(),
            confirm_label: "Закрыть".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::CloseConnection(id.to_string()),
        }));
    }

    pub fn filtered_apps(&self) -> Vec<&Application> {
        let query = self.app_search.trim().to_lowercase();
        self.apps
            .iter()
            .filter(|a| {
                query.is_empty()
                    || a.name.to_lowercase().contains(&query)
                    || a.bundle_id.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn filtered_procs(&self) -> Vec<&ProcInfo> {
        let query = self.app_search.trim().to_lowercase();
        self.procs
            .iter()
            .filter(|p| {
                query.is_empty()
                    || p.name.to_lowercase().contains(&query)
                    || p.pid.to_string().contains(&query)
                    || p.ports.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn filtered_proxied_apps(&self) -> Vec<&ProxiedApp> {
        let query = self.app_search.trim().to_lowercase();
        self.proxied_apps
            .iter()
            .filter(|a| {
                query.is_empty()
                    || a.name.to_lowercase().contains(&query)
                    || a.bundle_id.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn extension_state_ru(&self) -> (&'static str, &'static str) {
        if !self.status.netext_supported {
            return (
                "Системное расширение не поддерживается",
                "Маршрутизация по приложениям через системное расширение доступна только в macOS. На Linux используются правила процессов.",
            );
        }
        if !self.status.netext_available {
            return (
                "Расширение не установлено или не разрешено",
                "Откройте «Системные настройки → Конфиденциальность и безопасность», разрешите расширение Singctl и повторите проверку. Без разрешения захват трафика приложений не работает.",
            );
        }
        (
            "Расширение активировано, захват не подтверждён",
            "Система сообщает, что расширение установлено и разрешено. Это не подтверждает, что трафик приложения уже перехватывается: проверьте соединение после включения правила.",
        )
    }

    pub fn route_app_request(&mut self, bundle_id: &str) -> Option<Request> {
        let req = Request::AppRoute(bundle_id.to_string());
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn unroute_app_request(&mut self, bundle_id: &str) -> Option<Request> {
        let req = Request::AppUnroute(bundle_id.to_string());
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn launch_app_request(&mut self, bundle_id: &str) -> Option<Request> {
        let req = Request::AppLaunch(bundle_id.to_string());
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn set_app_enabled_request(&mut self, bundle_id: &str, enabled: bool) -> Option<Request> {
        let req = Request::AppSetEnabled {
            bundle_id: bundle_id.to_string(),
            enabled,
        };
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn request_remove_app(&mut self, bundle_id: &str, name: &str) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Удалить приложение из списка?".into(),
            message: format!(
                "«{name}» будет удалено из сохранённых правил маршрутизации. Настройки самого приложения не изменятся."
            ),
            confirm_label: "Удалить".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::RemoveApp(bundle_id.to_string()),
        }));
    }

    pub fn proc_route_request(&mut self, pid: i32) -> Option<Request> {
        let req = Request::ProcRoute(pid);
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn proc_unroute_request(&mut self, pid: i32) -> Option<Request> {
        let req = Request::ProcUnroute(pid);
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn proc_restart_request(&mut self, pid: i32) -> Option<Request> {
        let req = Request::ProcRestart(pid);
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn request_kill_process(&mut self, pid: i32, name: &str) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Завершить процесс?".into(),
            message: format!(
                "Процесс «{name}» (PID {pid}) будет завершён. Несохранённые данные в приложении могут быть потеряны."
            ),
            confirm_label: "Завершить".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::KillProcess(pid),
        }));
    }

    pub fn launch_command_request(&mut self) -> Option<Request> {
        let argv = match split_command_line(&self.app_launch_command) {
            Ok(argv) => argv,
            Err(err) => {
                self.notice = Some(Notice {
                    kind: NoticeKind::Error,
                    text: err,
                });
                return None;
            }
        };
        if argv.is_empty() {
            self.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: "Введите команду и аргументы для запуска".into(),
            });
            return None;
        }
        let req = Request::ProcLaunch(argv);
        self.begin_request(&req)?;
        self.app_launch_command.clear();
        Some(req)
    }

    // --- Keys ---------------------------------------------------------------

    pub fn filtered_keys(&self) -> Vec<KeyRow> {
        let query = self.keys_search.trim().to_lowercase();
        let owned_links: HashSet<&str> = self
            .subscriptions
            .iter()
            .flat_map(|s| s.links.iter().map(String::as_str))
            .collect();
        self.keys
            .iter()
            .enumerate()
            .map(|(index, link)| KeyRow {
                index,
                protocol: link_protocol(link),
                name: link_name(link, index),
                display: link_display_name(link, self.keys_masked),
                subscription_owned: owned_links.contains(link.as_str()),
            })
            .filter(|row| {
                query.is_empty()
                    || row.display.to_lowercase().contains(&query)
                    || row.protocol.to_lowercase().contains(&query)
                    || row.index.to_string() == query
            })
            .collect()
    }

    pub fn submit_add_key_request(&mut self) -> Option<Request> {
        let req = match self.add_key_mode {
            AddKeyMode::Link => Request::AddKey(self.key_link_draft.clone()),
            AddKeyMode::Config => Request::AddConfig(self.key_config_draft.clone()),
            AddKeyMode::Subscription => Request::AddSubscription(self.sub_url_draft.clone()),
        };
        if let Request::AddKey(v) = &req
            && v.trim().is_empty()
        {
            self.keys_error_message = Some("Вставьте ссылку ключа".into());
            return None;
        }
        if let Request::AddConfig(v) = &req
            && v.trim().is_empty()
        {
            self.keys_error_message = Some("Вставьте конфигурацию WireGuard".into());
            return None;
        }
        if let Request::AddSubscription(v) = &req
            && v.trim().is_empty()
        {
            self.keys_error_message = Some("Введите URL подписки".into());
            return None;
        }
        self.keys_error_message = None;
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn request_delete_key(&mut self, index: usize) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Удалить ключ?".into(),
            message: format!(
                "Ключ №{} будет удалён из профиля. Подписки удаляются целиком в разделе подписок.",
                index + 1
            ),
            confirm_label: "Удалить".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::DeleteKey(index),
        }));
    }

    pub fn request_rename_key(&mut self, index: usize, current_name: &str) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::RenameKey {
            index,
            draft: current_name.to_string(),
        });
    }

    pub fn submit_rename_key(&mut self) -> Option<Request> {
        let Some(Dialog::RenameKey { index, draft }) = self.dialog.clone() else {
            return None;
        };
        if draft.trim().is_empty() {
            self.keys_error_message = Some("Введите новое название ключа".into());
            return None;
        }
        let req = Request::RenameKey { index, name: draft };
        self.begin_request(&req)?;
        self.dialog = None;
        Some(req)
    }

    pub fn request_delete_subscription(&mut self, url: &str, label: &str) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Удалить подписку?".into(),
            message: format!(
                "Подписка «{label}» и все серверы, которые она добавила, будут удалены."
            ),
            confirm_label: "Удалить".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::DeleteSubscription(url.to_string()),
        }));
    }

    pub fn update_subscriptions_request(&mut self) -> Option<Request> {
        let req = Request::UpdateSubscriptions;
        self.begin_request(&req)?;
        Some(req)
    }

    // --- Settings & lifecycle ------------------------------------------------

    pub fn is_settings_dirty(&self) -> bool {
        match self.settings_draft.to_settings() {
            Ok(s) => s != self.settings,
            Err(_) => true,
        }
    }

    pub fn save_settings_request(&mut self) -> Option<Request> {
        match self.settings_draft.to_settings() {
            Ok(settings) => {
                self.settings_dirty = true;
                self.settings_error = None;
                let req = Request::SaveSettings(settings);
                self.begin_request(&req)?;
                Some(req)
            }
            Err(err) => {
                self.settings_error = Some(err);
                None
            }
        }
    }

    pub fn revert_settings(&mut self) {
        self.settings_draft = SettingsDraft::from_settings(&self.settings);
        self.settings_dirty = false;
        self.settings_error = None;
    }

    pub fn request_stop_service(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Остановить службу Singctl?".into(),
            message: "Подключение будет остановлено, маршрутизация и системный прокси, принадлежащие Singctl, будут освобождены. Профили и ключи сохранятся.".into(),
            confirm_label: "Остановить службу".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::StopService,
        }));
    }

    /// Initiates a mode change. VPN can require confirmation according to the
    /// user's preference. Returns a request to dispatch immediately, if any.
    pub fn request_mode(&mut self, mode: &str) -> Option<Request> {
        if self.dialog.is_some() {
            return None;
        }
        if !self.daemon_connected && mode != "off" && !matches!(mode, "proxy" | "vpn") {
            self.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: "Некорректный режим подключения".into(),
            });
            return None;
        }
        if self.pending.contains("set-mode") || self.status.mode == "stopping" {
            return None;
        }
        if mode == "vpn" && self.prefs.confirm_before_vpn && self.status.mode != "vpn" {
            self.dialog = Some(Dialog::Confirm(ConfirmDialog {
                title: "Включить VPN?".into(),
                message: "Весь системный трафик будет направлен через туннель Singctl. При недоступности выбранного сервера прямой выход не используется.".into(),
                confirm_label: "Включить VPN".into(),
                destructive: false,
                confirm_focused: false,
                action: ConfirmAction::SwitchMode("vpn".into()),
            }));
            return None;
        }
        self.dispatch_mode(mode)
    }

    fn dispatch_mode(&mut self, mode: &str) -> Option<Request> {
        let req = Request::SetMode(mode.to_string());
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn restart_connection_request(&mut self) -> Option<Request> {
        if !self.daemon_connected {
            return None;
        }
        let mode = match self.status.mode.as_str() {
            "vpn" | "protecting" | "vpn-lost" => "vpn",
            "proxy" => "proxy",
            _ => "proxy",
        };
        self.begin_request(&Request::SetMode(mode.into()))?;
        // Applying the same mode re-enables routing and resets stale paths.
        Some(Request::SetMode(mode.into()))
    }

    // --- Dialogs -------------------------------------------------------------

    pub fn close_dialog(&mut self) {
        self.dialog = None;
    }

    pub fn confirm_dialog_activate(&mut self, accept: bool) -> Option<Request> {
        let Some(Dialog::Confirm(confirm)) = self.dialog.clone() else {
            return None;
        };
        self.dialog = None;
        if !accept {
            return None;
        }
        match confirm.action {
            ConfirmAction::DeleteKey(index) => self.dispatch_simple(Request::RemoveKey(index)),
            ConfirmAction::DeleteSubscription(url) => {
                self.dispatch_simple(Request::RemoveSubscription(url))
            }
            ConfirmAction::KillProcess(pid) => self.dispatch_simple(Request::ProcKill(pid)),
            ConfirmAction::CloseConnection(id) => {
                self.dispatch_simple(Request::CloseConnection(id))
            }
            ConfirmAction::StopService => self.dispatch_simple(Request::StopService),
            ConfirmAction::RemoveApp(bundle) => self.dispatch_simple(Request::AppRemove(bundle)),
            ConfirmAction::RemoveFirewall(id) => self.dispatch_simple(Request::RemoveFirewall(id)),
            ConfirmAction::SwitchMode(mode) => {
                let req = Request::SetMode(mode);
                let epoch = self.begin_request(&req)?;
                self.generation = epoch;
                Some(req)
            }
        }
    }

    pub fn confirm_dialog_tab(&mut self) {
        if let Some(Dialog::Confirm(confirm)) = &mut self.dialog {
            confirm.confirm_focused = !confirm.confirm_focused;
        }
    }

    pub fn confirm_dialog_focused_accept(&mut self) -> Option<Request> {
        let accept = match &self.dialog {
            Some(Dialog::Confirm(confirm)) => confirm.confirm_focused,
            _ => return None,
        };
        self.confirm_dialog_activate(accept)
    }

    fn dispatch_simple(&mut self, req: Request) -> Option<Request> {
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn request_remove_firewall(&mut self, rule: &FirewallRule) {
        if self.dialog.is_some() {
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "Удалить правило firewall?".into(),
            message: format!(
                "Правило {} {} будет удалено из конфигурации маршрутизации.",
                rule.action,
                rule.match_value()
            ),
            confirm_label: "Удалить".into(),
            destructive: true,
            confirm_focused: false,
            action: ConfirmAction::RemoveFirewall(rule.id.clone()),
        }));
    }

    // --- Updates -------------------------------------------------------------

    pub fn update_dialog(&self) -> Option<&UpdateDialogState> {
        match &self.dialog {
            Some(Dialog::Update(dialog)) => Some(dialog),
            _ => None,
        }
    }

    fn apply_update_check(&mut self, auto: bool, result: Result<UpdateCheck, String>, now_ms: u64) {
        if auto {
            self.last_auto_check_ms = Some(now_ms);
        }
        let check = match result {
            Ok(check) => check,
            Err(err) => {
                let text = format!("Не удалось проверить обновления: {err}");
                self.update_error = Some(text.clone());
                if !auto {
                    self.update_result_text = Some(text.clone());
                }
                self.notice = Some(Notice {
                    kind: NoticeKind::Error,
                    text,
                });
                return;
            }
        };
        match check.status.as_str() {
            "available" => {
                if let Some(Dialog::Update(existing)) = &self.dialog
                    && matches!(existing.phase, UpdatePhase::Installing)
                    && auto
                {
                    // Do not overwrite Settings' cached check or the current
                    // consent while an explicit install is already running.
                    return;
                }
                self.update_last_check = Some(check.clone());
                self.update_error = None;
                self.update_result_text = Some(format!(
                    "Доступна версия {} (текущая {}).",
                    check.version, check.current
                ));
                let token = check.token.clone();
                let version = check.version.clone();
                let session_suppressed =
                    self.deferred_tokens.contains(&token) || self.skipped_tokens.contains(&token);
                let version_suppressed = self.skipped_versions.contains(&version);
                if auto && (session_suppressed || version_suppressed) {
                    return;
                }
                if let Some(Dialog::Update(existing)) = &self.dialog {
                    if existing.offer.token == check.token
                        && existing.offer.version == check.version
                        && existing.offer.size == check.size
                        && existing.offer.url == check.url
                    {
                        // Duplicate offer: keep the current dialog, phase and focus.
                        return;
                    }
                } else if self.dialog.is_some() {
                    // Never replace a confirm/rename modal with an update popup.
                    // Keep the offer and show it after the current modal closes.
                    self.queued_update_offer = Some((check, auto));
                    return;
                }
                self.queued_update_offer = None;
                self.dialog = Some(Dialog::Update(UpdateDialogState {
                    offer: check,
                    phase: UpdatePhase::Consent,
                    focus: UpdateFocus::Later,
                    progress: UpdateProgressState::default(),
                    cancel_requested: false,
                }));
            }
            "current" => {
                self.update_last_check = Some(check.clone());
                self.queued_update_offer = None;
                self.update_error = None;
                let text = if check.message.is_empty() {
                    format!(
                        "Установлена актуальная версия {}.",
                        if check.current.is_empty() {
                            crate::VERSION
                        } else {
                            &check.current
                        }
                    )
                } else {
                    check.message.clone()
                };
                self.update_result_text = Some(text.clone());
                if let Some(Dialog::Update(d)) = &self.dialog
                    && matches!(d.phase, UpdatePhase::Consent)
                {
                    // The daemon confirms nothing newer is available; a stale
                    // consent prompt must not remain on screen.
                    self.dialog = None;
                }
                if !auto {
                    self.notice = Some(Notice {
                        kind: NoticeKind::Info,
                        text,
                    });
                }
            }
            "deferred" => {
                self.update_last_check = Some(check.clone());
                self.update_error = None;
                let text = if check.message.is_empty() {
                    "Проверка обновлений отложена.".into()
                } else {
                    check.message.clone()
                };
                if auto {
                    self.update_result_text = Some(text);
                } else {
                    self.update_result_text = Some(text.clone());
                    self.notice = Some(Notice {
                        kind: NoticeKind::Info,
                        text,
                    });
                }
            }
            "error" => {
                self.update_last_check = Some(check.clone());
                let text = if check.message.is_empty() {
                    "Ошибка проверки обновлений: служба обновления не указала причину.".into()
                } else {
                    check.message.clone()
                };
                self.update_error = Some(text.clone());
                self.update_result_text = Some(text.clone());
                self.notice = Some(Notice {
                    kind: NoticeKind::Error,
                    text,
                });
            }
            other => {
                self.update_last_check = Some(check.clone());
                let text = format!("Неизвестный статус проверки обновлений: {other}");
                self.update_error = Some(text.clone());
                self.notice = Some(Notice {
                    kind: NoticeKind::Error,
                    text,
                });
            }
        }
    }

    fn apply_update_action(
        &mut self,
        kind: UpdateActionKind,
        result: Result<UpdateActionReply, String>,
    ) {
        match kind {
            UpdateActionKind::Install => {
                enum InstallOutcome {
                    Installed {
                        message: String,
                        relaunch_started: bool,
                    },
                    Cancelled(String),
                    Failed(String),
                }
                let was_cancel_requested = self
                    .update_dialog()
                    .map(|d| matches!(d.phase, UpdatePhase::Installing) && d.cancel_requested)
                    .unwrap_or(false);
                let classify_error = |message: String| {
                    if was_cancel_requested && is_cancel_reply(&message) {
                        InstallOutcome::Cancelled(localize_cancel_message(&message))
                    } else {
                        InstallOutcome::Failed(localize_install_error(&message))
                    }
                };
                let outcome = match result {
                    Ok(reply) if reply.status == "installed" => InstallOutcome::Installed {
                        message: reply.message,
                        relaunch_started: reply.relaunch_started,
                    },
                    Ok(reply) if reply.status == "error" => classify_error(reply.message),
                    Ok(reply) => InstallOutcome::Failed(format!(
                        "Неожиданный статус установки: {}",
                        reply.status
                    )),
                    Err(err) => classify_error(err),
                };
                self.update_relaunch_requested = false;
                match outcome {
                    InstallOutcome::Installed {
                        message,
                        relaunch_started: true,
                    } => {
                        let message = if message.is_empty() {
                            "Обновление установлено. Новый Singctl запущен.".into()
                        } else {
                            message
                        };
                        self.queued_update_offer = None;
                        if let Some(Dialog::Update(d)) = &mut self.dialog {
                            d.phase = UpdatePhase::Installed(message.clone());
                            d.cancel_requested = false;
                        }
                        self.update_error = None;
                        self.update_result_text = Some(message.clone());
                        self.update_relaunch_requested = true;
                        self.notice = Some(Notice {
                            kind: NoticeKind::Success,
                            text: message,
                        });
                    }
                    InstallOutcome::Installed {
                        message,
                        relaunch_started: false,
                    } => {
                        let message = if message.is_empty() {
                            "Обновление установлено, но новый Singctl не был запущен. Закройте это окно и запустите Singctl вручную.".into()
                        } else {
                            message
                        };
                        self.queued_update_offer = None;
                        if let Some(Dialog::Update(d)) = &mut self.dialog {
                            d.phase = UpdatePhase::InstalledNotRestarted(message.clone());
                            d.cancel_requested = false;
                        }
                        // Do not quit the old GUI: relaunch did not succeed.
                        self.update_relaunch_requested = false;
                        self.update_error = None;
                        self.update_result_text = Some(message.clone());
                        self.notice = Some(Notice {
                            kind: NoticeKind::Info,
                            text: message,
                        });
                    }
                    InstallOutcome::Cancelled(message) => {
                        if let Some(Dialog::Update(d)) = &mut self.dialog {
                            d.phase = UpdatePhase::Cancelled(message.clone());
                            d.focus = UpdateFocus::Later;
                            d.cancel_requested = false;
                            d.progress = UpdateProgressState::default();
                        }
                        self.update_relaunch_requested = false;
                        self.update_error = None;
                        self.update_result_text = Some(message.clone());
                        self.notice = Some(Notice {
                            kind: NoticeKind::Info,
                            text: message,
                        });
                    }
                    InstallOutcome::Failed(err) => {
                        if let Some(Dialog::Update(d)) = &mut self.dialog {
                            d.phase = UpdatePhase::Error(err.clone());
                            d.focus = UpdateFocus::Retry;
                            d.cancel_requested = false;
                        }
                        self.update_relaunch_requested = false;
                        self.update_error = Some(err.clone());
                        self.update_result_text = Some(err.clone());
                        self.notice = Some(Notice {
                            kind: NoticeKind::Error,
                            text: err,
                        });
                    }
                }
            }
            UpdateActionKind::Later | UpdateActionKind::Skip => match result {
                Ok(reply) if reply.status == "error" => {
                    let text = if reply.message.is_empty() {
                        "Не удалось сохранить выбор по обновлению".into()
                    } else {
                        reply.message
                    };
                    self.update_error = Some(text.clone());
                    self.notice = Some(Notice {
                        kind: NoticeKind::Error,
                        text,
                    });
                }
                Ok(_) => {
                    self.update_error = None;
                }
                Err(err) => {
                    self.update_error = Some(err.clone());
                    self.notice = Some(Notice {
                        kind: NoticeKind::Error,
                        text: format!("Не удалось сохранить выбор по обновлению: {err}"),
                    });
                }
            },
        }
    }

    /// Applies one progress event from the direct updater worker. Only an
    /// in-flight install consumes progress; stale events are ignored.
    pub fn apply_update_progress(&mut self, event: UpdateProgressEvent) -> bool {
        let Some(Dialog::Update(dialog)) = &mut self.dialog else {
            return false;
        };
        if !matches!(dialog.phase, UpdatePhase::Installing) {
            return false;
        }
        dialog.progress = UpdateProgressState {
            stage: UpdateStage::from_wire(&event.stage),
            downloaded: event.downloaded,
            total: event.total,
        };
        true
    }

    pub fn update_cancel_allowed(&self) -> bool {
        match &self.dialog {
            Some(Dialog::Update(dialog)) if matches!(dialog.phase, UpdatePhase::Installing) => {
                dialog.progress.stage.cancel_allowed() && !dialog.cancel_requested
            }
            _ => false,
        }
    }

    /// Requests pre-replacement cancellation once. Returns false when the
    /// phase is not Installing, cancellation was already requested, or the
    /// updater has reached the unsafe replacement/verification stage.
    pub fn request_update_cancel(&mut self) -> bool {
        let Some(Dialog::Update(dialog)) = &mut self.dialog else {
            return false;
        };
        if !matches!(dialog.phase, UpdatePhase::Installing)
            || dialog.cancel_requested
            || !dialog.progress.stage.cancel_allowed()
        {
            return false;
        }
        dialog.cancel_requested = true;
        true
    }

    pub fn update_cancel_was_outrun(&self) -> bool {
        matches!(
            &self.dialog,
            Some(Dialog::Update(dialog))
                if matches!(dialog.phase, UpdatePhase::Installing)
                    && dialog.cancel_requested
                    && !dialog.progress.stage.cancel_allowed()
        )
    }

    /// Called by the UI worker drain. True only when an explicit, confirmed    /// Called by the UI worker drain. True only when an explicit, confirmed
    /// installation succeeded, the post-install executable was verified and
    /// the new GUI process was spawned successfully.
    pub fn take_update_relaunch_request(&mut self) -> bool {
        std::mem::take(&mut self.update_relaunch_requested)
    }

    /// Promotes an offer that arrived while another modal was open. Returns
    /// true when a consent dialog was opened.
    pub fn promote_queued_update_dialog(&mut self) -> bool {
        if self.dialog.is_some() {
            return false;
        }
        let Some((offer, auto)) = self.queued_update_offer.take() else {
            return false;
        };
        if auto {
            let suppressed = self.deferred_tokens.contains(&offer.token)
                || self.skipped_tokens.contains(&offer.token)
                || self.skipped_versions.contains(&offer.version);
            if suppressed {
                return false;
            }
        }
        self.dialog = Some(Dialog::Update(UpdateDialogState {
            offer,
            phase: UpdatePhase::Consent,
            focus: UpdateFocus::Later,
            progress: UpdateProgressState::default(),
            cancel_requested: false,
        }));
        true
    }

    pub fn manual_update_check_request(&mut self) -> Option<Request> {
        if matches!(
            self.update_dialog().map(|d| &d.phase),
            Some(UpdatePhase::Installing)
        ) {
            return None;
        }
        let req = Request::UpdateCheck { auto: false };
        self.begin_request(&req)?;
        Some(req)
    }

    pub fn maybe_auto_update_check(&mut self, now_ms: u64) -> Option<Request> {
        if let Some(last) = self.last_auto_check_ms
            && now_ms.saturating_sub(last) < crate::AUTO_UPDATE_TICK_MS
        {
            return None;
        }
        if matches!(
            self.update_dialog().map(|d| &d.phase),
            Some(UpdatePhase::Installing)
        ) {
            return None;
        }
        let req = Request::UpdateCheck { auto: true };
        self.begin_request(&req)?;
        // Do not start another timer window until the response arrives.
        self.last_auto_check_ms = Some(now_ms);
        Some(req)
    }

    pub fn update_dialog_tab(&mut self, backwards: bool) {
        let Some(Dialog::Update(dialog)) = &mut self.dialog else {
            return;
        };
        let order: &[UpdateFocus] = match dialog.phase {
            UpdatePhase::Consent => &[UpdateFocus::Later, UpdateFocus::Install, UpdateFocus::Skip],
            UpdatePhase::Error(_) | UpdatePhase::Cancelled(_) => {
                &[UpdateFocus::Later, UpdateFocus::Retry]
            }
            UpdatePhase::Installing
            | UpdatePhase::Installed(_)
            | UpdatePhase::InstalledNotRestarted(_) => return,
        };
        let pos = order.iter().position(|f| *f == dialog.focus).unwrap_or(0);
        let next = if backwards {
            (pos + order.len() - 1) % order.len()
        } else {
            (pos + 1) % order.len()
        };
        dialog.focus = order[next];
    }

    pub fn update_dialog_install_request(&mut self) -> Option<Request> {
        let Some(Dialog::Update(dialog)) = &self.dialog else {
            return None;
        };
        if !matches!(
            dialog.phase,
            UpdatePhase::Consent | UpdatePhase::Error(_) | UpdatePhase::Cancelled(_)
        ) {
            return None;
        }
        let token = dialog.offer.token.clone();
        if token.trim().is_empty() || dialog.offer.version.trim().is_empty() {
            if let Some(Dialog::Update(d)) = &mut self.dialog {
                d.phase = UpdatePhase::Error(
                    "Предложение обновления не содержит обязательных данных".into(),
                );
                d.focus = UpdateFocus::Retry;
            }
            return None;
        }
        let req = Request::UpdateInstall(token);
        let epoch = self.begin_request(&req)?;
        self.generation = epoch;
        if let Some(Dialog::Update(d)) = &mut self.dialog {
            d.phase = UpdatePhase::Installing;
            d.progress = UpdateProgressState::default();
            d.cancel_requested = false;
            d.focus = UpdateFocus::Cancel;
        }
        Some(req)
    }

    pub fn update_dialog_defer_request(&mut self) -> Option<Request> {
        let Some(Dialog::Update(dialog)) = &self.dialog else {
            return None;
        };
        match &dialog.phase {
            UpdatePhase::Installing => None,
            UpdatePhase::Installed(_) | UpdatePhase::InstalledNotRestarted(_) => {
                self.dialog = None;
                None
            }
            UpdatePhase::Consent | UpdatePhase::Error(_) | UpdatePhase::Cancelled(_) => {
                let token = dialog.offer.token.clone();
                let req = Request::UpdateLater(token.clone());
                self.begin_request(&req)?;
                self.deferred_tokens.insert(token);
                self.dialog = None;
                Some(req)
            }
        }
    }

    pub fn update_dialog_skip_request(&mut self) -> Option<Request> {
        let Some(Dialog::Update(dialog)) = &self.dialog else {
            return None;
        };
        if !matches!(dialog.phase, UpdatePhase::Consent) {
            return None;
        }
        let token = dialog.offer.token.clone();
        let version = dialog.offer.version.clone();
        let req = Request::UpdateSkip(token.clone());
        self.begin_request(&req)?;
        self.skipped_tokens.insert(token);
        self.skipped_versions.insert(version);
        self.dialog = None;
        Some(req)
    }

    /// Enter on the focused update-dialog control.
    pub fn update_dialog_activate_focus(&mut self) -> Option<Request> {
        let focus = self.update_dialog()?.focus;
        match focus {
            UpdateFocus::Later => self.update_dialog_defer_request(),
            UpdateFocus::Install | UpdateFocus::Retry => self.update_dialog_install_request(),
            UpdateFocus::Skip => self.update_dialog_skip_request(),
            UpdateFocus::Cancel => None,
        }
    }

    pub fn dismiss_dialog_with_escape(&mut self) -> Option<Request> {
        match self.dialog.clone() {
            Some(Dialog::Update(_)) => self.update_dialog_defer_request(),
            Some(Dialog::Confirm(_)) | Some(Dialog::RenameKey { .. }) => {
                self.dialog = None;
                None
            }
            None => None,
        }
    }
}

fn is_cancel_reply(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("rollback failed") || lower.contains("откат") {
        return false;
    }
    lower.contains("cancelled before installation")
        || lower.contains("update cancelled")
        || lower.contains("отмен")
}

fn localize_cancel_message(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("previous version") || lower.contains("предыдущая версия") {
        "Обновление отменено до замены. Предыдущая версия сохранена.".into()
    } else {
        "Обновление отменено до замены установки.".into()
    }
}

fn localize_install_error(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return "Установка обновления завершилась ошибкой".into();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("rollback failed") {
        return format!("Ошибка установки и отката: {trimmed}");
    }
    if trimmed.starts_with("Ошибка")
        || trimmed.starts_with("Не удалось")
        || trimmed.starts_with("Служба")
    {
        trimmed.to_string()
    } else {
        format!("Ошибка установки: {trimmed}")
    }
}

/// The old GUI may close only for a real install + verified spawn, never in
/// preview mode. Kept pure so the guard is unit-tested.
pub fn should_quit_after_installed_update(preview: bool, relaunch_requested: bool) -> bool {
    !preview && relaunch_requested
}

pub fn mode_label_ru(mode: &str) -> &'static str {
    match mode {
        "proxy" => "Прокси",
        "vpn" => "VPN",
        "off" => "Выкл",
        "offline" => "Служба недоступна",
        "stopping" => "Остановка",
        "protecting" => "Блокировка после потери VPN",
        "vpn-lost" => "VPN потерян",
        _ => "Неизвестно",
    }
}

pub fn sysproxy_mode_label_ru(mode: &str) -> &'static str {
    match mode {
        "off" => "Выкл",
        "exclude" => "Через прокси всё, кроме списка",
        "include" => "Через прокси только список",
        _ => "Неизвестно",
    }
}

pub fn link_protocol(link: &str) -> String {
    link.split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .unwrap_or_else(|| "config".into())
}

pub fn link_name(link: &str, index: usize) -> String {
    link.rsplit_once('#')
        .map(|(_, frag)| percent_decode_light(frag.trim()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("{} №{}", link_protocol(link), index + 1))
}

pub fn link_display_name(link: &str, masked: bool) -> String {
    let protocol = link_protocol(link);
    let fragment = link
        .rsplit_once('#')
        .map(|(_, frag)| frag.trim())
        .filter(|frag| !frag.is_empty())
        .map(percent_decode_light)
        .unwrap_or_default();
    let host = link
        .split_once("://")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split('/').next())
        .and_then(|authority| {
            authority
                .rsplit_once('@')
                .map(|(_, host)| host)
                .or(Some(authority))
        })
        .unwrap_or("");
    let suffix = if fragment.is_empty() {
        String::new()
    } else {
        format!(" · {fragment}")
    };
    if masked {
        format!("{protocol}://••••••••{suffix}")
    } else if host.is_empty() {
        format!("{protocol}://{link}{suffix}")
    } else {
        format!("{protocol}://{host}{suffix}")
    }
}

pub fn mask_subscription_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "••••••••".into();
    };
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    format!("{scheme}://{host}/••••")
}

fn percent_decode_light(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits a command line into argv without invoking a shell. Supports single
/// and double quotes and backslash escapes.
pub fn split_command_line(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut in_token = false;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err("Незавершённое экранирование в команде".into());
                    }
                } else {
                    current.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err("Незавершённое экранирование в команде".into());
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    in_token = true;
                    current.push(c);
                }
            },
        }
    }
    if quote.is_some() {
        return Err("Незакрытая кавычка в команде".into());
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

fn validate_ipv4_cidr(value: &str) -> Result<(), String> {
    let (ip, prefix) = value
        .split_once('/')
        .ok_or_else(|| "CIDR должен иметь вид 10.0.0.0/8".to_string())?;
    let octets: Vec<&str> = ip.split('.').collect();
    if octets.len() != 4
        || octets
            .iter()
            .any(|part| part.is_empty() || part.len() > 3 || part.parse::<u8>().is_err())
    {
        return Err("Некорректный IPv4-адрес в CIDR".into());
    }
    let prefix: u8 = prefix
        .parse()
        .map_err(|_| "Некорректная длина префикса CIDR".to_string())?;
    if prefix > 32 {
        return Err("Длина префикса CIDR должна быть от 0 до 32".into());
    }
    Ok(())
}

/// Local, structural validator for the system proxy editor. The daemon remains
/// authoritative; this catches obvious mistakes before an apply request.
pub fn validate_sysproxy_text(text: &str) -> Result<usize, String> {
    let lines: Vec<&str> = text.lines().collect();
    if lines
        .iter()
        .all(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
    {
        return Err("Текст правил пуст".into());
    }
    let non_empty = lines.iter().filter(|l| !l.trim().is_empty()).count();
    let has_ini = lines
        .iter()
        .any(|l| l.trim().starts_with('[') && l.trim().ends_with(']'));
    if !has_ini {
        // Plain newline-separated domain list: reject whitespace inside rules.
        for line in &lines {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if t.contains(char::is_whitespace) {
                return Err(format!("Домен не должен содержать пробелы: {t:?}"));
            }
        }
        return Ok(non_empty);
    }
    let mut section = String::new();
    let mut seen_settings = false;
    let mut port: Option<u32> = None;
    let mut pac_port: Option<u32> = None;
    let mut mode: Option<String> = None;
    let mut include_rules = 0usize;
    for (idx, raw) in lines.iter().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                return Err(format!("Строка {}: незакрытая секция", idx + 1));
            }
            let name = line[1..line.len() - 1].trim().to_ascii_lowercase();
            if !matches!(name.as_str(), "settings" | "proxy" | "direct") {
                return Err(format!("Строка {}: неизвестная секция [{name}]", idx + 1));
            }
            section = name;
            if section == "settings" {
                seen_settings = true;
            }
            continue;
        }
        if section.is_empty() {
            return Err(format!("Строка {}: значение вне секции", idx + 1));
        }
        if section == "settings" {
            let Some((key, value)) = line.split_once('=') else {
                return Err(format!("Строка {}: ожидалось key = value", idx + 1));
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "mode" => {
                    if !matches!(value, "off" | "exclude" | "include") {
                        return Err(format!(
                            "Строка {}: mode должен быть off, exclude или include",
                            idx + 1
                        ));
                    }
                    mode = Some(value.to_string());
                }
                "port" => {
                    let p: u32 = value
                        .parse()
                        .map_err(|_| format!("Строка {}: некорректный port", idx + 1))?;
                    if !(1..=65535).contains(&p) {
                        return Err(format!("Строка {}: port вне диапазона", idx + 1));
                    }
                    port = Some(p);
                }
                "pac_port" => {
                    let p: u32 = value
                        .parse()
                        .map_err(|_| format!("Строка {}: некорректный pac_port", idx + 1))?;
                    if p > 65535 {
                        return Err(format!("Строка {}: pac_port вне диапазона", idx + 1));
                    }
                    pac_port = Some(p);
                }
                "host" | "service" => {
                    if value.is_empty() {
                        return Err(format!("Строка {}: {key} не может быть пустым", idx + 1));
                    }
                    if value.contains(char::is_whitespace) {
                        return Err(format!("Строка {}: {key} содержит пробелы", idx + 1));
                    }
                }
                "bypass_plain_hostnames" => {
                    if !matches!(value, "true" | "false") {
                        return Err(format!(
                            "Строка {}: bypass_plain_hostnames должен быть true или false",
                            idx + 1
                        ));
                    }
                }
                _ => {
                    return Err(format!("Строка {}: неизвестный параметр [{key}]", idx + 1));
                }
            }
        } else {
            if line.contains(char::is_whitespace) {
                return Err(format!("Строка {}: правило содержит пробелы", idx + 1));
            }
            if line.contains('/') && !line.contains('*') {
                validate_ipv4_cidr(line)?;
            }
            if section == "proxy" {
                include_rules += 1;
            }
        }
    }
    if !seen_settings {
        return Err("Отсутствует секция [settings]".into());
    }
    if let (Some(port), Some(pac)) = (port, pac_port)
        && pac != 0
        && pac == port
    {
        return Err("PAC-порт не должен совпадать с портом прокси".into());
    }
    if mode.as_deref() == Some("include") && include_rules == 0 {
        return Err("Режим include требует хотя бы одного правила в [proxy]".into());
    }
    Ok(non_empty)
}

fn parse_log_level(line: &str) -> (&'static str, String) {
    let lower = line.to_ascii_lowercase();
    if lower.contains("error") || lower.contains("fatal") || lower.contains("panic") {
        ("error", line.to_string())
    } else if lower.contains("warn") {
        ("warn", line.to_string())
    } else {
        ("info", line.to_string())
    }
}

pub fn format_bytes(value: i64) -> String {
    let v = value.max(0) as f64;
    const UNITS: [&str; 6] = ["Б", "КБ", "МБ", "ГБ", "ТБ", "ПБ"];
    let mut idx = 0usize;
    let mut n = v;
    while n >= 1024.0 && idx + 1 < UNITS.len() {
        n /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} {}", n.round() as i64, UNITS[idx])
    } else {
        format!("{n:.1} {}", UNITS[idx])
    }
}

pub fn format_rate(bytes_per_sec: f64) -> String {
    format!("{}/с", format_bytes(bytes_per_sec.max(0.0).round() as i64))
}

pub fn format_duration_ms(ms: i64) -> String {
    if ms < 0 {
        return "—".into();
    }
    let total = ms / 1000;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h} ч {m:02} мин")
    } else if m > 0 {
        format!("{m} мин {s:02} с")
    } else {
        format!("{s} с")
    }
}

/// Parses RFC3339 UTC timestamps used by the 1.17 wire protocol. Returns the
/// Unix timestamp in seconds, or None for empty/zero Go times.
pub fn parse_rfc3339_unix(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with("0001-01-01") {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year: i64 = raw.get(0..4)?.parse().ok()?;
    let month: i64 = raw.get(5..7)?.parse().ok()?;
    let day: i64 = raw.get(8..10)?.parse().ok()?;
    let hour: i64 = raw.get(11..13)?.parse().ok()?;
    let minute: i64 = raw.get(14..16)?.parse().ok()?;
    let second: i64 = raw.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hour * 3600 + minute * 60 + second)
}

pub fn format_relative_time(iso: &str, now_unix: i64) -> String {
    let Some(ts) = parse_rfc3339_unix(iso) else {
        return "никогда".into();
    };
    let delta = now_unix - ts;
    if delta < 0 {
        return "только что".into();
    }
    if delta < 60 {
        "только что".into()
    } else if delta < 3600 {
        format!("{} мин назад", delta / 60)
    } else if delta < 86400 {
        format!("{} ч назад", delta / 3600)
    } else if delta < 86400 * 30 {
        format!("{} дн назад", delta / 86400)
    } else {
        iso.get(0..10).unwrap_or(iso).to_string()
    }
}

pub fn connection_duration(start: &str, now_unix: i64) -> String {
    parse_rfc3339_unix(start)
        .map(|ts| format_duration_ms((now_unix - ts).max(0) * 1000))
        .unwrap_or_else(|| "—".into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollCadence {
    pub status_ms: Option<u64>,
    pub traffic_ms: Option<u64>,
    pub connections_ms: Option<u64>,
    pub logs_ms: Option<u64>,
}

pub fn polling_cadence(
    visible: bool,
    connected: bool,
    mode: &str,
    log_screen: bool,
    logs_paused: bool,
) -> PollCadence {
    if !visible {
        return PollCadence {
            status_ms: Some(15_000),
            traffic_ms: None,
            connections_ms: None,
            logs_ms: None,
        };
    }
    if !connected {
        return PollCadence {
            status_ms: Some(4_000),
            traffic_ms: None,
            connections_ms: None,
            logs_ms: if log_screen && !logs_paused {
                Some(3_000)
            } else {
                None
            },
        };
    }
    let active = matches!(mode, "proxy" | "vpn");
    PollCadence {
        status_ms: Some(2_000),
        traffic_ms: if active { Some(5_000) } else { None },
        connections_ms: if active { Some(8_000) } else { None },
        logs_ms: if log_screen && !logs_paused {
            Some(1_500)
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{OperationKind, UpdateActionKind};
    use crate::prefs::UiPrefs;

    fn state_connected() -> UiState {
        let mut state = UiState::new(UiPrefs::default());
        state.daemon_connected = true;
        state.status = DaemonStatus {
            pid: 10,
            mode: "proxy".into(),
            started_at: "2026-12-21T10:00:00Z".into(),
            netext_supported: true,
            netext_available: true,
            ..Default::default()
        };
        state.settings_loaded = true;
        state.last_status_at_ms = Some(0);
        state
    }

    #[test]
    fn eight_screens_have_russian_titles_and_order() {
        assert_eq!(Screen::ALL.len(), 8);
        let titles: Vec<_> = Screen::ALL.iter().map(|s| s.title_ru()).collect();
        assert_eq!(
            titles,
            [
                "Обзор",
                "Прокси",
                "Системный прокси",
                "Соединения",
                "Приложения",
                "Ключи",
                "Журнал",
                "Настройки"
            ]
        );
    }

    #[test]
    fn overview_status_offline_and_pending_mode_are_honest() {
        let mut s = UiState::new(UiPrefs::default());
        assert_eq!(s.effective_mode(), "offline");
        assert_eq!(s.protection_title(), "Служба недоступна");
        assert!(s.telemetry_is_stale());

        let mut req = s.begin_request(&Request::LoadOverview).unwrap();
        assert_eq!(req, 0);
        let overview = OverviewData {
            status: DaemonStatus {
                pid: 7,
                mode: "vpn".into(),
                started_at: "start".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        s.apply_response(req, Response::Overview(Ok(overview)), 1000);
        assert_eq!(s.effective_mode(), "vpn");
        assert_eq!(s.protection_title(), "VPN включён");

        req = s.begin_request(&Request::SetMode("off".into())).unwrap();
        assert_eq!(req, 1);
        assert_eq!(s.pending_mode.as_deref(), Some("off"));
        assert_eq!(s.effective_mode(), "off");
        assert_eq!(s.protection_title(), "Переключение режима…");
        // stale overview returned by an older poll must not overwrite pending mode
        let follow = s.apply_response(
            0,
            Response::Overview(Ok(OverviewData {
                status: DaemonStatus {
                    pid: 7,
                    mode: "vpn".into(),
                    started_at: "start".into(),
                    ..Default::default()
                },
                ..Default::default()
            })),
            2000,
        );
        assert!(follow.is_empty());
        assert_eq!(s.effective_mode(), "off");
        let follow = s.apply_response(
            req,
            Response::Operation {
                kind: OperationKind::Mode,
                result: Ok("ok".into()),
            },
            2500,
        );
        assert!(follow.contains(&FollowUp::RefreshOverview));
        assert!(s.pending_mode.is_none());
        assert_eq!(s.status.mode, "off");
    }

    #[test]
    fn traffic_rates_handle_counter_reset_and_stale_state() {
        let mut s = state_connected();
        s.status.mode = "proxy".into();
        s.apply_traffic(
            Traffic {
                up: 100,
                down: 1000,
            },
            0,
        );
        assert!(s.traffic_history.is_empty());
        s.apply_traffic(
            Traffic {
                up: 200,
                down: 2000,
            },
            2000,
        );
        assert_eq!(s.traffic_history.len(), 1);
        assert!((s.current_rates().up_rate - 50.0).abs() < 0.01);
        assert!((s.current_rates().down_rate - 500.0).abs() < 0.01);
        // counter reset: no negative spike
        s.apply_traffic(Traffic { up: 10, down: 20 }, 4000);
        assert!(s.traffic_history.is_empty());
        // offline data must not update chart
        s.daemon_connected = false;
        s.apply_traffic(
            Traffic {
                up: 10000,
                down: 20000,
            },
            6000,
        );
        assert!(s.traffic_history.is_empty());
    }

    #[test]
    fn proxy_filter_sort_and_selection() {
        let mut s = state_connected();
        s.proxies_error = None;
        s.group = ProxyGroup {
            available: true,
            auto: false,
            selected: "proxy-0".into(),
            members: vec![
                ProxyMember {
                    tag: "proxy-0".into(),
                    index: 0,
                    name: "Альфа".into(),
                    delay: 90,
                    error: None,
                },
                ProxyMember {
                    tag: "proxy-1".into(),
                    index: 1,
                    name: "Бета".into(),
                    delay: 20,
                    error: None,
                },
                ProxyMember {
                    tag: "proxy-2".into(),
                    index: 2,
                    name: "Гамма".into(),
                    delay: 0,
                    error: Some("timeout".into()),
                },
            ],
        };
        s.proxy_sort = ProxySort::Latency;
        let rows = s.proxy_rows();
        assert_eq!(rows[0].name, "Бета");
        assert_eq!(rows[2].name, "Гамма");
        assert_eq!(rows[2].error.as_deref(), Some("timeout"));
        assert_eq!(s.max_proxy_delay(), 90);

        s.proxy_available_only = true;
        assert_eq!(s.proxy_rows().len(), 2);
        s.proxy_search = "бет".into();
        assert_eq!(s.proxy_rows().len(), 1);

        let req = s.select_proxy("proxy-2").unwrap();
        assert_eq!(req, Request::SelectProxy("proxy-2".into()));
        assert!(s.select_proxy("unknown").is_none());
    }

    #[test]
    fn keys_are_masked_and_secret_never_rendered() {
        let mut s = state_connected();
        s.keys = vec![
            "vless://super-secret-uuid@host.example:443?security=reality#Мой%20сервер".into(),
            "trojan://hunter2@other.example:443#Другой".into(),
        ];
        let rows = s.filtered_keys();
        assert_eq!(rows[0].protocol, "vless");
        assert!(rows[0].display.contains("••••"));
        assert!(!rows[0].display.contains("super-secret-uuid"));
        assert!(rows[0].display.contains("Мой сервер"));
        assert_eq!(rows[0].name, "Мой сервер");
        assert!(!rows[0].name.contains("super-secret"));
        assert!(!rows[1].display.contains("hunter2"));
        assert_eq!(
            mask_subscription_url("https://panel.example/sub?token=abc"),
            "https://panel.example/••••"
        );
        assert!(!mask_subscription_url("https://panel.example/sub?token=abc").contains("token"));
    }

    #[test]
    fn confirm_dialogs_return_requests_and_cancel_returns_none() {
        let mut s = state_connected();
        s.request_delete_key(2);
        assert!(matches!(s.dialog, Some(Dialog::Confirm(_))));
        assert_eq!(s.confirm_dialog_activate(false), None);
        assert!(s.dialog.is_none());

        s.request_kill_process(501, "Safari");
        // Safe default focus is Cancel: Enter cancels and closes without a request.
        assert_eq!(s.confirm_dialog_focused_accept(), None);
        assert!(s.dialog.is_none());
        s.request_kill_process(501, "Safari");
        s.confirm_dialog_tab();
        assert_eq!(
            s.confirm_dialog_focused_accept(),
            Some(Request::ProcKill(501))
        );
        s.request_delete_subscription("https://example.test/sub", "Sub");
        assert_eq!(
            s.confirm_dialog_activate(true),
            Some(Request::RemoveSubscription(
                "https://example.test/sub".into()
            ))
        );
    }

    #[test]
    fn vpn_confirmation_preference_is_honored() {
        let mut s = state_connected();
        s.dialog = None;
        // proxy mode dispatches immediately
        assert_eq!(
            s.request_mode("proxy"),
            Some(Request::SetMode("proxy".into()))
        );
        s.pending.clear();
        s.pending_mode = None;
        // VPN with confirmation opens dialog and does not dispatch yet
        assert_eq!(s.request_mode("vpn"), None);
        assert!(matches!(s.dialog, Some(Dialog::Confirm(_))));
        assert_eq!(
            s.confirm_dialog_activate(true),
            Some(Request::SetMode("vpn".into()))
        );

        s.pending.clear();
        s.pending_mode = None;
        s.prefs.confirm_before_vpn = false;
        assert_eq!(s.request_mode("vpn"), Some(Request::SetMode("vpn".into())));
    }

    #[test]
    fn sysproxy_validation_and_cancel_restore_config() {
        let mut s = state_connected();
        s.sysproxy_config = "[settings]\nmode = exclude\nservice = Wi-Fi\nhost = 127.0.0.1\nport = 2080\n\n[proxy]\n*.example.com\n\n[direct]\n*.ru\n".into();
        s.sysproxy_draft = s.sysproxy_config.clone();
        assert!(s.validate_sysproxy_draft().is_ok());
        assert!(s.apply_sysproxy_draft_request().is_some());

        s.sysproxy_draft = "[settings]\nmode = include\nservice = Wi-Fi\nhost = 127.0.0.1\nport = 2080\n\n[proxy]\n".into();
        assert!(s.validate_sysproxy_draft().is_err());
        assert!(s.apply_sysproxy_draft_request().is_none());
        s.sysproxy_draft.push_str("*.example.com\n");
        assert!(s.validate_sysproxy_draft().is_ok());
        s.sysproxy_draft = "broken".into();
        s.mark_sysproxy_draft_dirty();
        s.cancel_sysproxy_draft();
        assert_eq!(s.sysproxy_draft, s.sysproxy_config);
        assert!(!s.sysproxy_draft_dirty);
    }

    #[test]
    fn firewall_rule_validation_and_requests() {
        let mut s = state_connected();
        s.firewall_kind = "cidr".into();
        s.firewall_value = "10.0.0.0/33".into();
        assert!(s.build_firewall_rule().is_err());
        s.firewall_value = "10.0.0.0/8".into();
        let req = s.add_firewall_request().unwrap();
        match req {
            Request::AddFirewall(rule) => {
                assert_eq!(rule.cidr.as_deref(), Some("10.0.0.0/8"));
                assert_eq!(rule.action, "block");
            }
            _ => panic!("wrong request"),
        }
        assert!(s.firewall_value.is_empty());
    }

    #[test]
    fn command_line_split_never_invokes_shell() {
        assert_eq!(
            split_command_line(r#"/usr/bin/curl -v "https://example.test/a b" 'x y'"#).unwrap(),
            vec!["/usr/bin/curl", "-v", "https://example.test/a b", "x y"]
        );
        assert!(split_command_line("curl 'oops").is_err());
    }

    #[test]
    fn logs_redact_secrets_filter_level_and_copy() {
        let mut s = state_connected();
        let req = s
            .begin_request(&Request::LoadLogs { console_since: 0 })
            .unwrap();
        let data = LogsData {
            console: Ok(vec![ConsoleLine {
                id: 1,
                pid: 9,
                app: "App".into(),
                stream: "stdout".into(),
                text: "vless://uid@host password=secret".into(),
            }]),
            log: Ok(vec![
                "INFO started".into(),
                "ERROR boom token=abc".into(),
                "WARN slow".into(),
            ]),
        };
        s.apply_response(req, Response::Logs(Ok(data)), 1);
        let all = s.filtered_log_text();
        assert!(!all.contains("uid@host"));
        assert!(!all.contains("password=secret"));
        assert!(!all.contains("token=abc"));
        assert!(all.contains("[скрыто]"));
        s.log_level = LogLevelFilter::Error;
        let errors = s.filtered_log_text();
        assert!(errors.to_lowercase().contains("error"));
        assert!(!errors.contains("WARN slow"));
        s.log_level = LogLevelFilter::All;
        s.log_search = "slow".into();
        assert_eq!(s.filtered_logs().len(), 1);

        // Pause ignores incoming batches.
        s.set_logs_paused(true);
        let before = s.logs.len();
        let req = s
            .begin_request(&Request::LoadLogs { console_since: 1 })
            .unwrap();
        s.apply_response(
            req,
            Response::Logs(Ok(LogsData {
                console: Ok(vec![ConsoleLine {
                    id: 2,
                    pid: 9,
                    app: "App".into(),
                    stream: "stdout".into(),
                    text: "new".into(),
                }]),
                log: Ok(vec!["new".into()]),
            })),
            2,
        );
        assert_eq!(s.logs.len(), before);
    }

    #[test]
    fn update_available_requires_explicit_install_and_prevents_duplicates() {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 28_700_000,
            notes: "Notes".into(),
            url: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0".into(),
            token: "offer-token-1".into(),
            message: String::new(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer.clone()),
            },
            1000,
        );
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.phase, UpdatePhase::Consent);
        assert_eq!(dialog.focus, UpdateFocus::Later, "safe default focus");

        // Duplicate auto check does not reset the dialog or focus.
        if let Some(Dialog::Update(d)) = &mut s.dialog {
            d.focus = UpdateFocus::Install;
        }
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer.clone()),
            },
            2000,
        );
        assert_eq!(s.update_dialog().unwrap().focus, UpdateFocus::Install);

        // Changed token replaces the offer and resets confirmation/focus.
        let mut offer2 = offer.clone();
        offer2.token = "offer-token-2".into();
        offer2.version = "1.20.0".into();
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer2),
            },
            3000,
        );
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.offer.version, "1.20.0");
        assert_eq!(dialog.focus, UpdateFocus::Later);
        assert_eq!(dialog.phase, UpdatePhase::Consent);

        // Same token but changed artifact size must re-request confirmation.
        if let Some(Dialog::Update(d)) = &mut s.dialog {
            d.focus = UpdateFocus::Install;
        }
        let mut offer3 = s.update_dialog().unwrap().offer.clone();
        offer3.size += 1;
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer3),
            },
            4000,
        );
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.phase, UpdatePhase::Consent);
        assert_eq!(dialog.focus, UpdateFocus::Later);
    }

    #[test]
    fn update_install_error_has_retry_and_success_shows_installed() {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok".into(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(offer),
            },
            1,
        );
        let req = s.update_dialog_install_request().unwrap();
        assert_eq!(req, Request::UpdateInstall("tok".into()));
        assert_eq!(s.update_dialog().unwrap().phase, UpdatePhase::Installing);
        // Esc while installing is ignored
        assert_eq!(s.dismiss_dialog_with_escape(), None);
        assert!(s.update_dialog().is_some());

        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply {
                    status: "error".into(),
                    message: "не хватает места".into(),
                    relaunch_started: false,
                }),
            },
            2,
        );
        let d = s.update_dialog().unwrap();
        assert_eq!(
            d.phase,
            UpdatePhase::Error("Ошибка установки: не хватает места".into())
        );
        assert_eq!(d.focus, UpdateFocus::Retry);
        let retry = s.update_dialog_activate_focus().unwrap();
        assert_eq!(retry, Request::UpdateInstall("tok".into()));
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply {
                    status: "installed".into(),
                    message: "Готово".into(),
                    relaunch_started: true,
                }),
            },
            3,
        );
        assert_eq!(
            s.update_dialog().unwrap().phase,
            UpdatePhase::Installed("Готово".into())
        );
        assert!(s.take_update_relaunch_request());
        assert!(!s.take_update_relaunch_request());
        assert_eq!(s.dismiss_dialog_with_escape(), None);
        assert!(s.update_dialog().is_none());
    }

    #[test]
    fn update_later_and_skip_call_backend_and_suppress_auto_repeat() {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok-1".into(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer.clone()),
            },
            1,
        );
        let req = s.update_dialog_defer_request().unwrap();
        assert_eq!(req, Request::UpdateLater("tok-1".into()));
        assert!(s.update_dialog().is_none());
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Later,
                result: Ok(UpdateActionReply {
                    status: "deferred".into(),
                    message: String::new(),
                    relaunch_started: false,
                }),
            },
            2,
        );
        // auto check showing the same offer again is suppressed for this session
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer.clone()),
            },
            3,
        );
        assert!(s.update_dialog().is_none());
        // manual check returns it
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(offer.clone()),
            },
            4,
        );
        assert!(s.update_dialog().is_some());
        let req = s.update_dialog_skip_request().unwrap();
        assert_eq!(req, Request::UpdateSkip("tok-1".into()));
        assert!(s.update_dialog().is_none());
    }

    #[test]
    fn update_network_error_is_not_reported_as_current() {
        let mut s = state_connected();
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Err("офлайн".into()),
            },
            1,
        );
        assert!(s.update_error.as_deref().unwrap().contains("офлайн"));
        assert!(s.update_last_check.is_none());
        assert!(!s.update_result_text.clone().unwrap().contains("актуальная"));
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(UpdateCheck {
                    status: "error".into(),
                    message: "HTTP 429".into(),
                    ..Default::default()
                }),
            },
            2,
        );
        assert!(s.update_error.as_deref().unwrap().contains("429"));
    }

    #[test]
    fn settings_draft_validation_and_preserve_fail_closed() {
        let mut s = state_connected();
        s.settings = Settings {
            socks_port: 1080,
            clash_enabled: true,
            clash_addr: "127.0.0.1:9090".into(),
            url_test_url: "http://example.test/204".into(),
            url_test_interval: "3m".into(),
            url_test_tolerance: 50,
            save_profile: false,
            autostart_mode: "proxy".into(),
            vpn_fail_closed: Some(false),
        };
        s.revert_settings();
        s.settings_draft.socks_port = "70000".into();
        assert!(s.save_settings_request().is_none());
        assert!(s.settings_error.is_some());
        s.settings_draft.socks_port = "1081".into();
        s.settings_draft.vpn_fail_closed = Some(true);
        let req = s.save_settings_request().unwrap();
        match &req {
            Request::SaveSettings(settings) => {
                assert_eq!(settings.socks_port, 1081);
                assert_eq!(settings.vpn_fail_closed, Some(true));
            }
            _ => panic!("wrong request"),
        }
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::Operation {
                kind: OperationKind::SaveSettings,
                result: Ok("ok".into()),
            },
            1,
        );
        assert_eq!(s.settings.socks_port, 1081);
        assert!(!s.settings_dirty);
    }

    #[test]
    fn polling_cadence_slows_when_hidden_or_offline() {
        let active = polling_cadence(true, true, "vpn", false, false);
        assert_eq!(active.status_ms, Some(2000));
        assert_eq!(active.traffic_ms, Some(5000));
        let hidden = polling_cadence(false, true, "vpn", true, false);
        assert_eq!(hidden.status_ms, Some(15000));
        assert_eq!(hidden.traffic_ms, None);
        assert_eq!(hidden.logs_ms, None);
        let off = polling_cadence(true, true, "off", false, false);
        assert_eq!(off.traffic_ms, None);
        let logs = polling_cadence(true, true, "proxy", true, false);
        assert_eq!(logs.logs_ms, Some(1500));
        let paused = polling_cadence(true, true, "proxy", true, true);
        assert_eq!(paused.logs_ms, None);
    }

    #[test]
    fn format_helpers_are_human_readable() {
        assert_eq!(format_bytes(0), "0 Б");
        assert_eq!(format_bytes(1536), "1.5 КБ");
        assert_eq!(format_rate(1024.0), "1.0 КБ/с");
        assert_eq!(format_duration_ms(65_000), "1 мин 05 с");
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_unix("2026-12-21T10:00:00Z"), Some(1797847200));
        assert_eq!(
            format_relative_time("2026-12-21T09:55:00Z", 1797847200),
            "5 мин назад"
        );
        assert_eq!(
            connection_duration("2026-12-21T09:59:00Z", 1797847200),
            "1 мин 00 с"
        );
    }

    #[test]
    fn app_extension_state_is_explicit_not_false_protection() {
        let mut s = state_connected();
        s.status.netext_supported = false;
        assert!(s.extension_state_ru().0.contains("не поддерживается"));
        s.status.netext_supported = true;
        s.status.netext_available = false;
        assert!(s.extension_state_ru().0.contains("не разрешено"));
        s.status.netext_available = true;
        assert!(s.extension_state_ru().0.contains("не подтверждён"));
    }
    #[test]
    fn multiple_keys_without_group_never_claim_first_key_is_active() {
        let mut s = state_connected();
        s.keys = vec![
            "vless://a@example.test:443#A".into(),
            "vless://b@example.test:443#B".into(),
        ];
        s.group = ProxyGroup::default();
        let rows = s.proxy_rows();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| !r.active && !r.selectable));
        assert!(rows.iter().all(|r| r.error.is_some()));

        // Auto selection restores auto=true once the operation succeeds.
        s.group = ProxyGroup {
            available: true,
            auto: false,
            selected: "proxy-0".into(),
            members: vec![
                ProxyMember {
                    tag: "proxy-0".into(),
                    index: 0,
                    name: "A".into(),
                    delay: 10,
                    error: None,
                },
                ProxyMember {
                    tag: "proxy-1".into(),
                    index: 1,
                    name: "B".into(),
                    delay: 20,
                    error: None,
                },
            ],
        };
        let req = s.auto_select_proxy_request().unwrap();
        s.begin_request(&req).unwrap();
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::Operation {
                kind: OperationKind::SelectProxy,
                result: Ok("auto".into()),
            },
            5,
        );
        assert!(s.group.auto);
    }
    #[test]
    fn installed_without_successful_relaunch_never_quits_old_gui() {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok".into(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(offer),
            },
            1,
        );
        let req = s.update_dialog_install_request().unwrap();
        assert_eq!(req, Request::UpdateInstall("tok".into()));
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply {
                    status: "installed".into(),
                    message: "установлено, но не запущено".into(),
                    relaunch_started: false,
                }),
            },
            2,
        );
        assert!(matches!(
            s.update_dialog().unwrap().phase,
            UpdatePhase::InstalledNotRestarted(_)
        ));
        assert!(!s.take_update_relaunch_request());
        assert!(!should_quit_after_installed_update(false, false));
        assert!(!should_quit_after_installed_update(true, true));
        assert!(should_quit_after_installed_update(false, true));
        // Closing the informational phase does not issue later/skip.
        assert_eq!(s.update_dialog_defer_request(), None);
        assert!(s.dialog.is_none());
    }

    #[test]
    fn update_offer_waits_for_open_confirm_modal_and_never_duplicates() {
        let mut s = state_connected();
        s.request_stop_service();
        assert!(matches!(s.dialog, Some(Dialog::Confirm(_))));
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok-queued".into(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer),
            },
            10,
        );
        // Confirm modal is preserved; update offer queued.
        assert!(matches!(s.dialog, Some(Dialog::Confirm(_))));
        assert!(!s.promote_queued_update_dialog());
        // Further modal requests cannot replace or stack dialogs.
        s.request_kill_process(42, "proc");
        s.request_mode("vpn");
        assert!(matches!(s.dialog, Some(Dialog::Confirm(_))));
        s.close_dialog();
        assert!(s.promote_queued_update_dialog());
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.phase, UpdatePhase::Consent);
        assert_eq!(dialog.focus, UpdateFocus::Later);
        // Duplicate promotion does not create a second modal.
        assert!(!s.promote_queued_update_dialog());
        assert!(matches!(s.dialog, Some(Dialog::Update(_))));
        // Confirming install while modal open cannot be replaced by stop dialog.
        s.request_stop_service();
        assert!(matches!(s.dialog, Some(Dialog::Update(_))));
    }

    #[test]
    fn postponed_or_skipped_offer_never_requests_relaunch_and_queued_is_suppressed() {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok-queue-later".into(),
            ..Default::default()
        };
        // Queue behind a confirm dialog, then postpone via session token.
        s.request_stop_service();
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(offer),
            },
            1,
        );
        s.close_dialog();
        assert!(s.promote_queued_update_dialog());
        let req = s.update_dialog_defer_request().unwrap();
        assert_eq!(req, Request::UpdateLater("tok-queue-later".into()));
        assert!(!s.take_update_relaunch_request());
        // Another queued copy of the same offer must not be promoted.
        s.request_stop_service();
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(UpdateCheck {
                    token: "tok-queue-later".into(),
                    version: "1.19.0".into(),
                    size: 100,
                    status: "available".into(),
                    ..Default::default()
                }),
            },
            2,
        );
        s.close_dialog();
        // This queued offer came from an explicit manual check, so it is
        // allowed to return even after the same token was postponed.
        assert!(s.promote_queued_update_dialog());
        assert!(s.update_dialog().is_some());
    }

    #[test]
    fn protection_wording_does_not_overclaim_vpn_or_proxy() {
        let mut s = state_connected();
        s.status.mode = "vpn".into();
        assert_eq!(s.protection_title(), "VPN включён");
        let detail = s.protection_detail();
        assert!(!detail.contains("Весь системный трафик"));
        assert!(detail.contains("не гарантируется"));
        s.status.mode = "proxy".into();
        let detail = s.protection_detail();
        assert!(!detail.contains("работают через выбранный сервер"));
        assert!(detail.contains("только приложения"));
    }
    #[test]
    fn auto_offer_cannot_replace_consent_during_install_or_stale_current_prompt() {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok-install".into(),
            url: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0".into(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(offer.clone()),
            },
            1,
        );
        let req = s.update_dialog_install_request().unwrap();
        assert_eq!(req, Request::UpdateInstall("tok-install".into()));
        // Different offer arriving via auto check while installing must be ignored.
        let req = s
            .begin_request(&Request::UpdateCheck { auto: true })
            .unwrap();
        let mut changed = offer.clone();
        changed.token = "tok-new".into();
        changed.version = "1.20.0".into();
        changed.url = "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.20.0".into();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: true,
                result: Ok(changed),
            },
            2,
        );
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.offer.token, "tok-install");
        assert_eq!(dialog.phase, UpdatePhase::Installing);
        assert_eq!(s.update_last_check.as_ref().unwrap().token, "tok-install");

        // A prompt whose offer is no longer available closes on `current`.
        let mut s = state_connected();
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(offer),
            },
            3,
        );
        assert!(s.update_dialog().is_some());
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(UpdateCheck {
                    status: "current".into(),
                    current: "1.19.0".into(),
                    message: "актуально".into(),
                    ..Default::default()
                }),
            },
            4,
        );
        assert!(s.update_dialog().is_none());
        assert!(!s.take_update_relaunch_request());
    }
    fn open_installing_state() -> UiState {
        let mut s = state_connected();
        let offer = UpdateCheck {
            status: "available".into(),
            version: "1.19.0".into(),
            current: "1.18.0".into(),
            size: 100,
            token: "tok-progress".into(),
            notes: "N".into(),
            url: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0".into(),
            ..Default::default()
        };
        let req = s
            .begin_request(&Request::UpdateCheck { auto: false })
            .unwrap();
        s.apply_response(
            req,
            Response::UpdateCheck {
                auto: false,
                result: Ok(offer),
            },
            1,
        );
        let req = s.update_dialog_install_request().unwrap();
        assert_eq!(req, Request::UpdateInstall("tok-progress".into()));
        s
    }

    #[test]
    fn progress_stage_labels_fraction_and_localized_fraction_text() {
        assert_eq!(
            UpdateStage::from_wire("downloading").label_ru(),
            "Загрузка обновления"
        );
        assert_eq!(
            UpdateStage::from_wire("staging").label_ru(),
            "Проверка подписи и подготовка пакета"
        );
        assert_eq!(
            UpdateStage::from_wire("stopping_service").label_ru(),
            "Остановка службы"
        );
        assert_eq!(
            UpdateStage::from_wire("replacing").label_ru(),
            "Замена установленной версии"
        );
        assert_eq!(
            UpdateStage::from_wire("verifying_new_version").label_ru(),
            "Проверка новой версии"
        );
        assert_eq!(
            UpdateStage::from_wire("restarting_service").label_ru(),
            "Перезапуск службы"
        );
        assert_eq!(
            UpdateStage::from_wire("complete").label_ru(),
            "Установка завершена"
        );
        assert!(!UpdateStage::from_wire("future_unknown_stage").cancel_allowed());
        assert_eq!(
            UpdateStage::from_wire("future_unknown_stage").label_ru(),
            "Выполнение установки"
        );
        for safe in ["", "downloading", "staging", "stopping_service"] {
            assert!(UpdateStage::from_wire(safe).cancel_allowed());
        }
        for unsafe_stage in [
            "replacing",
            "verifying_new_version",
            "restarting_service",
            "complete",
        ] {
            assert!(!UpdateStage::from_wire(unsafe_stage).cancel_allowed());
        }
        let progress = UpdateProgressState {
            stage: UpdateStage::Downloading,
            downloaded: Some(512),
            total: Some(1024),
        };
        assert_eq!(progress.fraction(), Some(0.5));
        assert_eq!(
            progress.progress_text_ru().as_deref(),
            Some("512 Б из 1.0 КБ · 50%")
        );
        let clamped = UpdateProgressState {
            stage: UpdateStage::Downloading,
            downloaded: Some(2048),
            total: Some(1024),
        };
        assert_eq!(clamped.fraction(), Some(1.0));
        assert_eq!(UpdateProgressState::default().progress_text_ru(), None);
    }

    #[test]
    fn cancel_before_replacement_reports_localized_cancelled_without_relaunch() {
        let mut s = open_installing_state();
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.focus, UpdateFocus::Cancel);
        assert_eq!(dialog.progress.stage, UpdateStage::Preparing);
        assert!(s.update_cancel_allowed());

        assert!(s.apply_update_progress(UpdateProgressEvent {
            stage: "downloading".into(),
            downloaded: Some(50),
            total: Some(100),
        }));
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.progress.stage, UpdateStage::Downloading);
        assert!(dialog.progress.fraction().unwrap() - 0.5 < 0.001);
        assert!(s.update_cancel_allowed());

        assert!(s.request_update_cancel());
        assert!(!s.request_update_cancel());
        let dialog = s.update_dialog().unwrap();
        assert!(dialog.cancel_requested);
        assert!(!s.update_cancel_allowed());
        assert!(!s.update_cancel_was_outrun());

        // Cancellation during service stop is still before replacement.
        s.apply_update_progress(UpdateProgressEvent {
            stage: "stopping_service".into(),
            downloaded: None,
            total: None,
        });
        assert!(!s.update_cancel_was_outrun());

        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply {
                    status: "error".into(),
                    message: "update failed: Update cancelled before installation; previous version kept; previous version 1.18.0 restored".into(),
                    relaunch_started: false,
                }),
            },
            2,
        );
        let dialog = s.update_dialog().unwrap();
        assert_eq!(
            dialog.phase,
            UpdatePhase::Cancelled(
                "Обновление отменено до замены. Предыдущая версия сохранена.".into()
            )
        );
        assert_eq!(dialog.focus, UpdateFocus::Later);
        assert!(!s.take_update_relaunch_request());
        assert!(!s.update_cancel_allowed());

        // Retry resets progress/cancel state and starts a new Installing phase.
        s.update_dialog_tab(true);
        assert_eq!(s.update_dialog().unwrap().focus, UpdateFocus::Retry);
        let retry = s.update_dialog_activate_focus().unwrap();
        assert_eq!(retry, Request::UpdateInstall("tok-progress".into()));
        let dialog = s.update_dialog().unwrap();
        assert_eq!(dialog.phase, UpdatePhase::Installing);
        assert_eq!(dialog.focus, UpdateFocus::Cancel);
        assert_eq!(dialog.progress, UpdateProgressState::default());
        assert!(!dialog.cancel_requested);
    }

    #[test]
    fn cancel_disabled_after_replacement_and_outrun_is_reported() {
        let mut s = open_installing_state();
        assert!(s.request_update_cancel());
        assert!(s.apply_update_progress(UpdateProgressEvent {
            stage: "replacing".into(),
            downloaded: None,
            total: None,
        }));
        assert!(!s.update_cancel_allowed());
        assert!(!s.request_update_cancel());
        assert!(s.update_cancel_was_outrun());
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply {
                    status: "installed".into(),
                    message: "Обновление установлено".into(),
                    relaunch_started: true,
                }),
            },
            3,
        );
        assert!(matches!(
            s.update_dialog().unwrap().phase,
            UpdatePhase::Installed(_)
        ));
        assert!(s.take_update_relaunch_request());

        // Progress events are ignored once the dialog left Installing.
        assert!(!s.apply_update_progress(UpdateProgressEvent {
            stage: "downloading".into(),
            downloaded: Some(10),
            total: Some(100),
        }));

        // An unknown future stage disables cancellation conservatively.
        let mut s = open_installing_state();
        assert!(s.update_cancel_allowed());
        s.apply_update_progress(UpdateProgressEvent {
            stage: "some_new_stage".into(),
            downloaded: None,
            total: None,
        });
        assert!(!s.update_cancel_allowed());
        assert!(!s.request_update_cancel());
        assert_eq!(s.update_dialog().unwrap().focus, UpdateFocus::Cancel);
    }

    #[test]
    fn failed_cancel_rollback_is_error_not_clean_cancelled() {
        let mut s = open_installing_state();
        assert!(s.request_update_cancel());
        s.apply_update_progress(UpdateProgressEvent {
            stage: "replacing".into(),
            downloaded: None,
            total: None,
        });
        let epoch = s.generation;
        s.apply_response(
            epoch,
            Response::UpdateAction {
                kind: UpdateActionKind::Install,
                result: Ok(UpdateActionReply {
                    status: "error".into(),
                    message: "update failed: Update cancelled before installation; rollback failed: disk full; backup preserved".into(),
                    relaunch_started: false,
                }),
            },
            4,
        );
        let dialog = s.update_dialog().unwrap();
        match &dialog.phase {
            UpdatePhase::Error(message) => {
                assert!(message.contains("Ошибка установки и отката"));
                assert!(message.contains("rollback failed"));
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert_eq!(dialog.focus, UpdateFocus::Retry);
        assert!(!s.take_update_relaunch_request());
    }
}
