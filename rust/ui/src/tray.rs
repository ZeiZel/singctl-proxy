//! Native tray icon and context menu (macOS menu bar / Linux StatusNotifier).

use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::model::mode_label_ru;

pub const ID_OPEN: &str = "singctl-open";
pub const ID_STATUS: &str = "singctl-status";
pub const ID_MODE_OFF: &str = "singctl-mode-off";
pub const ID_MODE_PROXY: &str = "singctl-mode-proxy";
pub const ID_MODE_VPN: &str = "singctl-mode-vpn";
pub const ID_STOP_SERVICE: &str = "singctl-stop-service";
pub const ID_CHECK_UPDATE: &str = "singctl-check-update";
pub const ID_QUIT_ALL: &str = "singctl-quit-all";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    OpenWindow,
    SetMode(String),
    StopService,
    CheckUpdate,
    QuitAll,
}

pub struct TrayController {
    _icon: TrayIcon,
    status: MenuItem,
    mode_off: CheckMenuItem,
    mode_proxy: CheckMenuItem,
    mode_vpn: CheckMenuItem,
    stop_service: MenuItem,
}

impl TrayController {
    /// Must be called on the GPUI main thread after the application event loop
    /// has started (the same place `open_window` is called).
    pub fn new() -> Result<Self, String> {
        let status = MenuItem::with_id(ID_STATUS, "Singctl · нет связи", false, None);
        let open = MenuItem::with_id(ID_OPEN, "Открыть Singctl", true, None);
        let mode_off = CheckMenuItem::with_id(ID_MODE_OFF, "Выкл", true, false, None);
        let mode_proxy = CheckMenuItem::with_id(ID_MODE_PROXY, "Прокси", true, false, None);
        let mode_vpn = CheckMenuItem::with_id(ID_MODE_VPN, "VPN", true, false, None);
        let stop_service = MenuItem::with_id(ID_STOP_SERVICE, "Остановить службу…", true, None);
        let check_update = MenuItem::with_id(ID_CHECK_UPDATE, "Проверить обновление", true, None);
        let quit_all = MenuItem::with_id(ID_QUIT_ALL, "Завершить Singctl", true, None);
        let separator1 = PredefinedMenuItem::separator();
        let separator2 = PredefinedMenuItem::separator();
        let separator3 = PredefinedMenuItem::separator();

        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &separator1,
            &open,
            &separator2,
            &mode_off,
            &mode_proxy,
            &mode_vpn,
            &stop_service,
            &check_update,
            &separator3,
            &quit_all,
        ])
        .map_err(|e| format!("Не удалось собрать меню трея: {e}"))?;

        let icon = Icon::from_rgba(icon_rgba(32), 32, 32)
            .map_err(|e| format!("Не удалось создать значок трея: {e}"))?;
        let builder = TrayIconBuilder::new()
            .with_tooltip("Singctl")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(true);
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon);
        let icon = builder
            .build()
            .map_err(|e| format!("Системный трей недоступен: {e}"))?;
        Ok(Self {
            _icon: icon,
            status,
            mode_off,
            mode_proxy,
            mode_vpn,
            stop_service,
        })
    }

    pub fn update_state(&self, connected: bool, mode: &str) {
        let text = if connected {
            format!("Singctl · {}", mode_label_ru(mode))
        } else {
            "Singctl · служба недоступна".to_string()
        };
        self.status.set_text(text);
        self.mode_off.set_checked(connected && mode == "off");
        self.mode_proxy.set_checked(connected && mode == "proxy");
        self.mode_vpn.set_checked(connected && mode == "vpn");
        self.stop_service.set_enabled(connected);
    }

    pub fn poll_commands() -> Vec<TrayCommand> {
        let mut commands = Vec::new();
        while let Ok(event) = MenuEventCompat::try_recv() {
            let id = event.0;
            let cmd = match id.0.as_str() {
                ID_OPEN => Some(TrayCommand::OpenWindow),
                ID_MODE_OFF => Some(TrayCommand::SetMode("off".into())),
                ID_MODE_PROXY => Some(TrayCommand::SetMode("proxy".into())),
                ID_MODE_VPN => Some(TrayCommand::SetMode("vpn".into())),
                ID_STOP_SERVICE => Some(TrayCommand::StopService),
                ID_CHECK_UPDATE => Some(TrayCommand::CheckUpdate),
                ID_QUIT_ALL => Some(TrayCommand::QuitAll),
                _ => None,
            };
            if let Some(cmd) = cmd {
                commands.push(cmd);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            } = event
            {
                // A left click opens the window even when the platform also
                // shows the context menu.
                commands.push(TrayCommand::OpenWindow);
            }
        }
        commands
    }
}

struct MenuEventCompat(MenuId);

impl MenuEventCompat {
    fn try_recv() -> Result<Self, ()> {
        use tray_icon::menu::MenuEvent;
        let event = MenuEvent::receiver().try_recv().map_err(|_| ())?;
        Ok(Self(event.id))
    }
}

fn icon_rgba(size: u32) -> Vec<u8> {
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    let c = (size as f32 - 1.0) / 2.0;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            // Shield-like rounded diamond with a bright ring and a check.
            let r = (dx.abs().powf(1.4) + dy.abs().powf(1.4)).powf(1.0 / 1.4);
            let outer = r <= size as f32 * 0.40;
            let inner = r <= size as f32 * 0.29;
            let check = (dy + dx * 0.55).abs() < 1.6
                && dx > -(size as f32) * 0.16
                && dx < size as f32 * 0.08
                || (dy - dx * 0.65).abs() < 1.6
                    && dx >= -(size as f32) * 0.04
                    && dx < size as f32 * 0.22;
            let alpha = if outer && (!inner || check) { 255 } else { 0 };
            data.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    data
}
