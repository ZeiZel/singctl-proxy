//! GPUI application shell: native window, menus, tray, polling worker bridge,
//! dialogs, keyboard bindings and the shared `AppCore` view.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    App, Bounds, ClipboardItem, Context, Entity, FocusHandle, Global, KeyBinding, KeyDownEvent,
    Menu, MenuItem, NoAction, Render, Subscription, Task, TitlebarOptions, UniformListScrollHandle,
    Window, WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowOptions, actions,
    div, prelude::*, px, size,
};
use gpui_platform::application;

use crate::backend::{
    BackendService, PreviewService, RealService, Request, Response, UnavailableService, WorkerPool,
};
use crate::input::{
    Backspace, Copy, Cut, Delete, End, Home, Left, Paste, Right, SelectAll, SelectLeft,
    SelectRight, ShowCharacterPalette, TextArea, TextInput,
};
use crate::model::*;
use crate::prefs::{self, LogLevelFilter, ThemePref, UiPrefs};
use crate::theme::{Theme, resolve_theme};
use crate::tray::{TrayCommand, TrayController};

actions!(
    singctl_app,
    [
        OpenWindowAction,
        QuitAppAction,
        QuitAllAction,
        StopServiceAction,
        CheckUpdatesAction,
        ModeOffAction,
        ModeProxyAction,
        ModeVpnAction,
        RefreshAction,
        OpenSettingsAction,
        FocusSearchAction,
        CloseWindowAction,
        GoOverviewAction,
        GoProxiesAction,
        GoSysProxyAction,
        GoConnectionsAction,
        GoAppsAction,
        GoKeysAction,
        GoLogsAction,
        GoSettingsAction,
        TabNextAction,
        TabPrevAction,
        EscapeAction,
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputKey {
    ScreenSearch,
    KeyLink,
    SubUrl,
    AppCommand,
    FirewallValue,
    RenameKey,
    SettingsSocksPort,
    SettingsClashAddr,
    SettingsUrlTest,
    SettingsInterval,
    SettingsTolerance,
}

impl InputKey {
    pub const ALL: [InputKey; 11] = [
        InputKey::ScreenSearch,
        InputKey::KeyLink,
        InputKey::SubUrl,
        InputKey::AppCommand,
        InputKey::FirewallValue,
        InputKey::RenameKey,
        InputKey::SettingsSocksPort,
        InputKey::SettingsClashAddr,
        InputKey::SettingsUrlTest,
        InputKey::SettingsInterval,
        InputKey::SettingsTolerance,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AreaKey {
    KeyConfig,
    SysProxyEditor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppsTab {
    Running,
    Processes,
    Saved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeysTab {
    Keys,
    Subscriptions,
}

#[derive(Clone, Debug)]
pub enum UiAction {
    Navigate(Screen),
    Mode(String),
    RestartConnection,
    StopService,
    RefreshScreen,
    ProxyAuto,
    ProxySelect(String),
    ProxyToggleAvailable,
    ProxySort(ProxySort),
    SysProxyModeDraft(String),
    SysProxyApplyMode,
    SysProxyValidate,
    SysProxyApplyRules,
    SysProxyCancel,
    SysProxyRefresh,
    SysProxyReclaimPort,
    ConnectionsRefresh,
    ConnectionCloseReq(String),
    FirewallAction(String),
    FirewallKind(String),
    FirewallAdd,
    FirewallRemoveReq(usize),
    AppsRefresh,
    AppsTab(AppsTab),
    AppRoute(String),
    AppUnroute(String),
    AppLaunch(String),
    AppSetEnabled(String, bool),
    AppRemoveReq(String, String),
    ProcRoute(i32),
    ProcUnroute(i32),
    ProcRestart(i32),
    ProcKillReq(i32, String),
    ProcLaunchCommand,
    KeysTab(KeysTab),
    KeyMode(AddKeyMode),
    SubmitAddKey,
    KeyToggleMask,
    KeyRenameReq(usize, String),
    KeyDeleteReq(usize),
    SubDeleteReq(String, String),
    SubsUpdate,
    LogsPauseToggle,
    LogsFollowToggle,
    LogLevel(LogLevelFilter),
    LogsRefresh,
    LogsCopy,
    LogsJumpNewest,
    Theme(ThemePref),
    OpacityDelta(i16),
    OpacityPreset(u8),
    ToggleMenuBar,
    ToggleConfirmVpn,
    AutostartMode(String),
    SettingsToggleClash,
    SettingsToggleSaveProfile,
    SettingsToggleVpnFailClosed,
    SettingsApply,
    SettingsRevert,
    UpdateCheckManual,
    UpdateInstall,
    UpdateCancel,
    UpdateLater,
    UpdateSkip,
    UpdateCopyUrl,
    UpdateOpenUrl,
    DialogAccept,
    DialogCancel,
    RenameSubmit,
    RenameCancel,
}

pub struct AppGlobal {
    pub core: Entity<AppCore>,
    pub tray_available: bool,
}

impl Global for AppGlobal {}

#[derive(Clone)]
enum FocusTarget {
    Focus(FocusHandle),
}

pub struct AppCore {
    pub state: UiState,
    pub preview: bool,
    preview_update_prompt: bool,
    pub config_dir: Option<std::path::PathBuf>,
    pub inputs: HashMap<InputKey, Entity<TextInput>>,
    pub areas: HashMap<AreaKey, Entity<TextArea>>,
    pub focus_root: FocusHandle,
    pub system_dark: bool,
    pub solid: bool,
    pub tray_error: Option<String>,
    pub apps_tab: AppsTab,
    pub keys_tab: KeysTab,
    pub logs_scroll: UniformListScrollHandle,
    pool: WorkerPool,
    tray: Option<TrayController>,
    _input_subs: Vec<Subscription>,
    _appearance_sub: Option<Subscription>,
    _visibility_sub: Option<Subscription>,
    timer_task: Option<Task<()>>,
    next_status_poll: Instant,
    next_connections_poll: Instant,
    next_apps_poll: Instant,
    next_logs_poll: Instant,
    next_sysproxy_poll: Instant,
    window_visible: bool,
    focus_before_dialog: Option<FocusHandle>,
    dialog_was_open: bool,
    last_menu_mode: Option<String>,
    last_tray_mode: Option<(bool, String)>,
    last_update_offer_token: Option<String>,
    quit_after_stop: bool,
    update_cancel_flag: Option<Arc<AtomicBool>>,
    pub keys_scroll: UniformListScrollHandle,
    pub proxies_scroll: UniformListScrollHandle,
    pub connections_scroll: UniformListScrollHandle,
    pub subscriptions_scroll: UniformListScrollHandle,
}

impl AppCore {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let preview = std::env::var("SINGCTL_UI_PREVIEW").ok().as_deref() == Some("1");
        let preview_launch = if preview {
            preview_launch_options(
                std::env::var("SINGCTL_PREVIEW_SCREEN").ok().as_deref(),
                std::env::var("SINGCTL_PREVIEW_THEME").ok().as_deref(),
                true,
            )
        } else {
            // Preview-only overrides must have no effect in normal mode; the
            // environment is not even consulted unless preview is active.
            PreviewLaunchOptions::default()
        };
        let env_solid = std::env::var("SINGCTL_UI_SOLID").ok().as_deref() == Some("1");
        // Preview must not execute even the macOS preference probe.
        let solid = preview || env_solid || !platform_translucency_allowed();

        let (service, config_dir, config_error): (
            Arc<dyn BackendService>,
            Option<_>,
            Option<String>,
        ) = if preview {
            (Arc::new(PreviewService), None, None)
        } else {
            match prefs::config_dir() {
                Ok(dir) => {
                    let svc = RealService::new(dir.clone());
                    (Arc::new(svc), Some(dir), None)
                }
                Err(err) => {
                    let svc = UnavailableService::new(err.clone());
                    (Arc::new(svc), None, Some(err))
                }
            }
        };
        let mut ui_prefs = if preview {
            UiPrefs {
                theme: preview_launch.theme,
                ..UiPrefs::default()
            }
        } else if let Some(dir) = &config_dir {
            prefs::load_prefs(dir)
        } else {
            UiPrefs::default()
        };
        ui_prefs.clamp();
        let mut state = UiState::new(ui_prefs);
        state.log_follow = state.prefs.log_follow;
        state.log_level = state.prefs.log_level;
        state.screen = preview_launch.screen;
        if let Some(err) = &config_error {
            state.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: err.clone(),
            });
            state.status_error = Some(err.clone());
            state.status_loaded = true;
        }

        let mut input_subs = Vec::new();
        let mut inputs = HashMap::new();
        for key in InputKey::ALL {
            let (placeholder, secure) = input_spec(key);
            let input = cx.new(|cx| TextInput::new(placeholder, "", secure, cx));
            let sub = cx.observe(&input, move |this: &mut AppCore, _, cx| {
                this.on_text_input_changed(key, cx);
                cx.notify();
            });
            input_subs.push(sub);
            inputs.insert(key, input);
        }
        let mut areas = HashMap::new();
        let key_config = cx.new(|cx| {
            TextArea::new(
                "Вставьте конфигурацию WireGuard ([Interface] / [Peer])…",
                "",
                true,
                cx,
            )
        });
        let sub = cx.observe(&key_config, |this: &mut AppCore, _, cx| {
            this.on_area_changed(AreaKey::KeyConfig, cx);
            cx.notify();
        });
        input_subs.push(sub);
        areas.insert(AreaKey::KeyConfig, key_config);
        let sysproxy_editor =
            cx.new(|cx| TextArea::new("INI, YAML или по одному домену на строку…", "", false, cx));
        let sub = cx.observe(&sysproxy_editor, |this: &mut AppCore, _, cx| {
            this.on_area_changed(AreaKey::SysProxyEditor, cx);
            cx.notify();
        });
        input_subs.push(sub);
        areas.insert(AreaKey::SysProxyEditor, sysproxy_editor);

        let now = Instant::now();
        Self {
            state,
            preview,
            preview_update_prompt: preview_launch.show_update,
            config_dir,
            inputs,
            areas,
            focus_root: cx.focus_handle(),
            system_dark: false,
            solid,
            tray_error: None,
            apps_tab: AppsTab::Running,
            keys_tab: KeysTab::Keys,
            logs_scroll: UniformListScrollHandle::new(),
            pool: WorkerPool::new(service),
            tray: None,
            _input_subs: input_subs,
            _appearance_sub: None,
            _visibility_sub: None,
            timer_task: None,
            next_status_poll: now,
            next_connections_poll: now,
            next_apps_poll: now,
            next_logs_poll: now,
            next_sysproxy_poll: now,
            window_visible: true,
            focus_before_dialog: None,
            dialog_was_open: false,
            last_menu_mode: None,
            last_tray_mode: None,
            last_update_offer_token: None,
            quit_after_stop: false,
            update_cancel_flag: None,
            keys_scroll: UniformListScrollHandle::new(),
            proxies_scroll: UniformListScrollHandle::new(),
            connections_scroll: UniformListScrollHandle::new(),
            subscriptions_scroll: UniformListScrollHandle::new(),
        }
    }

    pub fn startup(&mut self, cx: &mut Context<Self>) {
        self.apply_tray_visibility(cx);
        self.refresh_menus(cx);
        let initial_screen = self.state.screen;
        self.sync_inputs(cx);
        self.refresh_screen_now(initial_screen, cx);
        if self.preview {
            if self.preview_update_prompt {
                // Preview-only synthetic consent popup: served entirely by
                // PreviewService, never touching network/config/updater.
                self.send(Request::UpdateCheck { auto: false }, cx);
            }
        } else {
            let req = Request::UpdateCheck { auto: true };
            self.send(req, cx);
            let now_ms = now_ms();
            self.state.last_auto_check_ms = Some(now_ms);
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let focus_req = match this.update(cx, |core, cx| core.tick(cx)) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                if let Some(FocusTarget::Focus(handle)) = focus_req {
                    cx.update(|cx| {
                        if let Some(win) =
                            cx.active_window().or_else(|| cx.windows().first().copied())
                        {
                            let _ = win.update(cx, |_, window, cx| {
                                window.focus(&handle, cx);
                            });
                        }
                    });
                }
            }
        });
        self.timer_task = Some(task);
    }

    pub fn theme(&self, window: &Window) -> Theme {
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        resolve_theme(self.state.prefs.theme, dark, self.solid, &self.state.prefs)
    }

    // --- Inputs -------------------------------------------------------------

    pub fn input(&self, key: InputKey) -> &Entity<TextInput> {
        self.inputs.get(&key).expect("input exists")
    }

    pub fn area(&self, key: AreaKey) -> &Entity<TextArea> {
        self.areas.get(&key).expect("area exists")
    }

    fn on_text_input_changed(&mut self, key: InputKey, cx: &mut Context<Self>) {
        let value = self
            .inputs
            .get(&key)
            .map(|entity| entity.read(cx).value())
            .unwrap_or_default();
        match key {
            InputKey::ScreenSearch => {
                let screen = self.state.screen;
                match screen {
                    Screen::Proxies => self.state.proxy_search = value,
                    Screen::Connections => self.state.connection_search = value,
                    Screen::Apps => self.state.app_search = value,
                    Screen::Keys => self.state.keys_search = value,
                    Screen::Logs => self.state.log_search = value,
                    _ => {}
                }
            }
            InputKey::KeyLink => state_set(&mut self.state.key_link_draft, value),
            InputKey::SubUrl => state_set(&mut self.state.sub_url_draft, value),
            InputKey::AppCommand => state_set(&mut self.state.app_launch_command, value),
            InputKey::FirewallValue => state_set(&mut self.state.firewall_value, value),
            InputKey::RenameKey => {
                if let Some(Dialog::RenameKey { draft, .. }) = &mut self.state.dialog {
                    *draft = value;
                }
            }
            InputKey::SettingsSocksPort => {
                state_set(&mut self.state.settings_draft.socks_port, value);
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            InputKey::SettingsClashAddr => {
                state_set(&mut self.state.settings_draft.clash_addr, value);
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            InputKey::SettingsUrlTest => {
                state_set(&mut self.state.settings_draft.url_test_url, value);
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            InputKey::SettingsInterval => {
                state_set(&mut self.state.settings_draft.url_test_interval, value);
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            InputKey::SettingsTolerance => {
                state_set(&mut self.state.settings_draft.url_test_tolerance, value);
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
        }
    }

    fn on_area_changed(&mut self, key: AreaKey, cx: &mut Context<Self>) {
        let value = self
            .areas
            .get(&key)
            .map(|entity| entity.read(cx).value())
            .unwrap_or_default();
        match key {
            AreaKey::KeyConfig => state_set(&mut self.state.key_config_draft, value),
            AreaKey::SysProxyEditor => {
                state_set(&mut self.state.sysproxy_draft, value);
                self.state.sysproxy_draft_dirty =
                    self.state.sysproxy_draft != self.state.sysproxy_config;
                self.state.sysproxy_editor_message = None;
            }
        }
    }

    fn screen_query(&self) -> &str {
        match self.state.screen {
            Screen::Proxies => &self.state.proxy_search,
            Screen::Connections => &self.state.connection_search,
            Screen::Apps => &self.state.app_search,
            Screen::Keys => &self.state.keys_search,
            Screen::Logs => &self.state.log_search,
            _ => "",
        }
    }

    pub(crate) fn screen_has_search(&self) -> bool {
        matches!(
            self.state.screen,
            Screen::Proxies | Screen::Connections | Screen::Apps | Screen::Keys | Screen::Logs
        )
    }

    pub fn sync_inputs(&mut self, cx: &mut Context<Self>) {
        let screen_query = self.screen_query().to_string();
        let key_link = self.state.key_link_draft.clone();
        let sub_url = self.state.sub_url_draft.clone();
        let app_command = self.state.app_launch_command.clone();
        let firewall_value = self.state.firewall_value.clone();
        let rename_value = match &self.state.dialog {
            Some(Dialog::RenameKey { draft, .. }) => Some(draft.clone()),
            _ => None,
        };
        let settings = &self.state.settings_draft;
        let settings_values = [
            (InputKey::SettingsSocksPort, settings.socks_port.clone()),
            (InputKey::SettingsClashAddr, settings.clash_addr.clone()),
            (InputKey::SettingsUrlTest, settings.url_test_url.clone()),
            (
                InputKey::SettingsInterval,
                settings.url_test_interval.clone(),
            ),
            (
                InputKey::SettingsTolerance,
                settings.url_test_tolerance.clone(),
            ),
        ];
        let key_config = self.state.key_config_draft.clone();
        let sysproxy_draft = self.state.sysproxy_draft.clone();
        let desired = [
            (InputKey::ScreenSearch, screen_query),
            (InputKey::KeyLink, key_link),
            (InputKey::SubUrl, sub_url),
            (InputKey::AppCommand, app_command),
            (InputKey::FirewallValue, firewall_value),
        ];
        for (key, value) in desired {
            if let Some(input) = self.inputs.get(&key).cloned() {
                input.update(cx, |input, cx| input.set_value(value, cx));
            }
        }
        if let Some(value) = rename_value
            && let Some(input) = self.inputs.get(&InputKey::RenameKey).cloned()
        {
            input.update(cx, |input, cx| input.set_value(value, cx));
        }
        for (key, value) in settings_values {
            if let Some(input) = self.inputs.get(&key).cloned() {
                input.update(cx, |input, cx| input.set_value(value, cx));
            }
        }
        if let Some(area) = self.areas.get(&AreaKey::KeyConfig).cloned() {
            area.update(cx, |area, cx| area.set_value(key_config, cx));
        }
        if let Some(area) = self.areas.get(&AreaKey::SysProxyEditor).cloned() {
            area.update(cx, |area, cx| area.set_value(sysproxy_draft, cx));
        }
    }

    fn save_prefs(&mut self, cx: &mut Context<Self>) {
        if self.preview {
            return;
        }
        let Some(dir) = &self.config_dir else {
            return;
        };
        self.state.prefs.log_level = self.state.log_level;
        self.state.prefs.log_follow = self.state.log_follow;
        if let Err(err) = prefs::save_prefs(dir, &self.state.prefs) {
            self.state.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: err,
            });
        }
        cx.notify();
    }

    // --- Dispatch -----------------------------------------------------------

    fn send(&mut self, request: Request, cx: &mut Context<Self>) {
        if self.state.begin_request(&request).is_none() {
            return;
        }
        self.send_prepared(request, cx);
    }

    fn send_prepared(&mut self, request: Request, cx: &mut Context<Self>) {
        let epoch = self.state.generation;
        let key = request.pending_key();
        if !self.pool.dispatch(epoch, request) {
            self.state.pending.remove(key);
            self.state.pending_mode = None;
            self.state.notice = Some(Notice {
                kind: NoticeKind::Error,
                text: "Слишком много одновременных операций. Повторите позже.".into(),
            });
        }
        cx.notify();
    }

    fn refresh_screen_now(&mut self, screen: Screen, cx: &mut Context<Self>) {
        let req = match screen {
            Screen::Overview => Request::LoadOverview,
            Screen::Proxies => Request::LoadProxies,
            Screen::SysProxy => Request::LoadSysProxy,
            Screen::Connections => Request::LoadConnections,
            Screen::Apps => Request::LoadApps,
            Screen::Keys => Request::LoadKeys,
            Screen::Logs => Request::LoadLogs {
                console_since: self.state.logs_since_id(),
            },
            Screen::Settings => Request::LoadSettings,
        };
        self.send(req, cx);
    }

    fn dispatch_follow(&mut self, follow: FollowUp, cx: &mut Context<Self>) {
        let req = match follow {
            FollowUp::RefreshOverview => Request::LoadOverview,
            FollowUp::RefreshProxies => Request::LoadProxies,
            FollowUp::RefreshSysProxy => Request::LoadSysProxy,
            FollowUp::RefreshConnections => Request::LoadConnections,
            FollowUp::RefreshApps => Request::LoadApps,
            FollowUp::RefreshKeys => Request::LoadKeys,
            FollowUp::RefreshLogs => {
                if self.state.logs_paused {
                    return;
                }
                Request::LoadLogs {
                    console_since: self.state.logs_since_id(),
                }
            }
            FollowUp::RefreshSettings => Request::LoadSettings,
        };
        self.send(req, cx);
    }

    // --- Dialog focus -------------------------------------------------------

    fn capture_focus_before_dialog(&mut self, window: &Window, cx: &App) {
        if self.state.dialog.is_none() && self.focus_before_dialog.is_none() {
            self.focus_before_dialog = window.focused(cx).or_else(|| Some(self.focus_root.clone()));
        }
    }

    fn focus_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.dialog.clone() {
            Some(Dialog::RenameKey { .. }) => {
                if let Some(input) = self.inputs.get(&InputKey::RenameKey).cloned() {
                    let handle = input.read(cx).handle();
                    window.focus(&handle, cx);
                }
            }
            Some(Dialog::Update(_)) | Some(Dialog::Confirm(_)) => {
                window.focus(&self.focus_root, cx);
            }
            None => {}
        }
    }

    fn restore_dialog_focus_if_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.dialog.is_none() {
            let target = self
                .focus_before_dialog
                .take()
                .unwrap_or_else(|| self.focus_root.clone());
            window.focus(&target, cx);
        }
    }

    fn dialog_tab(&mut self, backwards: bool) {
        match &self.state.dialog {
            Some(Dialog::Update(_)) => self.state.update_dialog_tab(backwards),
            Some(Dialog::Confirm(_)) => self.state.confirm_dialog_tab(),
            Some(Dialog::RenameKey { .. }) => {}
            None => {}
        }
    }

    // --- Actions ------------------------------------------------------------

    pub fn perform(&mut self, action: UiAction, window: &mut Window, cx: &mut Context<Self>) {
        let had_dialog = self.state.dialog.is_some();
        let preserve_invoker_for_async_check = matches!(action, UiAction::UpdateCheckManual);
        if !had_dialog {
            self.capture_focus_before_dialog(window, cx);
        }
        match action {
            UiAction::Navigate(screen) => {
                if self.state.dialog.is_some() {
                    return;
                }
                self.state.set_screen(screen);
                self.sync_inputs(cx);
                self.refresh_screen_now(screen, cx);
            }
            UiAction::Mode(mode) => {
                if let Some(req) = self.state.request_mode(&mode) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::RestartConnection => {
                if let Some(req) = self.state.restart_connection_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::StopService => {
                self.state.request_stop_service();
            }
            UiAction::RefreshScreen => {
                let screen = self.state.screen;
                self.refresh_screen_now(screen, cx);
            }
            UiAction::ProxyAuto => {
                if let Some(req) = self.state.auto_select_proxy_request() {
                    self.send(req, cx);
                }
            }
            UiAction::ProxySelect(tag) => {
                if let Some(req) = self.state.select_proxy(&tag) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::ProxyToggleAvailable => {
                self.state.proxy_available_only = !self.state.proxy_available_only;
            }
            UiAction::ProxySort(sort) => {
                self.state.proxy_sort = sort;
            }
            UiAction::SysProxyModeDraft(mode) => {
                self.state.sysproxy_mode_draft = mode;
            }
            UiAction::SysProxyApplyMode => {
                if let Some(req) = self.state.apply_sysproxy_mode_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::SysProxyValidate => {
                let _ = self.state.validate_sysproxy_draft();
            }
            UiAction::SysProxyApplyRules => {
                if let Some(req) = self.state.apply_sysproxy_draft_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::SysProxyCancel => {
                self.state.cancel_sysproxy_draft();
                self.sync_inputs(cx);
            }
            UiAction::SysProxyRefresh => {
                self.send(Request::LoadSysProxy, cx);
            }
            UiAction::SysProxyReclaimPort => {
                self.send(Request::SysProxyReclaimPort, cx);
            }
            UiAction::ConnectionsRefresh => {
                self.send(Request::LoadConnections, cx);
            }
            UiAction::ConnectionCloseReq(id) => {
                self.state.request_close_connection(&id);
            }
            UiAction::FirewallAction(action) => {
                self.state.firewall_action = action;
            }
            UiAction::FirewallKind(kind) => {
                self.state.firewall_kind = kind;
            }
            UiAction::FirewallAdd => {
                if let Some(req) = self.state.add_firewall_request() {
                    self.send_prepared(req, cx);
                    self.sync_inputs(cx);
                }
            }
            UiAction::FirewallRemoveReq(index) => {
                if let Some(rule) = self.state.firewall_rules.get(index).cloned() {
                    self.state.request_remove_firewall(&rule);
                }
            }
            UiAction::AppsRefresh => {
                self.send(Request::LoadApps, cx);
            }
            UiAction::AppsTab(tab) => {
                self.apps_tab = tab;
            }
            UiAction::AppRoute(bundle) => {
                if let Some(req) = self.state.route_app_request(&bundle) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::AppUnroute(bundle) => {
                if let Some(req) = self.state.unroute_app_request(&bundle) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::AppLaunch(bundle) => {
                if let Some(req) = self.state.launch_app_request(&bundle) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::AppSetEnabled(bundle, enabled) => {
                if let Some(req) = self.state.set_app_enabled_request(&bundle, enabled) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::AppRemoveReq(bundle, name) => {
                self.state.request_remove_app(&bundle, &name);
            }
            UiAction::ProcRoute(pid) => {
                if let Some(req) = self.state.proc_route_request(pid) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::ProcUnroute(pid) => {
                if let Some(req) = self.state.proc_unroute_request(pid) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::ProcRestart(pid) => {
                if let Some(req) = self.state.proc_restart_request(pid) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::ProcKillReq(pid, name) => {
                self.state.request_kill_process(pid, &name);
            }
            UiAction::ProcLaunchCommand => {
                if let Some(req) = self.state.launch_command_request() {
                    self.send_prepared(req, cx);
                    self.sync_inputs(cx);
                }
            }
            UiAction::KeysTab(tab) => {
                self.keys_tab = tab;
            }
            UiAction::KeyMode(mode) => {
                self.state.add_key_mode = mode;
            }
            UiAction::SubmitAddKey => {
                if let Some(req) = self.state.submit_add_key_request() {
                    self.send_prepared(req, cx);
                    self.sync_inputs(cx);
                }
            }
            UiAction::KeyToggleMask => {
                self.state.keys_masked = !self.state.keys_masked;
            }
            UiAction::KeyRenameReq(index, name) => {
                self.state.request_rename_key(index, &name);
                self.sync_inputs(cx);
            }
            UiAction::KeyDeleteReq(index) => {
                self.state.request_delete_key(index);
            }
            UiAction::SubDeleteReq(url, label) => {
                self.state.request_delete_subscription(&url, &label);
            }
            UiAction::SubsUpdate => {
                if let Some(req) = self.state.update_subscriptions_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::LogsPauseToggle => {
                let paused = !self.state.logs_paused;
                self.state.set_logs_paused(paused);
                if !paused {
                    self.send(
                        Request::LoadLogs {
                            console_since: self.state.logs_since_id(),
                        },
                        cx,
                    );
                }
            }
            UiAction::LogsFollowToggle => {
                let follow = !self.state.log_follow;
                self.state.set_log_follow(follow);
                self.state.prefs.log_follow = follow;
                self.save_prefs(cx);
            }
            UiAction::LogLevel(level) => {
                self.state.set_log_level(level);
                self.save_prefs(cx);
            }
            UiAction::LogsRefresh => {
                self.send(
                    Request::LoadLogs {
                        console_since: self.state.logs_since_id(),
                    },
                    cx,
                );
            }
            UiAction::LogsCopy => {
                let text = self.state.filtered_log_text();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.state.notice = Some(Notice {
                    kind: NoticeKind::Info,
                    text: "Отфильтрованный журнал скопирован без секретов".into(),
                });
            }
            UiAction::LogsJumpNewest => {
                self.state.set_log_follow(true);
                self.state.prefs.log_follow = true;
                self.save_prefs(cx);
                let count = self.state.filtered_logs().len();
                if count > 0 {
                    self.logs_scroll
                        .scroll_to_item(count - 1, gpui::ScrollStrategy::Bottom);
                }
            }
            UiAction::Theme(pref) => {
                self.state.prefs.theme = pref;
                self.save_prefs(cx);
            }
            UiAction::OpacityDelta(delta) => {
                let next = (self.state.prefs.opacity as i16 + delta).clamp(80, 100) as u8;
                self.state.prefs.opacity = next;
                self.update_window_background(window, cx);
                self.save_prefs(cx);
            }
            UiAction::OpacityPreset(value) => {
                self.state.prefs.opacity = value.clamp(80, 100);
                self.update_window_background(window, cx);
                self.save_prefs(cx);
            }
            UiAction::ToggleMenuBar => {
                self.state.prefs.show_menu_bar = !self.state.prefs.show_menu_bar;
                self.save_prefs(cx);
                self.apply_tray_visibility(cx);
            }
            UiAction::ToggleConfirmVpn => {
                self.state.prefs.confirm_before_vpn = !self.state.prefs.confirm_before_vpn;
                self.save_prefs(cx);
            }
            UiAction::AutostartMode(mode) => {
                self.state.settings_draft.autostart_mode = mode;
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            UiAction::SettingsToggleClash => {
                self.state.settings_draft.clash_enabled = !self.state.settings_draft.clash_enabled;
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            UiAction::SettingsToggleSaveProfile => {
                self.state.settings_draft.save_profile = !self.state.settings_draft.save_profile;
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            UiAction::SettingsToggleVpnFailClosed => {
                let current = self.state.settings_draft.vpn_fail_closed.unwrap_or(false);
                self.state.settings_draft.vpn_fail_closed = Some(!current);
                self.state.settings_dirty = self.state.is_settings_dirty();
            }
            UiAction::SettingsApply => {
                if let Some(req) = self.state.save_settings_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::SettingsRevert => {
                self.state.revert_settings();
                self.sync_inputs(cx);
            }
            UiAction::UpdateCheckManual => {
                if let Some(req) = self.state.manual_update_check_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::UpdateInstall => {
                if let Some(req) = self.state.update_dialog_install_request() {
                    self.send_model_request(req, cx);
                }
            }
            UiAction::UpdateCancel => {
                self.request_update_cancel(cx);
            }
            UiAction::UpdateLater => {
                let req = self.state.update_dialog_defer_request();
                if let Some(req) = req {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::UpdateSkip => {
                let req = self.state.update_dialog_skip_request();
                if let Some(req) = req {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::UpdateCopyUrl => {
                if let Some(url) = self
                    .state
                    .update_dialog()
                    .map(|d| d.offer.url.clone())
                    .or_else(|| self.state.update_last_check.as_ref().map(|c| c.url.clone()))
                    && !url.is_empty()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(url));
                    self.state.notice = Some(Notice {
                        kind: NoticeKind::Info,
                        text: "Ссылка на релиз скопирована".into(),
                    });
                }
            }
            UiAction::UpdateOpenUrl => {
                let url = self
                    .state
                    .update_dialog()
                    .map(|d| d.offer.url.clone())
                    .or_else(|| self.state.update_last_check.as_ref().map(|c| c.url.clone()));
                if let Some(url) = url {
                    self.send(Request::OpenReleaseUrl(url), cx);
                }
            }
            UiAction::DialogAccept => {
                if let Some(req) = self.state.confirm_dialog_activate(true) {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::DialogCancel => {
                self.state.confirm_dialog_activate(false);
            }
            UiAction::RenameSubmit => {
                if let Some(req) = self.state.submit_rename_key() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::RenameCancel => {
                self.state.close_dialog();
            }
        }

        let opened = !had_dialog && self.state.dialog.is_some();
        if opened {
            self.focus_dialog(window, cx);
        } else if had_dialog && self.state.dialog.is_none() {
            self.restore_dialog_focus_if_closed(window, cx);
        } else if !had_dialog && self.state.dialog.is_none() && !preserve_invoker_for_async_check {
            self.focus_before_dialog = None;
        }
        if matches!(
            self.state.update_dialog().map(|d| &d.phase),
            Some(UpdatePhase::Installing)
        ) {
            // Keep keyboard focus on the modal root so Enter/Esc target the
            // contextual Cancel control even after the previous button unmounts.
            window.focus(&self.focus_root, cx);
        }
        self.dialog_was_open = self.state.dialog.is_some();
        cx.notify();
    }

    pub fn perform_global(&mut self, action: UiAction, cx: &mut Context<Self>) {
        // Global menus/tray have no window handle. Window-less operations are
        // dispatched here; focus changes are handled by the timer/dialog code.
        match action {
            UiAction::Navigate(screen) => {
                if self.state.dialog.is_none() {
                    self.state.set_screen(screen);
                    self.sync_inputs(cx);
                    self.refresh_screen_now(screen, cx);
                    cx.notify();
                }
            }
            UiAction::Mode(mode) => {
                if let Some(req) = self.state.request_mode(&mode) {
                    self.send_prepared(req, cx);
                }
                cx.notify();
            }
            UiAction::RefreshScreen => {
                let screen = self.state.screen;
                self.refresh_screen_now(screen, cx);
            }
            UiAction::StopService => {
                self.state.request_stop_service();
                cx.notify();
            }
            UiAction::UpdateCheckManual => {
                if let Some(req) = self.state.manual_update_check_request() {
                    self.send_prepared(req, cx);
                }
            }
            UiAction::DialogCancel => {
                let req = self.state.dismiss_dialog_with_escape();
                if let Some(req) = req {
                    self.send_prepared(req, cx);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    fn on_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.dialog.is_none() || event.is_held {
            return;
        }
        if event.keystroke.key == "enter" {
            self.activate_dialog_focused(window, cx);
        }
    }

    fn activate_dialog_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.dialog.clone() {
            Some(Dialog::Update(dialog)) => match dialog.phase {
                UpdatePhase::Installing => {
                    if matches!(dialog.focus, UpdateFocus::Cancel) {
                        let _ = self.request_update_cancel(cx);
                    }
                }
                UpdatePhase::Installed(_) | UpdatePhase::InstalledNotRestarted(_) => {
                    self.state.close_dialog();
                }
                _ => {
                    if let Some(req) = self.state.update_dialog_activate_focus() {
                        self.send_model_request(req, cx);
                    }
                }
            },
            Some(Dialog::Confirm(_)) => {
                if let Some(req) = self.state.confirm_dialog_focused_accept() {
                    self.send_prepared(req, cx);
                }
            }
            Some(Dialog::RenameKey { .. }) => {
                if let Some(req) = self.state.submit_rename_key() {
                    self.send_prepared(req, cx);
                }
            }
            None => {}
        }
        self.restore_dialog_focus_if_closed(window, cx);
        self.dialog_was_open = self.state.dialog.is_some();
        cx.notify();
    }

    fn on_tab_next(&mut self, _: &TabNextAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.dialog.is_some() {
            self.dialog_tab(false);
            cx.notify();
        } else {
            window.focus_next(cx);
        }
    }

    fn on_tab_prev(&mut self, _: &TabPrevAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.dialog.is_some() {
            self.dialog_tab(true);
            cx.notify();
        } else {
            window.focus_prev(cx);
        }
    }

    fn on_escape(&mut self, _: &EscapeAction, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            self.state.update_dialog().map(|d| &d.phase),
            Some(UpdatePhase::Installing)
        ) {
            let _ = self.request_update_cancel(cx);
            return;
        }
        if self.state.dialog.is_some() {
            let req = self.state.dismiss_dialog_with_escape();
            if let Some(req) = req {
                self.send_prepared(req, cx);
            }
            self.restore_dialog_focus_if_closed(window, cx);
            self.dialog_was_open = self.state.dialog.is_some();
            cx.notify();
        }
    }

    fn update_window_background(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        use gpui::WindowBackgroundAppearance::{Opaque, Transparent};
        window.set_background_appearance(if self.solid { Opaque } else { Transparent });
    }

    // --- Tray and polling ---------------------------------------------------

    fn apply_tray_visibility(&mut self, cx: &mut Context<Self>) {
        if self.preview {
            self.tray = None;
            let available = false;
            cx.update_global::<AppGlobal, _>(|global, _| {
                global.tray_available = available;
            });
            self.last_tray_mode = None;
            return;
        }
        if self.state.prefs.show_menu_bar {
            if self.tray.is_none() {
                match TrayController::new() {
                    Ok(tray) => {
                        self.tray = Some(tray);
                        self.tray_error = None;
                    }
                    Err(err) => {
                        self.tray = None;
                        self.tray_error = Some(err.clone());
                        self.state.notice = Some(Notice {
                            kind: NoticeKind::Info,
                            text: format!(
                                "{err}. Закрытие окна завершит приложение; служба продолжит работу."
                            ),
                        });
                    }
                }
            }
        } else {
            self.tray = None;
        }
        let available = self.tray.is_some();
        cx.update_global::<AppGlobal, _>(|global, _| {
            global.tray_available = available;
        });
        self.last_tray_mode = None;
    }

    fn handle_tray_commands(&mut self, cx: &mut Context<Self>) {
        let commands = if self.tray.is_some() {
            TrayController::poll_commands()
        } else {
            Vec::new()
        };
        for command in commands {
            if self.update_install_in_progress() {
                if cx.windows().is_empty() {
                    cx.defer(ensure_main_window);
                }
                continue;
            }
            match command {
                TrayCommand::OpenWindow => {
                    if cx.windows().is_empty() {
                        cx.defer(ensure_main_window);
                    } else if let Some(win) =
                        cx.active_window().or_else(|| cx.windows().first().copied())
                    {
                        let _ = cx.update_window(win, |_, window, _| window.activate_window());
                    }
                }
                TrayCommand::SetMode(mode) => {
                    if let Some(req) = self.state.request_mode(&mode) {
                        self.send_prepared(req, cx);
                    }
                    if self.state.dialog.is_some() && cx.windows().is_empty() {
                        cx.defer(ensure_main_window);
                    }
                }
                TrayCommand::StopService => {
                    self.state.request_stop_service();
                    if cx.windows().is_empty() {
                        cx.defer(ensure_main_window);
                    }
                }
                TrayCommand::CheckUpdate => {
                    if let Some(req) = self.state.manual_update_check_request() {
                        self.send_prepared(req, cx);
                    }
                    self.state.set_screen(Screen::Settings);
                    self.sync_inputs(cx);
                    if cx.windows().is_empty() {
                        cx.defer(ensure_main_window);
                    }
                }
                TrayCommand::QuitAll => {
                    self.quit_after_stop = true;
                    self.send(Request::StopService, cx);
                }
            }
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) -> Option<FocusTarget> {
        let now_ms = now_ms();
        // Progress callbacks only push bounded events into a small queue; the
        // GPUI thread drains them without waiting on the updater worker.
        for event in self.pool.drain_update_progress() {
            self.state.apply_update_progress(event);
        }
        let responses = self.pool.drain();
        let mut follow_ups = Vec::new();
        let mut logs_updated = false;
        let mut saw_update_check_response = false;
        for (epoch, response) in responses {
            let was_dialog = self.state.dialog.is_some();
            if matches!(response, Response::UpdateCheck { .. }) {
                saw_update_check_response = true;
            }
            let follow = self.state.apply_response(epoch, response, now_ms);
            if matches!(self.state.screen, Screen::Logs) && self.state.log_follow {
                logs_updated = true;
            }
            let _ = was_dialog;
            follow_ups.extend(follow);
        }
        if logs_updated {
            let count = self.state.filtered_logs().len();
            if count > 0 {
                self.logs_scroll
                    .scroll_to_item(count - 1, gpui::ScrollStrategy::Bottom);
            }
        }
        for follow in follow_ups {
            self.dispatch_follow(follow, cx);
        }
        for event in self.pool.drain_update_progress() {
            self.state.apply_update_progress(event);
        }
        if self.state.promote_queued_update_dialog() {
            // New consent dialog replaced no modal (dialog was None); tick's
            // transition check below moves focus to the dialog root.
        }
        if saw_update_check_response && self.state.dialog.is_none() {
            // Manual check returned current/error without opening a prompt;
            // do not let its invoker focus leak into a later auto popup.
            self.focus_before_dialog = None;
        }
        self.sync_inputs(cx);
        self.handle_tray_commands(cx);

        // Only an explicit, confirmed install whose replacement executable
        // was verified and whose new GUI spawned successfully requests quit.
        // Preview never quits via update; failures and postponements leave
        // update_relaunch_requested false.
        let relaunch_requested = self.state.take_update_relaunch_request();
        if should_quit_after_installed_update(self.preview, relaunch_requested) {
            cx.quit();
            return None;
        }

        if self.quit_after_stop
            && !self.state.is_pending("stop-service")
            && (self.state.status_error.is_some()
                || !self.state.daemon_connected
                || self.state.notice.is_some())
        {
            cx.quit();
            return None;
        }

        let now = Instant::now();
        let effective = self.state.effective_mode().to_string();
        let cadence = polling_cadence(
            self.window_visible,
            self.state.daemon_connected,
            &effective,
            self.state.screen == Screen::Logs,
            self.state.logs_paused,
        );

        if now >= self.next_status_poll
            && let Some(ms) = cadence.status_ms
        {
            self.send(Request::LoadOverview, cx);
            self.next_status_poll = now + Duration::from_millis(ms);
        }
        if self.window_visible {
            match self.state.screen {
                Screen::Connections => {
                    if let Some(ms) = cadence.connections_ms
                        && now >= self.next_connections_poll
                    {
                        self.send(Request::LoadConnections, cx);
                        self.next_connections_poll = now + Duration::from_millis(ms);
                    }
                }
                Screen::Apps => {
                    if now >= self.next_apps_poll {
                        self.send(Request::LoadApps, cx);
                        self.next_apps_poll = now + Duration::from_millis(5000);
                    }
                }
                Screen::Logs => {
                    if let Some(ms) = cadence.logs_ms
                        && now >= self.next_logs_poll
                    {
                        self.send(
                            Request::LoadLogs {
                                console_since: self.state.logs_since_id(),
                            },
                            cx,
                        );
                        self.next_logs_poll = now + Duration::from_millis(ms);
                    }
                }
                Screen::SysProxy if now >= self.next_sysproxy_poll => {
                    self.send(Request::LoadSysProxy, cx);
                    self.next_sysproxy_poll = now + Duration::from_secs(10);
                }
                _ => {}
            }
        }

        if !self.preview
            && let Some(req) = self.state.maybe_auto_update_check(now_ms)
        {
            self.send_prepared(req, cx);
        }

        // Keep native menus and tray status in sync with confirmed state.
        let mode_key = Some(format!("{}:{}", self.state.daemon_connected, effective));
        if self.last_menu_mode != mode_key {
            self.refresh_menus(cx);
            self.last_menu_mode = mode_key.clone();
        }
        let tray_key = (self.state.daemon_connected, effective.clone());
        if self.last_tray_mode.as_ref() != Some(&tray_key) {
            if let Some(tray) = &self.tray {
                tray.update_state(tray_key.0, &tray_key.1);
            }
            self.last_tray_mode = Some(tray_key);
        }

        let dialog_now = self.state.dialog.is_some();
        let mut focus_req = None;
        if dialog_now != self.dialog_was_open {
            self.dialog_was_open = dialog_now;
            if dialog_now {
                focus_req = Some(FocusTarget::Focus(self.focus_root.clone()));
            } else {
                let handle = self
                    .focus_before_dialog
                    .take()
                    .unwrap_or_else(|| self.focus_root.clone());
                focus_req = Some(FocusTarget::Focus(handle));
            }
        }
        let offer_token = self
            .state
            .update_dialog()
            .map(|dialog| dialog.offer.token.clone());
        if offer_token != self.last_update_offer_token {
            self.last_update_offer_token = offer_token;
            if self.state.update_dialog().is_some() {
                // A changed offer requires a fresh confirmation; move focus
                // from any removed button back to the dialog root.
                focus_req = Some(FocusTarget::Focus(self.focus_root.clone()));
            }
        }
        cx.notify();
        focus_req
    }

    fn update_install_in_progress(&self) -> bool {
        matches!(
            self.state.update_dialog().map(|d| &d.phase),
            Some(UpdatePhase::Installing)
        )
    }

    fn send_model_request(&mut self, request: Request, cx: &mut Context<Self>) {
        if let Request::UpdateInstall(token) = &request {
            let flag = Arc::new(AtomicBool::new(false));
            self.pool.register_update_cancel(token, flag.clone());
            self.update_cancel_flag = Some(flag);
        }
        self.send_prepared(request, cx);
    }

    fn request_update_cancel(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.state.request_update_cancel() {
            return false;
        }
        if let Some(flag) = &self.update_cancel_flag {
            flag.store(true, Ordering::Relaxed);
        }
        cx.notify();
        true
    }

    fn refresh_menus(&self, cx: &mut Context<Self>) {
        cx.set_menus(build_menus(&self.state));
    }

    fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.window_visible = visible;
        if visible {
            self.next_status_poll = Instant::now();
            self.next_sysproxy_poll = Instant::now();
            self.next_connections_poll = Instant::now();
            self.next_apps_poll = Instant::now();
            self.next_logs_poll = Instant::now();
        }
        cx.notify();
    }
}

fn state_set(slot: &mut String, value: String) {
    if *slot != value {
        *slot = value;
    }
}

fn input_spec(key: InputKey) -> (&'static str, bool) {
    match key {
        InputKey::ScreenSearch => (GLOBAL_SEARCH_PLACEHOLDER, false),
        InputKey::KeyLink => ("Вставьте ссылку ключа (скрыта)…", true),
        InputKey::SubUrl => ("URL подписки (скрыт)…", true),
        InputKey::AppCommand => (
            "Команда и аргументы, например /usr/bin/curl -v https://example.test",
            false,
        ),
        InputKey::FirewallValue => ("example.com, 10.0.0.0/8 или имя процесса", false),
        InputKey::RenameKey => ("Новое название ключа", false),
        InputKey::SettingsSocksPort => ("1080", false),
        InputKey::SettingsClashAddr => ("127.0.0.1:9090", false),
        InputKey::SettingsUrlTest => ("http://www.gstatic.com/generate_204", false),
        InputKey::SettingsInterval => ("3m", false),
        InputKey::SettingsTolerance => ("50", false),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn window_is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

fn platform_translucency_allowed() -> bool {
    if std::env::var("SINGCTL_UI_SOLID").ok().as_deref() == Some("1") {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        // macOS accessibility preference "Reduce transparency".
        std::process::Command::new("defaults")
            .args(["read", "com.apple.universalaccess", "reduceTransparency"])
            .output()
            .ok()
            .map(|o| {
                if o.status.success() {
                    String::from_utf8_lossy(&o.stdout).trim() != "1"
                } else {
                    true
                }
            })
            .unwrap_or(true)
    }
    #[cfg(target_os = "linux")]
    {
        // Wayland always provides a compositor; X11 falls back to solid unless
        // the user explicitly opts into translucency.
        std::env::var_os("WAYLAND_DISPLAY").is_some()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

fn build_menus(state: &UiState) -> Vec<Menu> {
    let mode = state.effective_mode();
    let connected = state.daemon_connected;
    let app = Menu::new("Singctl").items([
        MenuItem::action("Показать окно", OpenWindowAction),
        MenuItem::action("Настройки…", OpenSettingsAction),
        MenuItem::separator(),
        MenuItem::action("Завершить приложение", QuitAppAction),
    ]);
    let status_text = format!(
        "Состояние: {}",
        if state.daemon_connected {
            state.protection_title()
        } else {
            "служба недоступна"
        }
    );
    let control = Menu::new("Управление").items([
        MenuItem::action(status_text, NoAction).disabled(true),
        MenuItem::separator(),
        MenuItem::action("Открыть Singctl", OpenWindowAction),
        MenuItem::separator(),
        MenuItem::action("Режим: выкл", ModeOffAction).checked(connected && mode == "off"),
        MenuItem::action("Включить прокси", ModeProxyAction).checked(connected && mode == "proxy"),
        MenuItem::action("Включить VPN", ModeVpnAction).checked(connected && mode == "vpn"),
        MenuItem::separator(),
        MenuItem::action("Остановить службу…", StopServiceAction).disabled(!connected),
        MenuItem::action("Проверить обновление", CheckUpdatesAction),
        MenuItem::separator(),
        MenuItem::action("Завершить Singctl (остановить службу)", QuitAllAction),
    ]);
    let view = Menu::new("Вид").items([
        MenuItem::action("Обзор", GoOverviewAction),
        MenuItem::action("Прокси", GoProxiesAction),
        MenuItem::action("Системный прокси", GoSysProxyAction),
        MenuItem::action("Соединения", GoConnectionsAction),
        MenuItem::action("Приложения", GoAppsAction),
        MenuItem::action("Ключи", GoKeysAction),
        MenuItem::action("Журнал", GoLogsAction),
        MenuItem::action("Настройки", GoSettingsAction),
        MenuItem::separator(),
        MenuItem::action("Найти в разделе", FocusSearchAction),
        MenuItem::action("Обновить", RefreshAction),
    ]);
    let window = Menu::new("Окно").items([
        MenuItem::action("Показать окно", OpenWindowAction),
        MenuItem::action("Закрыть окно", CloseWindowAction),
    ]);
    vec![app, control, view, window]
}

pub fn open_main_window(cx: &mut App, core: Entity<AppCore>) {
    let solid = core.read(cx).solid;
    let bounds = Bounds::centered(None, size(px(1080.), px(720.)), cx);
    let core_for_build = core.clone();
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(760.), px(600.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Singctl".into()),
                ..Default::default()
            }),
            window_background: if solid {
                WindowBackgroundAppearance::Opaque
            } else {
                WindowBackgroundAppearance::Transparent
            },
            app_id: Some("singctl".into()),
            ..Default::default()
        },
        move |window, cx| {
            let core = core_for_build;
            let focus_root = core.read(cx).focus_root.clone();
            window.set_background_appearance(if solid {
                WindowBackgroundAppearance::Opaque
            } else {
                WindowBackgroundAppearance::Transparent
            });
            let appearance_core = core.clone();
            let appearance_sub = window.observe_window_appearance(move |window, cx| {
                let dark = window_is_dark(window.appearance());
                appearance_core.update(cx, |core, cx| {
                    core.system_dark = dark;
                    cx.notify();
                });
            });
            let visibility_core = core.clone();
            let visibility_sub =
                window.observe_window_visibility(move |visibility, _window, cx| {
                    let visible = visibility.is_visible();
                    visibility_core.update(cx, |core, cx| core.set_window_visible(visible, cx));
                });
            let close_core = core.clone();
            window.on_window_should_close(cx, move |_window, cx| {
                if close_core.read(cx).update_install_in_progress() {
                    // Keep the old GUI alive until install + spawn finish.
                    return false;
                }
                close_core.update(cx, |core, cx| core.set_window_visible(false, cx));
                true
            });
            let dark = window_is_dark(window.appearance());
            core.update(cx, |core, cx| {
                core.system_dark = dark;
                core._appearance_sub = Some(appearance_sub);
                core._visibility_sub = Some(visibility_sub);
                core.set_window_visible(true, cx);
            });
            window.focus(&focus_root, cx);
            core
        },
    );
    let failure_core = core.clone();
    let launch_task = cx.spawn(async move |cx| {
        if let Err(err) = opened.await {
            let text = format!(
                "Не удалось открыть окно Singctl: {}",
                bounded_launch_error(&err.to_string(), 400)
            );
            let for_ui = text.clone();
            cx.update(|cx| {
                failure_core.update(cx, |core, cx| {
                    core.state.notice = Some(Notice {
                        kind: NoticeKind::Error,
                        text: for_ui.clone(),
                    });
                    core.state.status_error = Some(for_ui.clone());
                    core.window_visible = false;
                    cx.notify();
                });
            });
            eprintln!("singctl gui: {text}");
        }
    });
    launch_task.detach();
    cx.activate(true);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviewLaunchOptions {
    pub screen: Screen,
    pub theme: ThemePref,
    pub show_update: bool,
}

impl Default for PreviewLaunchOptions {
    fn default() -> Self {
        Self {
            screen: Screen::Overview,
            theme: ThemePref::System,
            show_update: false,
        }
    }
}

/// Parses preview-only launch overrides. When `preview` is false every
/// override is ignored and defaults are returned.
pub(crate) fn preview_launch_options(
    screen_env: Option<&str>,
    theme_env: Option<&str>,
    preview: bool,
) -> PreviewLaunchOptions {
    if !preview {
        return PreviewLaunchOptions::default();
    }
    let screen_raw = screen_env.unwrap_or("").trim().to_ascii_lowercase();
    let theme = match theme_env.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "dark" => ThemePref::Dark,
        "light" => ThemePref::Light,
        _ => ThemePref::System,
    };
    let (screen, show_update) = match screen_raw.as_str() {
        "dashboard" | "overview" => (Screen::Overview, false),
        "proxies" | "proxy" => (Screen::Proxies, false),
        "sysproxy" | "system-proxy" | "system_proxy" | "sys-proxy" => (Screen::SysProxy, false),
        "connections" | "connection" => (Screen::Connections, false),
        "apps" | "applications" => (Screen::Apps, false),
        "keys" | "subscriptions" => (Screen::Keys, false),
        "logs" | "log" => (Screen::Logs, false),
        "settings" | "setting" => (Screen::Settings, false),
        "update" | "updates" => (Screen::Settings, true),
        _ => (Screen::Overview, false),
    };
    PreviewLaunchOptions {
        screen,
        theme,
        show_update,
    }
}

/// Bounds a diagnostic for stderr/UI: control characters and whitespace runs
/// collapse to one space and the message is capped by characters.
pub(crate) fn bounded_launch_error(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in input.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    let trimmed = out.trim();
    if max_chars == 0 {
        return String::new();
    }
    if trimmed.chars().count() > max_chars {
        let mut shortened: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        shortened.push('…');
        shortened
    } else {
        trimmed.to_string()
    }
}

fn core_entity(cx: &App) -> Option<Entity<AppCore>> {
    cx.try_global::<AppGlobal>().map(|g| g.core.clone())
}

fn with_core(cx: &mut App, f: impl FnOnce(&mut AppCore, &mut Context<AppCore>)) {
    if let Some(core) = core_entity(cx) {
        core.update(cx, |core, cx| f(core, cx));
    }
}

pub fn ensure_main_window(cx: &mut App) {
    if cx.windows().is_empty() {
        if let Some(core) = core_entity(cx) {
            open_main_window(cx, core);
        }
    } else if let Some(win) = cx.active_window().or_else(|| cx.windows().first().copied()) {
        let _ = cx.update_window(win, |_, window, _| window.activate_window());
    }
}

fn focus_search(cx: &mut App) {
    ensure_main_window(cx);
    let Some(core) = core_entity(cx) else {
        return;
    };
    let target = if core.read(cx).screen_has_search() {
        core.read(cx)
            .inputs
            .get(&InputKey::ScreenSearch)
            .map(|input| input.read(cx).handle())
    } else {
        None
    };
    let handle = target.unwrap_or_else(|| core.read(cx).focus_root.clone());
    if let Some(win) = cx.active_window().or_else(|| cx.windows().first().copied()) {
        let _ = cx.update_window(win, |_, window, cx| window.focus(&handle, cx));
    }
}

fn close_window(cx: &mut App) {
    let installing = core_entity(cx)
        .map(|core| core.read(cx).update_install_in_progress())
        .unwrap_or(false);
    if installing {
        ensure_main_window(cx);
        return;
    }
    with_core(cx, |core, cx| core.set_window_visible(false, cx));
    if let Some(win) = cx.active_window().or_else(|| cx.windows().first().copied()) {
        let _ = cx.update_window(win, |_, window, _| window.remove_window());
    }
}

fn quit_all(cx: &mut App) {
    ensure_main_window(cx);
    with_core(cx, |core, cx| {
        core.state.request_stop_service();
        cx.notify();
    });
}

pub fn run_app() {
    application().run(|cx: &mut App| {
        let core = cx.new(AppCore::new);
        cx.set_global(AppGlobal {
            core: core.clone(),
            tray_available: false,
        });

        // Global menu actions work with or without an open window.
        cx.on_action(|_: &OpenWindowAction, cx| ensure_main_window(cx));
        cx.on_action(|_: &QuitAppAction, cx| {
            let installing = core_entity(cx)
                .map(|core| core.read(cx).update_install_in_progress())
                .unwrap_or(false);
            if installing {
                ensure_main_window(cx);
            } else {
                cx.quit();
            }
        });
        cx.on_action(|_: &QuitAllAction, cx| {
            let installing = core_entity(cx)
                .map(|core| core.read(cx).update_install_in_progress())
                .unwrap_or(false);
            if installing {
                ensure_main_window(cx);
            } else {
                quit_all(cx);
            }
        });
        cx.on_action(|_: &StopServiceAction, cx| {
            ensure_main_window(cx);
            with_core(cx, |core, cx| {
                core.perform_global(UiAction::StopService, cx)
            });
        });
        cx.on_action(|_: &CheckUpdatesAction, cx| {
            ensure_main_window(cx);
            with_core(cx, |core, cx| {
                core.state.set_screen(Screen::Settings);
                core.sync_inputs(cx);
                core.perform_global(UiAction::UpdateCheckManual, cx);
            });
        });
        cx.on_action(|_: &ModeOffAction, cx| {
            with_core(cx, |core, cx| {
                core.perform_global(UiAction::Mode("off".into()), cx)
            });
        });
        cx.on_action(|_: &ModeProxyAction, cx| {
            with_core(cx, |core, cx| {
                core.perform_global(UiAction::Mode("proxy".into()), cx)
            });
        });
        cx.on_action(|_: &ModeVpnAction, cx| {
            ensure_main_window(cx);
            with_core(cx, |core, cx| {
                core.perform_global(UiAction::Mode("vpn".into()), cx)
            });
        });
        cx.on_action(|_: &RefreshAction, cx| {
            with_core(cx, |core, cx| {
                core.perform_global(UiAction::RefreshScreen, cx)
            });
        });
        cx.on_action(|_: &OpenSettingsAction, cx| {
            ensure_main_window(cx);
            with_core(cx, |core, cx| {
                core.perform_global(UiAction::Navigate(Screen::Settings), cx)
            });
        });
        cx.on_action(|_: &FocusSearchAction, cx| focus_search(cx));
        cx.on_action(|_: &CloseWindowAction, cx| close_window(cx));
        cx.on_action(|_: &GoOverviewAction, cx| navigate_global(cx, Screen::Overview));
        cx.on_action(|_: &GoProxiesAction, cx| navigate_global(cx, Screen::Proxies));
        cx.on_action(|_: &GoSysProxyAction, cx| navigate_global(cx, Screen::SysProxy));
        cx.on_action(|_: &GoConnectionsAction, cx| navigate_global(cx, Screen::Connections));
        cx.on_action(|_: &GoAppsAction, cx| navigate_global(cx, Screen::Apps));
        cx.on_action(|_: &GoKeysAction, cx| navigate_global(cx, Screen::Keys));
        cx.on_action(|_: &GoLogsAction, cx| navigate_global(cx, Screen::Logs));
        cx.on_action(|_: &GoSettingsAction, cx| navigate_global(cx, Screen::Settings));

        cx.on_window_closed(|cx, _| {
            let tray = cx
                .try_global::<AppGlobal>()
                .map(|g| g.tray_available)
                .unwrap_or(false);
            if cx.windows().is_empty() && !tray {
                cx.quit();
            }
        })
        .detach();

        cx.bind_keys([
            KeyBinding::new("backspace", Backspace, Some("SingctlTextInput")),
            KeyBinding::new("delete", Delete, Some("SingctlTextInput")),
            KeyBinding::new("left", Left, Some("SingctlTextInput")),
            KeyBinding::new("right", Right, Some("SingctlTextInput")),
            KeyBinding::new("shift-left", SelectLeft, Some("SingctlTextInput")),
            KeyBinding::new("shift-right", SelectRight, Some("SingctlTextInput")),
            KeyBinding::new("cmd-a", SelectAll, Some("SingctlTextInput")),
            KeyBinding::new("ctrl-a", SelectAll, Some("SingctlTextInput")),
            KeyBinding::new("cmd-v", Paste, Some("SingctlTextInput")),
            KeyBinding::new("ctrl-v", Paste, Some("SingctlTextInput")),
            KeyBinding::new("cmd-c", Copy, Some("SingctlTextInput")),
            KeyBinding::new("ctrl-c", Copy, Some("SingctlTextInput")),
            KeyBinding::new("cmd-x", Cut, Some("SingctlTextInput")),
            KeyBinding::new("ctrl-x", Cut, Some("SingctlTextInput")),
            KeyBinding::new("home", Home, Some("SingctlTextInput")),
            KeyBinding::new("end", End, Some("SingctlTextInput")),
            KeyBinding::new(
                "ctrl-cmd-space",
                ShowCharacterPalette,
                Some("SingctlTextInput"),
            ),
            KeyBinding::new("cmd-q", QuitAppAction, None),
            KeyBinding::new("ctrl-q", QuitAppAction, None),
            KeyBinding::new("cmd-,", OpenSettingsAction, None),
            KeyBinding::new("ctrl-,", OpenSettingsAction, None),
            KeyBinding::new("cmd-f", FocusSearchAction, None),
            KeyBinding::new("ctrl-f", FocusSearchAction, None),
            KeyBinding::new("cmd-r", RefreshAction, None),
            KeyBinding::new("ctrl-r", RefreshAction, None),
            KeyBinding::new("cmd-1", GoOverviewAction, None),
            KeyBinding::new("cmd-2", GoProxiesAction, None),
            KeyBinding::new("cmd-3", GoSysProxyAction, None),
            KeyBinding::new("cmd-4", GoConnectionsAction, None),
            KeyBinding::new("cmd-5", GoAppsAction, None),
            KeyBinding::new("cmd-6", GoKeysAction, None),
            KeyBinding::new("cmd-7", GoLogsAction, None),
            KeyBinding::new("cmd-8", GoSettingsAction, None),
            KeyBinding::new("ctrl-1", GoOverviewAction, None),
            KeyBinding::new("ctrl-2", GoProxiesAction, None),
            KeyBinding::new("ctrl-3", GoSysProxyAction, None),
            KeyBinding::new("ctrl-4", GoConnectionsAction, None),
            KeyBinding::new("ctrl-5", GoAppsAction, None),
            KeyBinding::new("ctrl-6", GoKeysAction, None),
            KeyBinding::new("ctrl-7", GoLogsAction, None),
            KeyBinding::new("ctrl-8", GoSettingsAction, None),
            KeyBinding::new("tab", TabNextAction, None),
            KeyBinding::new("shift-tab", TabPrevAction, None),
            KeyBinding::new("escape", EscapeAction, None),
        ]);

        cx.set_menus(build_menus(&core.read(cx).state));
        open_main_window(cx, core.clone());
        core.update(cx, |core, cx| core.startup(cx));
    });
}

fn navigate_global(cx: &mut App, screen: Screen) {
    ensure_main_window(cx);
    with_core(cx, |core, cx| {
        core.perform_global(UiAction::Navigate(screen), cx);
    });
}

impl Render for AppCore {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme(window);
        let width = window.viewport_size().width.as_f32();
        let compact = width < 960.0;
        let narrow = width < 860.0;

        let mut root = div()
            .id("singctl-app-root")
            .role(gpui::Role::Application)
            .aria_label("Singctl")
            .track_focus(&self.focus_root)
            .on_key_down(cx.listener(Self::on_root_key_down))
            .on_action(cx.listener(Self::on_tab_next))
            .on_action(cx.listener(Self::on_tab_prev))
            .on_action(cx.listener(Self::on_escape))
            .size_full()
            .relative()
            .flex()
            .flex_row()
            .bg(theme.canvas())
            .font(crate::views::ui_font())
            .text_color(theme.text())
            .text_size(px(14.))
            .line_height(px(20.))
            .overflow_hidden();

        root = root.child(self.render_sidebar(theme, compact, cx));
        root = root.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.render_header(theme, compact, narrow, window, cx))
                .child(self.render_content(theme, compact, narrow, window, cx)),
        );
        if let Some(dialog) = self.render_dialog(theme, cx) {
            root = root.child(dialog);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_overrides_parse_screen_theme_and_update_popup() {
        let dark = preview_launch_options(Some("dashboard"), Some("dark"), true);
        assert_eq!(dark.screen, Screen::Overview);
        assert_eq!(dark.theme, ThemePref::Dark);
        assert!(!dark.show_update);

        let light = preview_launch_options(Some("proxies"), Some("light"), true);
        assert_eq!(light.screen, Screen::Proxies);
        assert_eq!(light.theme, ThemePref::Light);

        let settings = preview_launch_options(Some("settings"), None, true);
        assert_eq!(settings.screen, Screen::Settings);
        assert!(!settings.show_update);
        assert_eq!(settings.theme, ThemePref::System);

        let update = preview_launch_options(Some("update"), Some("DARK"), true);
        assert_eq!(update.screen, Screen::Settings);
        assert!(update.show_update);
        assert_eq!(update.theme, ThemePref::Dark);

        for (raw, expected) in [
            ("sysproxy", Screen::SysProxy),
            ("system-proxy", Screen::SysProxy),
            ("connections", Screen::Connections),
            ("apps", Screen::Apps),
            ("keys", Screen::Keys),
            ("logs", Screen::Logs),
        ] {
            assert_eq!(
                preview_launch_options(Some(raw), None, true).screen,
                expected
            );
        }
        let unknown = preview_launch_options(Some("nope"), Some("sepia"), true);
        assert_eq!(unknown.screen, Screen::Overview);
        assert_eq!(unknown.theme, ThemePref::System);
        assert!(!unknown.show_update);
    }

    #[test]
    fn preview_overrides_are_ignored_outside_preview() {
        let ignored = preview_launch_options(Some("update"), Some("dark"), false);
        assert_eq!(ignored.screen, Screen::Overview);
        assert_eq!(ignored.theme, ThemePref::System);
        assert!(!ignored.show_update);
    }

    #[test]
    fn launch_error_diagnostic_is_bounded_and_single_line() {
        let raw = format!(
            "line1\n\tline2\u{0007}  {}",
            "очень длинная ошибка ".repeat(60)
        );
        let bounded = bounded_launch_error(&raw, 64);
        assert!(bounded.chars().count() <= 64);
        assert!(bounded.ends_with('…'));
        assert!(!bounded.contains('\n'));
        assert!(!bounded.contains('\t'));
        assert!(!bounded.contains('\u{0007}'));
        assert!(!bounded.contains("  "));
        assert_eq!(bounded_launch_error("  ok\n", 20), "ok");
        assert_eq!(bounded_launch_error("anything", 0), "");
    }

    #[test]
    fn fonts_include_linux_cyrillic_fallbacks() {
        let ui = crate::views::ui_font();
        let ui_fallbacks = ui.fallbacks.expect("ui fallbacks").fallback_list().to_vec();
        assert!(ui_fallbacks.iter().any(|f| f.contains("DejaVu Sans")));
        assert!(ui_fallbacks.iter().any(|f| f.contains("Noto Sans")));
        let mono = crate::views::mono_font();
        let mono_fallbacks = mono
            .fallbacks
            .expect("mono fallbacks")
            .fallback_list()
            .to_vec();
        assert!(
            mono_fallbacks
                .iter()
                .any(|f| f.contains("DejaVu Sans Mono"))
        );
        assert!(mono_fallbacks.iter().any(|f| f.contains("Noto Sans Mono")));
        assert!(mono_fallbacks.iter().any(|f| f.contains("Liberation Mono")));
    }
}
