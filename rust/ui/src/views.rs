//! Eight-screen GPUI layout. All labels are Russian; palette values come from
//! `theme.rs` and every action goes through `UiAction` on `AppCore`.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::types::{Application, ConnectionRow, ProcInfo, ProxiedApp};
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, Entity, FontWeight, KeyDownEvent, Render,
    Rgba, SharedString, Stateful, Window, canvas, div, fill, point, prelude::*, px, relative, rgb,
    rgba, size, uniform_list,
};

use crate::gpui_app::{AppCore, AppsTab, AreaKey, InputKey, KeysTab, UiAction};
use crate::input::{TextArea, TextInput};
use crate::model::*;
use crate::prefs::{LogLevelFilter, ThemePref};
use crate::theme::Theme;

const UI_FALLBACK_FAMILIES: &[&str] = &[
    "DejaVu Sans",
    "Noto Sans",
    "Liberation Sans",
    "Ubuntu",
    "Cantarell",
    "Adwaita Sans",
    "Segoe UI",
    "Arial",
];

const MONO_FALLBACK_FAMILIES: &[&str] = &[
    "DejaVu Sans Mono",
    "Noto Sans Mono",
    "Liberation Mono",
    "Ubuntu Mono",
    "Menlo",
    "Noto Sans",
    "DejaVu Sans",
    "Liberation Sans",
];

/// Application UI font with explicit Cyrillic-capable sans fallbacks.
pub(crate) fn ui_font() -> gpui::Font {
    let primary = if cfg!(target_os = "macos") {
        ".SystemUIFont"
    } else {
        "DejaVu Sans"
    };
    let mut font = gpui::font(primary);
    font.fallbacks = Some(gpui::FontFallbacks::from_fonts(
        UI_FALLBACK_FAMILIES.iter().map(|s| s.to_string()).collect(),
    ));
    font
}

/// Monospace font for numbers/logs/editors with Linux/macOS Cyrillic fallback.
pub(crate) fn mono_font() -> gpui::Font {
    let primary = if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "DejaVu Sans Mono"
    };
    let mut font = gpui::font(primary);
    font.fallbacks = Some(gpui::FontFallbacks::from_fonts(
        MONO_FALLBACK_FAMILIES
            .iter()
            .map(|s| s.to_string())
            .collect(),
    ));
    font
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ButtonKind {
    Primary,
    Secondary,
    Ghost,
    Danger,
    Chip(bool),
}

pub(crate) fn action_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    action: UiAction,
    kind: ButtonKind,
    disabled: bool,
    theme: Theme,
    cx: &mut Context<AppCore>,
) -> Stateful<Div> {
    let label: SharedString = label.into();
    let aria = label.clone();
    let click_action = action.clone();
    let key_action = action;
    let on_click = cx.listener(move |this: &mut AppCore, _: &ClickEvent, window, cx| {
        if !disabled {
            this.perform(click_action.clone(), window, cx);
        }
    });
    let on_key = cx.listener(
        move |this: &mut AppCore, event: &KeyDownEvent, window, cx| {
            if !disabled
                && !event.is_held
                && (event.keystroke.key == "enter" || event.keystroke.key == "space")
            {
                this.perform(key_action.clone(), window, cx);
            }
        },
    );

    let mut button = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .h(px(32.))
        .px(px(12.))
        .rounded(px(5.))
        .border_1()
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .focusable()
        .tab_stop(!disabled)
        .role(gpui::Role::Button)
        .aria_label(aria)
        .on_click(on_click)
        .on_key_down(on_key)
        .focus(|style| style.border_color(theme.accent()))
        .focus_visible(|style| style.border_color(theme.accent()));

    let danger_text = if theme.palette.dark {
        rgb(0x101318)
    } else {
        rgb(0xFFFFFF)
    };
    button = match kind {
        ButtonKind::Primary => button
            .bg(theme.accent())
            .border_color(theme.accent())
            .text_color(theme.on_accent())
            .hover(|s| s.bg(theme.accent().opacity(0.88))),
        ButtonKind::Secondary => button
            .bg(theme.content())
            .border_color(theme.border())
            .text_color(theme.text())
            .hover(|s| s.bg(theme.hover())),
        ButtonKind::Ghost => button
            .bg(rgba(0x00000000))
            .border_color(rgba(0x00000000))
            .text_color(theme.text_secondary())
            .hover(|s| s.bg(theme.hover()).text_color(theme.text())),
        ButtonKind::Danger => button
            .bg(theme.error())
            .border_color(theme.error())
            .text_color(danger_text)
            .hover(|s| s.bg(theme.error().opacity(0.88))),
        ButtonKind::Chip(selected) => {
            if selected {
                button
                    .bg(theme.selection())
                    .border_color(theme.accent())
                    .text_color(theme.text())
            } else {
                button
                    .bg(theme.soft())
                    .border_color(theme.border())
                    .text_color(theme.text_secondary())
                    .hover(|s| s.bg(theme.hover()))
            }
        }
    };
    if disabled {
        button = button.opacity(0.45);
    } else {
        button = button.cursor_pointer();
    }
    button
}

pub(crate) fn input_box(theme: Theme, input: Entity<TextInput>, window: &Window, cx: &App) -> Div {
    let focused = input.read(cx).handle().is_focused(window);
    div()
        .flex()
        .items_center()
        .h(px(34.))
        .w_full()
        .min_w_0()
        .px(px(10.))
        .rounded(px(5.))
        .bg(theme.soft())
        .border_1()
        .border_color(if focused {
            theme.accent()
        } else {
            theme.border()
        })
        .text_color(theme.text())
        .text_size(px(13.))
        .line_height(px(20.))
        .child(input)
}

pub(crate) fn area_box(
    theme: Theme,
    area: Entity<TextArea>,
    height: f32,
    window: &Window,
    cx: &App,
) -> Div {
    let focused = area.read(cx).handle().is_focused(window);
    div()
        .flex()
        .flex_col()
        .h(px(height))
        .w_full()
        .p(px(8.))
        .rounded(px(5.))
        .bg(theme.soft())
        .border_1()
        .border_color(if focused {
            theme.accent()
        } else {
            theme.border()
        })
        .text_color(theme.text())
        .child(area)
}

fn card(theme: Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p(px(18.))
        .rounded(px(6.))
        .bg(theme.content())
        .border_1()
        .border_color(theme.border())
}

fn badge(text: impl Into<SharedString>, bg: Rgba, fg: Rgba) -> Div {
    div()
        .flex()
        .items_center()
        .h(px(22.))
        .px(px(8.))
        .rounded(px(4.))
        .bg(bg)
        .text_color(fg)
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .child(text.into())
}

fn section_title(theme: Theme, title: &'static str, subtitle: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text())
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .child(subtitle),
        )
}

fn empty_state(theme: Theme, title: &str, text: &str) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .p(px(24.))
        .flex_1()
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text())
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .max_w(px(520.))
                .text_center()
                .child(text.to_string()),
        )
}

struct TooltipView {
    text: SharedString,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.))
            .py(px(5.))
            .rounded(px(4.))
            .bg(rgb(0x101318))
            .text_color(rgb(0xEFF3FA))
            .text_size(px(12.))
            .child(self.text.clone())
    }
}

fn tooltip_only(text: String) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    move |_window, cx| {
        cx.new(|_| TooltipView {
            text: text.clone().into(),
        })
        .into()
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl AppCore {
    pub(crate) fn render_sidebar(
        &self,
        theme: Theme,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let width = if compact { 64. } else { 208. };
        let mut sidebar = div()
            .flex()
            .flex_col()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(theme.chrome())
            .border_r_1()
            .border_color(theme.border())
            .py(px(16.))
            .overflow_hidden();

        // Brand + status
        let status_color = if !self.state.daemon_connected {
            theme.error()
        } else if self.state.status.is_routing() {
            theme.active()
        } else {
            theme.text_secondary()
        };
        sidebar = sidebar.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px(px(if compact { 18. } else { 20. }))
                .h(px(48.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(px(6.))
                        .bg(theme.accent().opacity(0.16))
                        .text_color(theme.accent())
                        .font_weight(FontWeight::BOLD)
                        .child("S"),
                )
                .when(!compact, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text())
                                    .child("SINGCTL"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(11.))
                                    .text_color(theme.text_secondary())
                                    .child(
                                        div().w(px(6.)).h(px(6.)).rounded(px(3.)).bg(status_color),
                                    )
                                    .child(mode_label_ru(self.state.effective_mode())),
                            ),
                    )
                }),
        );

        if self.preview {
            sidebar = sidebar.child(
                div()
                    .mx(px(if compact { 8. } else { 14. }))
                    .mt(px(8.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .bg(theme.warning_soft())
                    .text_color(theme.warning())
                    .text_size(px(if compact { 10. } else { 11. }))
                    .font_weight(FontWeight::MEDIUM)
                    .child(if compact {
                        "ДЕМО"
                    } else {
                        "ПРЕДПРОСМОТР · ДЕМО-ДАННЫЕ"
                    }),
            );
        }

        sidebar = sidebar.child(div().h(px(12.)));
        let mut last_group = "";
        for (idx, screen) in Screen::ALL.into_iter().enumerate() {
            let group = screen.group_ru();
            if group != last_group {
                last_group = group;
                if !compact {
                    sidebar = sidebar.child(
                        div()
                            .px(px(20.))
                            .pt(px(12.))
                            .pb(px(5.))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_secondary().opacity(0.8))
                            .child(group),
                    );
                } else if idx > 0 {
                    sidebar =
                        sidebar.child(div().mx(px(14.)).my(px(8.)).h(px(1.)).bg(theme.border()));
                }
            }
            let active = self.state.screen == screen;
            let click = cx.listener(move |this: &mut AppCore, _: &ClickEvent, window, cx| {
                this.perform(UiAction::Navigate(screen), window, cx);
            });
            let key = cx.listener(
                move |this: &mut AppCore, event: &KeyDownEvent, window, cx| {
                    if !event.is_held
                        && (event.keystroke.key == "enter" || event.keystroke.key == "space")
                    {
                        this.perform(UiAction::Navigate(screen), window, cx);
                    }
                },
            );
            let aria = if active {
                format!("{} — текущий раздел", screen.title_ru())
            } else {
                screen.title_ru().to_string()
            };
            let mut item = div()
                .id(format!("{}-{}", "nav", idx))
                .flex()
                .items_center()
                .gap_2()
                .mx(px(10.))
                .h(px(36.))
                .px(px(if compact { 14. } else { 10. }))
                .rounded(px(5.))
                .border_1()
                .focusable()
                .tab_stop(true)
                .role(gpui::Role::Button)
                .aria_label(aria)
                .cursor_pointer()
                .on_click(click)
                .on_key_down(key)
                .focus(|s| s.border_color(theme.accent()))
                .focus_visible(|s| s.border_color(theme.accent()))
                .child(
                    div()
                        .w(px(20.))
                        .flex()
                        .justify_center()
                        .text_size(px(15.))
                        .text_color(if active {
                            theme.accent()
                        } else {
                            theme.text_secondary()
                        })
                        .child(screen.icon()),
                );
            if !compact {
                item = item.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.5))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if active {
                            theme.text()
                        } else {
                            theme.text_secondary()
                        })
                        .child(screen.title_ru()),
                );
            }
            if active {
                item = item.bg(theme.selection()).border_color(theme.accent());
            } else {
                item = item
                    .bg(rgba(0x00000000))
                    .border_color(rgba(0x00000000))
                    .hover(|s| s.bg(theme.hover()));
            }
            if compact {
                item = item.tooltip(tooltip_only(format!(
                    "{} ({})",
                    screen.title_ru(),
                    screen.shortcut_digit()
                )));
            }
            sidebar = sidebar.child(item);
        }
        sidebar = sidebar.child(div().flex_1());
        sidebar = sidebar.child(
            div()
                .px(px(if compact { 12. } else { 20. }))
                .pb(px(4.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.text_secondary())
                        .when(!compact, |el| {
                            el.child(format!("Версия {}", crate::VERSION))
                        })
                        .when(compact, |el| el.child("1.18")),
                )
                .when(!compact, |el| {
                    el.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.text_secondary().opacity(0.75))
                            .child("Локальное управление"),
                    )
                }),
        );
        sidebar
    }

    pub(crate) fn render_header(
        &self,
        theme: Theme,
        compact: bool,
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let screen = self.state.screen;
        let mut left = div().flex().flex_col().min_w_0().gap_1().child(
            div()
                .text_size(px(22.))
                .line_height(px(26.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text())
                .child(screen.title_ru()),
        );
        if !narrow {
            left = left.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_secondary())
                    .truncate()
                    .child(screen.subtitle_ru()),
            );
        }

        let mut header = div()
            .flex()
            .items_center()
            .h(px(if narrow { 64. } else { 76. }))
            .px(px(if compact { 20. } else { 28. }))
            .gap_3()
            .flex_shrink_0()
            .bg(theme.chrome())
            .border_b_1()
            .border_color(theme.border())
            .child(left)
            .child(div().flex_1());

        if self.screen_has_search() {
            let search_w = if narrow { 150. } else { 240. };
            header = header.child(
                div()
                    .w(px(search_w))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_color(theme.text_secondary())
                            .text_size(px(14.))
                            .child("⌕"),
                    )
                    .child(input_box(
                        theme,
                        self.input(InputKey::ScreenSearch).clone(),
                        window,
                        cx,
                    )),
            );
        }

        let primary = match screen {
            Screen::Overview => {
                let (label, mode) = self.state.primary_action();
                let disabled = self.state.pending.contains("set-mode")
                    || self.state.status.mode == "stopping"
                    || mode.is_none();
                mode.map(|m| {
                    (
                        label,
                        UiAction::Mode(m.to_string()),
                        ButtonKind::Primary,
                        disabled,
                    )
                })
            }
            Screen::Proxies => Some((
                "Автоматический выбор",
                UiAction::ProxyAuto,
                ButtonKind::Secondary,
                !self.state.group.available
                    || self.state.group.auto
                    || self.state.is_pending("select-proxy"),
            )),
            Screen::SysProxy => Some((
                "Применить режим",
                UiAction::SysProxyApplyMode,
                ButtonKind::Primary,
                self.state.is_pending("sysproxy-mode"),
            )),
            Screen::Connections => Some((
                "Обновить",
                UiAction::ConnectionsRefresh,
                ButtonKind::Secondary,
                self.state.is_pending("load-connections"),
            )),
            Screen::Apps => Some((
                "Обновить",
                UiAction::AppsRefresh,
                ButtonKind::Secondary,
                self.state.is_pending("load-apps"),
            )),
            Screen::Keys => Some((
                "Добавить",
                UiAction::SubmitAddKey,
                ButtonKind::Primary,
                self.state.is_pending("add-key")
                    || self.state.is_pending("add-config")
                    || self.state.is_pending("add-subscription"),
            )),
            Screen::Logs => Some((
                if self.state.logs_paused {
                    "Продолжить"
                } else {
                    "Пауза"
                },
                UiAction::LogsPauseToggle,
                ButtonKind::Secondary,
                false,
            )),
            Screen::Settings => {
                if self.state.settings_dirty {
                    Some((
                        "Сохранить",
                        UiAction::SettingsApply,
                        ButtonKind::Primary,
                        self.state.is_pending("save-settings"),
                    ))
                } else {
                    Some((
                        "Проверить обновление",
                        UiAction::UpdateCheckManual,
                        ButtonKind::Secondary,
                        self.state.is_pending("update-check")
                            || matches!(
                                self.state.update_dialog().map(|d| &d.phase),
                                Some(UpdatePhase::Installing)
                            ),
                    ))
                }
            }
        };
        if let Some((label, action, kind, disabled)) = primary {
            header = header.child(action_button(
                "header-primary",
                label,
                action,
                kind,
                disabled,
                theme,
                cx,
            ));
        }
        header
    }

    pub(crate) fn render_content(
        &mut self,
        theme: Theme,
        compact: bool,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let screen = self.state.screen;
        let mut container = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(theme.canvas());
        if let Some(notice) = &self.state.notice {
            let (bg, fg) = match notice.kind {
                NoticeKind::Info => (theme.accent_soft(), theme.accent()),
                NoticeKind::Success => (theme.active_soft(), theme.active()),
                NoticeKind::Error => (theme.error_soft(), theme.error()),
            };
            container = container.child(
                div()
                    .id("notice-banner")
                    .flex()
                    .items_center()
                    .gap_3()
                    .mx(px(if compact { 16. } else { 24. }))
                    .mt(px(12.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(5.))
                    .bg(bg)
                    .role(gpui::Role::Alert)
                    .aria_label(notice.text.clone())
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.5))
                            .text_color(fg)
                            .child(notice.text.clone()),
                    ),
            );
        }
        let body: AnyElement = match screen {
            Screen::Overview => self.render_overview(theme, narrow, window, cx),
            Screen::Proxies => self.render_proxies(theme, narrow, window, cx),
            Screen::SysProxy => self.render_sysproxy(theme, narrow, window, cx),
            Screen::Connections => self.render_connections(theme, narrow, window, cx),
            Screen::Apps => self.render_apps(theme, narrow, window, cx),
            Screen::Keys => self.render_keys(theme, narrow, window, cx),
            Screen::Logs => self.render_logs(theme, narrow, cx),
            Screen::Settings => self.render_settings(theme, narrow, window, cx),
        };
        container.child(body)
    }

    // --- Overview -----------------------------------------------------------

    fn render_overview(
        &self,
        theme: Theme,
        narrow: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = now_unix();
        let effective = self.state.effective_mode().to_string();
        let connected = self.state.daemon_connected;
        let routing = matches!(effective.as_str(), "proxy" | "vpn");
        let status_color = if !connected {
            theme.error()
        } else if matches!(effective.as_str(), "protecting" | "vpn-lost") {
            theme.warning()
        } else if routing {
            theme.active()
        } else {
            theme.text_secondary()
        };

        let selected_member = self
            .state
            .group
            .members
            .iter()
            .find(|m| m.tag == self.state.group.selected);
        let (server_name, server_detail) = if let Some(member) = selected_member {
            (
                member.name.clone(),
                if member.delay > 0 {
                    format!(
                        "{} мс · {}",
                        member.delay,
                        if self.state.group.auto {
                            "авто"
                        } else {
                            "закреплён"
                        }
                    )
                } else if let Some(err) = &member.error {
                    format!("таймаут · {}", err)
                } else {
                    "нет данных о задержке".into()
                },
            )
        } else if self.state.keys.len() == 1 {
            let link = &self.state.keys[0];
            (
                link_display_name(link, true),
                "единственный сервер · failover-группа не настроена".into(),
            )
        } else if self.state.keys.len() > 1 {
            (
                "Сервер не определён".into(),
                self.state
                    .proxies_error
                    .clone()
                    .map(|e| format!("Группа failover недоступна: {e}"))
                    .unwrap_or_else(|| "Включите Clash API или обновите список серверов".into()),
            )
        } else {
            (
                "Сервер не выбран".into(),
                "Добавьте ключ или подписку".into(),
            )
        };

        let session_duration = if connected {
            parse_rfc3339_unix(&self.state.status.started_at)
                .map(|ts| format_duration_ms((now - ts).max(0) * 1000))
                .unwrap_or_else(|| "—".into())
        } else {
            "—".into()
        };

        let mut main_col = div().flex().flex_col().gap_4();

        // Hero protection card
        let mut hero = card(theme).gap_4();
        let title_row = div()
            .flex()
            .items_center()
            .gap_3()
            .child(div().w(px(10.)).h(px(10.)).rounded(px(5.)).bg(status_color))
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text())
                    .child(self.state.protection_title()),
            );
        hero = hero.child(title_row).child(
            div()
                .text_size(px(13.5))
                .text_color(theme.text_secondary())
                .max_w(px(760.))
                .whitespace_normal()
                .child(self.state.protection_detail()),
        );
        if !self.state.status.warning.is_empty() {
            hero = hero.child(
                div()
                    .p(px(10.))
                    .rounded(px(5.))
                    .bg(theme.warning_soft())
                    .text_color(theme.warning())
                    .text_size(px(12.5))
                    .child(self.state.status.warning.clone()),
            );
        }
        let (primary_label, primary_mode) = self.state.primary_action();
        let mode_disabled =
            self.state.pending.contains("set-mode") || self.state.status.mode == "stopping";
        let mut actions = div().flex().flex_wrap().items_center().gap_2();
        if let Some(mode) = primary_mode {
            actions = actions.child(action_button(
                "hero-primary",
                primary_label,
                UiAction::Mode(mode.to_string()),
                ButtonKind::Primary,
                mode_disabled,
                theme,
                cx,
            ));
        }
        for mode in ["off", "proxy", "vpn"] {
            let selected = if self.state.pending_mode.is_some() {
                self.state.pending_mode.as_deref() == Some(mode)
            } else {
                self.state.status.mode == mode
                    || (mode == "off" && self.state.status.mode.is_empty())
            };
            actions = actions.child(action_button(
                format!("hero-mode-{}", mode),
                mode_label_ru(mode),
                UiAction::Mode(mode.to_string()),
                ButtonKind::Chip(selected),
                mode_disabled || !connected && mode != "off",
                theme,
                cx,
            ));
        }
        actions = actions.child(action_button(
            "hero-restart",
            "Восстановить подключение",
            UiAction::RestartConnection,
            ButtonKind::Ghost,
            mode_disabled || !connected,
            theme,
            cx,
        ));
        hero = hero.child(actions);
        let primary_hint = if !connected {
            "Служба недоступна: запустите Singctl, чтобы включить защиту."
        } else if routing {
            "Основная кнопка «Остановить» прекратит маршрутизацию и освободит системный прокси Singctl."
        } else if self.state.pending_mode.is_some() {
            "Дождитесь подтверждения переключения режима службой."
        } else {
            "Основная кнопка «Подключиться» включит режим «Прокси» через выбранный сервер."
        };
        hero = hero.child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .child(primary_hint),
        );

        if self.state.telemetry_is_stale() && connected {
            hero = hero.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_secondary())
                    .child(
                        "Метрики помечены как устаревшие: режим не подтверждён или выполняется переключение.",
                    ),
            );
        }
        main_col = main_col.child(hero);

        // Summary metrics: wrap below status on narrow windows.
        let rates = self.state.current_rates();
        let metric_items = [
            (
                "Скорость",
                format!(
                    "↓ {} · ↑ {}",
                    format_rate(rates.down_rate),
                    format_rate(rates.up_rate)
                ),
                "текущая скорость",
            ),
            (
                "Передано",
                format!(
                    "↓ {} · ↑ {}",
                    format_bytes(self.state.traffic_total_down),
                    format_bytes(self.state.traffic_total_up)
                ),
                "с начала сессии службы",
            ),
            ("Сессия", session_duration, "время работы службы"),
            ("Сервер", server_name, server_detail.as_str()),
        ];
        let mut metrics = div().flex().flex_wrap().gap_3();
        for (label, value, sub) in metric_items {
            metrics = metrics.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_1()
                    .min_w(px(if narrow { 200. } else { 170. }))
                    .p(px(14.))
                    .rounded(px(6.))
                    .bg(theme.content())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary())
                            .child(label),
                    )
                    .child(
                        div()
                            .font(mono_font())
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text())
                            .truncate()
                            .child(value),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text_secondary())
                            .truncate()
                            .child(sub.to_string()),
                    ),
            );
        }
        main_col = main_col.child(metrics);

        // Traffic chart
        let samples = self.state.traffic_history.clone();
        let stale = self.state.telemetry_is_stale();
        let stale_reason = if !connected {
            "Служба недоступна — данные о трафике устарели."
        } else if self.state.pending_mode.is_some() {
            "Идёт переключение режима — данные о трафике устарели."
        } else if !self.state.status.is_routing() {
            "Режим выключен — данные о трафике устарели."
        } else {
            "Состояние маршрутизации не подтверждено — данные могут быть устаревшими."
        };
        let mut chart_card = card(theme);
        chart_card = chart_card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text())
                        .child("Трафик"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .text_size(px(12.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_color(theme.text_secondary())
                                .child(div().w(px(8.)).h(px(8.)).rounded(px(2.)).bg(rgb(0x3B82F6)))
                                .child("входящий"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_color(theme.text_secondary())
                                .child(div().w(px(8.)).h(px(8.)).rounded(px(2.)).bg(theme.active()))
                                .child("исходящий"),
                        ),
                ),
        );
        if samples.is_empty() {
            chart_card = chart_card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(150.))
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child(if stale {
                        stale_reason
                    } else {
                        "Нет данных о трафике. Подождите несколько секунд после подключения."
                    }),
            );
        } else {
            let down_color = rgb(0x3B82F6).opacity(if stale { 0.3 } else { 0.9 });
            let up_color = theme.active().opacity(if stale { 0.3 } else { 0.95 });
            let grid = theme.border();
            let max_rate = samples
                .iter()
                .map(|s| s.up_rate.max(s.down_rate))
                .fold(1.0_f64, f64::max);
            let chart_samples = samples.clone();
            chart_card = chart_card.child(
                div().relative().h(px(150.)).w_full().child(
                    canvas(
                        move |_bounds, _window, _cx| {},
                        move |bounds, _prepaint, window, _cx| {
                            let w = bounds.size.width.as_f32();
                            let h = bounds.size.height.as_f32();
                            for i in 0..=4 {
                                let y = bounds.top() + px(h * i as f32 / 4.0);
                                let line = gpui::Bounds::new(
                                    point(bounds.left(), y),
                                    size(bounds.size.width, px(1.)),
                                );
                                window.paint_quad(fill(line, grid.opacity(0.55)));
                            }
                            let count = chart_samples.len().max(1);
                            let slot = w / MAX_TRAFFIC_SAMPLES as f32;
                            let start = MAX_TRAFFIC_SAMPLES.saturating_sub(count);
                            for (i, sample) in chart_samples.iter().enumerate() {
                                let x = bounds.left() + px(slot * (start + i) as f32);
                                let down_h = (sample.down_rate / max_rate) as f32 * h * 0.88;
                                let up_h = (sample.up_rate / max_rate) as f32 * h * 0.88;
                                let bar_w = px((slot * 0.38).max(2.0));
                                if down_h > 0.0 {
                                    let b = gpui::Bounds::new(
                                        point(x, bounds.bottom() - px(down_h)),
                                        size(bar_w, px(down_h)),
                                    );
                                    window.paint_quad(fill(b, down_color));
                                }
                                if up_h > 0.0 {
                                    let b = gpui::Bounds::new(
                                        point(x + bar_w, bounds.bottom() - px(up_h)),
                                        size(bar_w, px(up_h)),
                                    );
                                    window.paint_quad(fill(b, up_color));
                                }
                            }
                        },
                    )
                    .size_full(),
                ),
            );
            chart_card = chart_card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.))
                    .text_color(theme.text_secondary())
                    .child(format!("только что · пик {}", format_rate(max_rate)))
                    .child("Сейчас"),
            );
            if stale {
                chart_card = chart_card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.warning())
                        .child(stale_reason),
                );
            }
        }
        main_col = main_col.child(chart_card);

        div()
            .id("overview-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(if narrow { 16. } else { 24. }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .max_w(px(1180.))
                    .w_full()
                    .child(main_col),
            )
            .into_any_element()
    }

    // --- Proxies ------------------------------------------------------------

    fn render_proxies(
        &self,
        theme: Theme,
        narrow: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_3()
            .p(px(if narrow { 16. } else { 24. }));
        let group_available = self.state.group.available;
        let auto = self.state.group.auto;
        let mut top = card(theme).gap_3();
        top = top.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text())
                                .child(if !group_available {
                                    "Одиночный сервер"
                                } else if auto {
                                    "Автоматический выбор"
                                } else {
                                    "Ручная фиксация сервера"
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.text_secondary())
                                .child(if !group_available {
                                    "Группа failover недоступна: выберите сервер вручную нельзя, пока загружено меньше двух ключей."
                                } else if auto {
                                    "Выбирается сервер с наименьшей задержкой. Ручной выбор закрепит конкретный узел."
                                } else {
                                    "Трафик закреплён за выбранным сервером. Автоматический режим вернёт выбор по задержке."
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(action_button(
                            "proxy-auto",
                            "Авто",
                            UiAction::ProxyAuto,
                            ButtonKind::Chip(auto && group_available),
                            !group_available || self.state.is_pending("select-proxy"),
                            theme,
                            cx,
                        ))
                        .child(action_button(
                            "proxy-available",
                            "Доступные",
                            UiAction::ProxyToggleAvailable,
                            ButtonKind::Chip(self.state.proxy_available_only),
                            false,
                            theme,
                            cx,
                        )),
                ),
        );
        let mut sort_row = div().flex().items_center().flex_wrap().gap_2();
        sort_row = sort_row.child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .mr_1()
                .child("Сортировка:"),
        );
        for sort in ProxySort::ALL {
            sort_row = sort_row.child(action_button(
                format!("proxy-sort-{}", sort.label_ru()),
                sort.label_ru(),
                UiAction::ProxySort(sort),
                ButtonKind::Chip(self.state.proxy_sort == sort),
                false,
                theme,
                cx,
            ));
        }
        top = top.child(sort_row);
        if let Some(err) = &self.state.proxies_error {
            top = top.child(
                div()
                    .p(px(8.))
                    .rounded(px(4.))
                    .bg(theme.error_soft())
                    .text_color(theme.error())
                    .text_size(px(12.))
                    .child(format!("Группа прокси: {err}")),
            );
        }
        root = root.child(top);

        let rows = self.state.proxy_rows();
        let header = div()
            .flex()
            .items_center()
            .h(px(34.))
            .px(px(12.))
            .rounded(px(5.))
            .bg(theme.soft())
            .border_1()
            .border_color(theme.border())
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_secondary())
            .child(div().w(px(44.)).child("№"))
            .child(div().flex_1().min_w_0().child("Сервер"))
            .child(div().w(px(190.)).child("Задержка"))
            .child(div().w(px(84.)).child("Состояние"));
        root = root.child(header);

        if rows.is_empty() {
            let msg = if let Some(err) = &self.state.keys_error {
                format!("Не удалось загрузить серверы: {err}")
            } else if self.state.proxy_available_only {
                "Нет доступных серверов с измеренной задержкой. Снимите фильтр «Доступные» или обновите состояние.".into()
            } else if !self.state.proxy_search.trim().is_empty() {
                "Ни один сервер не соответствует поиску.".into()
            } else {
                "Список серверов пуст. Добавьте ключ или подписку в разделе «Ключи».".into()
            };
            root = root.child(empty_state(
                theme,
                if self.state.proxies_error.is_some() {
                    "Серверы недоступны"
                } else {
                    "Нет серверов для отображения"
                },
                &msg,
            ));
        } else {
            let max_delay = self.state.max_proxy_delay().max(1);
            let list = uniform_list(
                "proxy-rows",
                rows.len(),
                cx.processor(
                    move |this: &mut AppCore, range: std::ops::Range<usize>, _window, cx| {
                        let rows = this.state.proxy_rows();
                        let max_delay = this.state.max_proxy_delay().max(1);
                        let mut out = Vec::with_capacity(range.len());
                        for index in range {
                            let Some(row) = rows.get(index) else { continue };
                            let row = row.clone();
                            let delay_text = if row.delay > 0 {
                                format!("{} мс", row.delay)
                            } else if row.error.is_some() {
                                "Таймаут".to_string()
                            } else {
                                "—".to_string()
                            };
                            let delay_color = if row.delay > 0 {
                                if row.delay <= 80 {
                                    theme.active()
                                } else if row.delay <= 200 {
                                    theme.text()
                                } else {
                                    theme.warning()
                                }
                            } else {
                                theme.error()
                            };
                            let bar_width = if row.delay > 0 {
                                ((row.delay as f32 / max_delay as f32) * 104.0).clamp(4.0, 104.0)
                            } else {
                                0.0
                            };
                            let name_for_tip = row.name.clone();
                            let status_text = if row.active {
                                "Активен"
                            } else if row.error.is_some() {
                                "Недоступен"
                            } else if row.selectable {
                                "Выбрать"
                            } else {
                                "—"
                            };
                            let tag = row.tag.clone();
                            let click = cx.listener(
                                move |this: &mut AppCore, _: &ClickEvent, window, cx| {
                                    if row.selectable && !row.active {
                                        this.perform(
                                            UiAction::ProxySelect(tag.clone()),
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            );
                            let key_tag = row.tag.clone();
                            let key = cx.listener(
                                move |this: &mut AppCore, event: &KeyDownEvent, window, cx| {
                                    if !event.is_held
                                        && (event.keystroke.key == "enter"
                                            || event.keystroke.key == "space")
                                    {
                                        this.perform(
                                            UiAction::ProxySelect(key_tag.clone()),
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            );
                            let mut row_el = div()
                                .id(format!("{}-{}", "proxy-row", index))
                                .flex()
                                .items_center()
                                .h(px(48.))
                                .px(px(12.))
                                .border_b_1()
                                .border_color(theme.border().opacity(0.6))
                                .focusable()
                                .tab_stop(true)
                                .role(gpui::Role::Button)
                                .aria_label(format!(
                                    "{} — {}, {}",
                                    row.name, delay_text, status_text
                                ))
                                .when(row.selectable && !row.active, |el| {
                                    el.cursor_pointer().hover(|s| s.bg(theme.hover()))
                                })
                                .on_click(click)
                                .on_key_down(key)
                                .focus(|s| s.border_color(theme.accent()))
                                .focus_visible(|s| s.border_color(theme.accent()));
                            if row.active {
                                row_el = row_el.bg(theme.selection());
                            }
                            row_el = row_el
                                .child(
                                    div()
                                        .w(px(44.))
                                        .font(mono_font())
                                        .text_size(px(12.))
                                        .text_color(theme.text_secondary())
                                        .child(format!("{}", row.index + 1)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .when(row.active, |el| {
                                            el.child(
                                                div()
                                                    .text_color(theme.accent())
                                                    .text_size(px(12.))
                                                    .child("●"),
                                            )
                                        })
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .truncate()
                                                .text_size(px(13.5))
                                                .font_weight(if row.active {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(theme.text())
                                                .child(row.name.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .w(px(190.))
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(108.))
                                                .h(px(6.))
                                                .rounded(px(3.))
                                                .bg(theme.soft())
                                                .when(bar_width > 0.0, |el| {
                                                    el.child(
                                                        div()
                                                            .w(px(bar_width))
                                                            .h(px(6.))
                                                            .rounded(px(3.))
                                                            .bg(delay_color),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .font(mono_font())
                                                .text_size(px(12.))
                                                .text_color(delay_color)
                                                .child(delay_text),
                                        ),
                                )
                                .child(div().w(px(84.)).flex().justify_end().child(
                                    if row.active {
                                        badge("активен", theme.active_soft(), theme.active())
                                    } else {
                                        div()
                                            .text_size(px(12.))
                                            .text_color(theme.text_secondary())
                                            .child(status_text)
                                    },
                                ));
                            if name_for_tip.chars().count() > 40 {
                                row_el = row_el.tooltip(tooltip_only(name_for_tip));
                            }
                            out.push(row_el);
                        }
                        out
                    },
                ),
            )
            .track_scroll(&self.proxies_scroll)
            .flex_1()
            .min_h_0();
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.content())
                    .overflow_hidden()
                    .child(list),
            );
            let _ = max_delay;
        }
        root.into_any_element()
    }

    // --- System proxy -------------------------------------------------------

    fn render_sysproxy(
        &self,
        theme: Theme,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status = &self.state.sysproxy;
        let mut col = div().flex().flex_col().gap_4();
        let mut state_card = card(theme);
        state_card = state_card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(section_title(
                    theme,
                    "Текущее состояние",
                    "Активное состояние системного прокси, прочитанное службой.",
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(action_button(
                            "sysproxy-refresh",
                            "Обновить",
                            UiAction::SysProxyRefresh,
                            ButtonKind::Ghost,
                            self.state.is_pending("load-sysproxy"),
                            theme,
                            cx,
                        ))
                        .child(action_button(
                            "sysproxy-reclaim",
                            "Освободить порт PAC",
                            UiAction::SysProxyReclaimPort,
                            ButtonKind::Secondary,
                            self.state.is_pending("sysproxy-reclaim"),
                            theme,
                            cx,
                        )),
                ),
        );
        if let Some(err) = &self.state.sysproxy_error {
            state_card = state_card.child(
                div()
                    .p(px(10.))
                    .rounded(px(5.))
                    .bg(theme.error_soft())
                    .text_color(theme.error())
                    .text_size(px(12.5))
                    .child(format!(
                        "Не удалось получить состояние системного прокси: {err}"
                    )),
            );
        }
        let kv = |label: &'static str, value: String, color: Rgba| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .flex_1()
                .min_w(px(170.))
                .p(px(10.))
                .rounded(px(5.))
                .bg(theme.soft())
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.text_secondary())
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color)
                        .child(value),
                )
        };
        state_card = state_card.child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(kv(
                    "Активный режим",
                    sysproxy_mode_label_ru(&status.mode).into(),
                    if status.mode == "off" {
                        theme.text_secondary()
                    } else {
                        theme.active()
                    },
                ))
                .child(kv(
                    "Сохранённый режим",
                    sysproxy_mode_label_ru(status.desired_mode()).into(),
                    theme.text(),
                ))
                .child(kv(
                    "PAC-сервер",
                    if status.pac_server_up {
                        "отвечает".into()
                    } else {
                        "не запущен / не отвечает".into()
                    },
                    if status.pac_server_up {
                        theme.active()
                    } else {
                        theme.warning()
                    },
                ))
                .child(kv(
                    "Адрес PAC",
                    if status.pac_url.is_empty() {
                        "—".into()
                    } else {
                        status.pac_url.clone()
                    },
                    theme.text(),
                ))
                .child(kv(
                    "Сетевой сервис",
                    if status.service.is_empty() {
                        "—".into()
                    } else {
                        status.service.clone()
                    },
                    theme.text(),
                ))
                .child(kv(
                    "Правил в списке",
                    status.domain_count.to_string(),
                    theme.text(),
                )),
        );
        if status.is_deferred_activation() {
            state_card = state_card.child(
                div()
                    .p(px(10.))
                    .rounded(px(5.))
                    .bg(theme.warning_soft())
                    .text_color(theme.warning())
                    .text_size(px(12.5))
                    .child(format!(
                        "Прокси остановлен. Сохранённый режим «{}» применится при следующем запуске прокси.",
                        sysproxy_mode_label_ru(status.desired_mode())
                    )),
            );
        }
        col = col.child(state_card);

        // Mode card
        let mut mode_card = card(theme);
        mode_card = mode_card.child(section_title(theme, "Сохранённый режим", "Выберите правило PAC и примените его. Изменение режима не затрагивает редактор правил."));
        let mut mode_buttons = div().flex().flex_wrap().items_center().gap_2();
        for mode in ["off", "exclude", "include"] {
            mode_buttons = mode_buttons.child(action_button(
                format!("sysproxy-mode-{}", mode),
                sysproxy_mode_label_ru(mode),
                UiAction::SysProxyModeDraft(mode.to_string()),
                ButtonKind::Chip(self.state.sysproxy_mode_draft == mode),
                self.state.is_pending("sysproxy-mode"),
                theme,
                cx,
            ));
        }
        mode_buttons = mode_buttons.child(action_button(
            "sysproxy-apply-mode",
            "Применить режим",
            UiAction::SysProxyApplyMode,
            ButtonKind::Primary,
            self.state.is_pending("sysproxy-mode"),
            theme,
            cx,
        ));
        mode_card = mode_card.child(mode_buttons).child(
            div()
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .child("Выкл отключает системный прокси. «Исключение» направляет через прокси всё, кроме списка [direct]. «Включение» направляет только домены из [proxy]. Применение требует прав службы."),
        );
        col = col.child(mode_card);

        // Rules editor card
        let mut rules_card = card(theme);
        rules_card = rules_card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(section_title(theme, "Правила и импорт", "Редактор INI ([settings], [proxy], [direct]), YAML или списка доменов по одному в строке."))
                .child(badge(
                    if self.state.sysproxy_draft_dirty { "есть изменения" } else { "синхронизировано" },
                    if self.state.sysproxy_draft_dirty { theme.warning_soft() } else { theme.soft() },
                    if self.state.sysproxy_draft_dirty { theme.warning() } else { theme.text_secondary() },
                )),
        );
        rules_card = rules_card.child(area_box(
            theme,
            self.area(AreaKey::SysProxyEditor).clone(),
            if narrow { 190. } else { 230. },
            window,
            cx,
        ));
        let mut toolbar = div().flex().flex_wrap().items_center().gap_2();
        toolbar = toolbar
            .child(action_button(
                "sysproxy-validate",
                "Проверить",
                UiAction::SysProxyValidate,
                ButtonKind::Secondary,
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "sysproxy-apply-rules",
                "Применить правила",
                UiAction::SysProxyApplyRules,
                ButtonKind::Primary,
                self.state.is_pending("sysproxy-import"),
                theme,
                cx,
            ))
            .child(action_button(
                "sysproxy-cancel",
                "Отмена",
                UiAction::SysProxyCancel,
                ButtonKind::Ghost,
                !self.state.sysproxy_draft_dirty && !self.state.is_pending("sysproxy-import"),
                theme,
                cx,
            ))
            .child(action_button(
                "sysproxy-reload",
                "Загрузить из службы",
                UiAction::SysProxyRefresh,
                ButtonKind::Ghost,
                self.state.is_pending("load-sysproxy"),
                theme,
                cx,
            ));
        rules_card = rules_card.child(toolbar);
        if let Some(msg) = &self.state.sysproxy_editor_message {
            let is_err = msg.starts_with("Ошибка");
            rules_card = rules_card.child(
                div()
                    .text_size(px(12.5))
                    .text_color(if is_err {
                        theme.error()
                    } else {
                        theme.active()
                    })
                    .child(msg.clone()),
            );
        }
        if let Some(err) = &self.state.sysproxy_config_error {
            rules_card = rules_card.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.error())
                    .child(format!("Текущие правила недоступны: {err}")),
            );
        }
        rules_card = rules_card.child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .child("«Проверить» выполняет локальную структурную проверку. «Применить правила» отправляет текст службе (SYSPROXY-IMPORT); служба проверяет CIDR, режим и применяет PAC. Отмена возвращает загруженный текст."),
        );
        col = col.child(rules_card);

        div()
            .id("sysproxy-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(if narrow { 16. } else { 24. }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .max_w(px(1100.))
                    .w_full()
                    .child(col),
            )
            .into_any_element()
    }

    // --- Connections --------------------------------------------------------

    fn render_connections(
        &mut self,
        theme: Theme,
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = now_unix();
        let mut root = div()
            .flex()
            .flex_row()
            .gap_3()
            .flex_1()
            .min_h_0()
            .p(px(if narrow { 16. } else { 24. }));

        let mut left = div().flex().flex_col().flex_1().min_w_0().gap_3();
        let summary = format!(
            "Активных: {} · приложений: {} · назначений: {}",
            self.state.connections.rows.len(),
            self.state.connections.apps.len(),
            self.state.connections.dests.len()
        );
        left = left.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme.text_secondary())
                        .child(summary),
                )
                .child(action_button(
                    "connections-refresh",
                    "Обновить",
                    UiAction::ConnectionsRefresh,
                    ButtonKind::Secondary,
                    self.state.is_pending("load-connections"),
                    theme,
                    cx,
                )),
        );
        let header = div()
            .flex()
            .items_center()
            .h(px(34.))
            .px(px(10.))
            .rounded(px(5.))
            .bg(theme.soft())
            .border_1()
            .border_color(theme.border())
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_secondary())
            .child(div().w(px(118.)).child("Приложение"))
            .child(div().flex_1().min_w_0().child("Направление"))
            .child(div().w(px(56.)).child("Сеть"))
            .child(div().w(px(106.)).child("Объём"))
            .child(div().w(px(82.)).child("Длительность"))
            .child(div().w(px(76.)).child(""));
        left = left.child(header);
        let filtered_count = self.state.filtered_connections().len();
        if let Some(message) = self.state.connections_empty_message() {
            left = left.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.content())
                    .child(empty_state(
                        theme,
                        if self.state.connections_error.is_some() {
                            "Ошибка соединений"
                        } else {
                            "Соединения отсутствуют"
                        },
                        &message,
                    )),
            );
        } else {
            left = left.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.content())
                    .overflow_hidden()
                    .child(
                        uniform_list(
                            "connection-rows",
                            filtered_count,
                            cx.processor(
                                move |this: &mut AppCore,
                                      range: std::ops::Range<usize>,
                                      _window,
                                      cx| {
                                    let now = now_unix();
                                    let rows: Vec<ConnectionRow> = this
                                        .state
                                        .filtered_connections()
                                        .into_iter()
                                        .cloned()
                                        .collect();
                                    let mut out = Vec::with_capacity(range.len());
                                    for index in range {
                                        let Some(row) = rows.get(index) else { continue };
                                        let row = row.clone();
                                        let row_el = div()
                                            .id(format!("{}-{}", "conn", index))
                                            .flex()
                                            .items_center()
                                            .h(px(44.))
                                            .px(px(10.))
                                            .border_b_1()
                                            .border_color(theme.border().opacity(0.6))
                                            .hover(|s| s.bg(theme.hover()))
                                            .child(
                                                div()
                                                    .w(px(118.))
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_size(px(12.5))
                                                    .text_color(theme.text())
                                                    .child(row.app_or_process()),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(12.5))
                                                            .text_color(theme.text())
                                                            .child(row.destination()),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(11.))
                                                            .text_color(theme.text_secondary())
                                                            .child(if row.rule.is_empty() {
                                                                row.chain_text()
                                                            } else {
                                                                format!(
                                                                    "{} · {}",
                                                                    row.chain_text(),
                                                                    row.rule
                                                                )
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w(px(56.))
                                                    .text_size(px(11.5))
                                                    .text_color(theme.text_secondary())
                                                    .child(row.network.clone()),
                                            )
                                            .child(
                                                div()
                                                    .w(px(106.))
                                                    .font(mono_font())
                                                    .text_size(px(11.5))
                                                    .text_color(theme.text_secondary())
                                                    .child(format!(
                                                        "↑{} ↓{}",
                                                        format_bytes(row.upload),
                                                        format_bytes(row.download)
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .w(px(82.))
                                                    .font(mono_font())
                                                    .text_size(px(11.5))
                                                    .text_color(theme.text_secondary())
                                                    .child(connection_duration(&row.start, now)),
                                            )
                                            .child(div().w(px(76.)).flex().justify_end().child(
                                                action_button(
                                                    format!("conn-close-{}", index),
                                                    "Закрыть",
                                                    UiAction::ConnectionCloseReq(row.id.clone()),
                                                    ButtonKind::Ghost,
                                                    false,
                                                    theme,
                                                    cx,
                                                ),
                                            ));
                                        out.push(row_el);
                                    }
                                    out
                                },
                            ),
                        )
                        .track_scroll(&self.connections_scroll)
                        .flex_1()
                        .min_h_0(),
                    ),
            );
        }
        root = root.child(left);

        // Firewall side panel
        let mut right = div()
            .id("firewall-panel")
            .flex()
            .flex_col()
            .w(px(if narrow { 264. } else { 310. }))
            .flex_shrink_0()
            .gap_2()
            .p(px(14.))
            .rounded(px(6.))
            .bg(theme.content())
            .border_1()
            .border_color(theme.border())
            .overflow_y_scroll();
        right = right.child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text())
                .child("Firewall"),
        ).child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .child("Блокировать или пропускать трафик по домену, CIDR или процессу. Правило применяется службой."),
        );
        let mut action_row = div().flex().items_center().gap_2();
        for action in ["block", "allow"] {
            action_row = action_row.child(action_button(
                format!("fw-action-{}", action),
                if action == "block" {
                    "Блокировать"
                } else {
                    "Разрешить"
                },
                UiAction::FirewallAction(action.to_string()),
                ButtonKind::Chip(self.state.firewall_action == action),
                false,
                theme,
                cx,
            ));
        }
        right = right.child(action_row);
        let mut kind_row = div().flex().items_center().gap_2();
        for (kind, label) in [
            ("domain", "Домен"),
            ("cidr", "CIDR"),
            ("process", "Процесс"),
        ] {
            kind_row = kind_row.child(action_button(
                format!("fw-kind-{}", kind),
                label,
                UiAction::FirewallKind(kind.to_string()),
                ButtonKind::Chip(self.state.firewall_kind == kind),
                false,
                theme,
                cx,
            ));
        }
        right = right.child(kind_row);
        right = right.child(input_box(
            theme,
            self.input(InputKey::FirewallValue).clone(),
            window,
            cx,
        ));
        right = right.child(action_button(
            "fw-add",
            "Добавить правило",
            UiAction::FirewallAdd,
            ButtonKind::Primary,
            self.state.is_pending("firewall-add"),
            theme,
            cx,
        ));
        if let Some(err) = &self.state.firewall_error {
            right = right.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.error())
                    .child(err.clone()),
            );
        }
        right = right.child(
            div()
                .mt(px(4.))
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_secondary())
                .child(format!("Правила ({})", self.state.firewall_rules.len())),
        );
        if self.state.firewall_rules.is_empty() {
            right = right.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_secondary())
                    .child("Правил пока нет."),
            );
        }
        for (idx, rule) in self.state.firewall_rules.iter().enumerate() {
            let destructive = rule.action == "block";
            right = right.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .p(px(8.))
                    .rounded(px(5.))
                    .bg(theme.soft())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if destructive {
                                        theme.error()
                                    } else {
                                        theme.active()
                                    })
                                    .child(if destructive { "block" } else { "allow" }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(theme.text())
                                    .child(rule.match_value().to_string()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.text_secondary())
                                    .child(rule.match_kind().to_string()),
                            ),
                    )
                    .child(action_button(
                        format!("fw-remove-{}", idx),
                        "Удалить",
                        UiAction::FirewallRemoveReq(idx),
                        ButtonKind::Ghost,
                        self.state.is_pending("firewall-remove"),
                        theme,
                        cx,
                    )),
            );
        }
        root = root.child(right);
        let _ = now;
        root.into_any_element()
    }

    // --- Apps ---------------------------------------------------------------

    fn render_apps(
        &mut self,
        theme: Theme,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_3()
            .p(px(if narrow { 16. } else { 24. }));
        // Extension state + launch command
        let (ext_title, ext_detail) = self.state.extension_state_ru();
        let extension_ok = self.state.status.netext_supported && self.state.status.netext_available;
        let mut top = card(theme).gap_2();
        top = top
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text())
                            .child("Системное расширение"),
                    )
                    .child(badge(
                        ext_title,
                        if extension_ok {
                            theme.warning_soft()
                        } else {
                            theme.soft()
                        },
                        if extension_ok {
                            theme.warning()
                        } else {
                            theme.text_secondary()
                        },
                    )),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_secondary())
                    .child(ext_detail),
            );
        let mut launch_row = div().flex().items_center().gap_2();
        launch_row = launch_row
            .child(div().flex_1().min_w_0().child(input_box(
                theme,
                self.input(InputKey::AppCommand).clone(),
                window,
                cx,
            )))
            .child(action_button(
                "app-launch-cmd",
                "Запустить через прокси",
                UiAction::ProcLaunchCommand,
                ButtonKind::Secondary,
                self.state.is_pending("proc-launch"),
                theme,
                cx,
            ));
        top = top.child(launch_row);
        if let Some(err) = &self.state.apps_error {
            top = top.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.error())
                    .child(err.clone()),
            );
        }
        root = root.child(top);

        // Tabs
        let mut tabs = div().flex().items_center().gap_2();
        tabs = tabs
            .child(action_button(
                "apps-tab-running",
                "Запущенные приложения",
                UiAction::AppsTab(AppsTab::Running),
                ButtonKind::Chip(self.apps_tab == AppsTab::Running),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "apps-tab-procs",
                "Процессы",
                UiAction::AppsTab(AppsTab::Processes),
                ButtonKind::Chip(self.apps_tab == AppsTab::Processes),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "apps-tab-saved",
                "Сохранённые",
                UiAction::AppsTab(AppsTab::Saved),
                ButtonKind::Chip(self.apps_tab == AppsTab::Saved),
                false,
                theme,
                cx,
            ))
            .child(div().flex_1())
            .child(action_button(
                "apps-refresh",
                "Обновить",
                UiAction::AppsRefresh,
                ButtonKind::Ghost,
                self.state.is_pending("load-apps"),
                theme,
                cx,
            ));
        root = root.child(tabs);

        match self.apps_tab {
            AppsTab::Running => {
                let count = self.state.filtered_apps().len();
                root = root.child(table_header(
                    theme,
                    &[
                        ("Приложение", 0.30),
                        ("Bundle ID", 0.28),
                        ("PID", 0.12),
                        ("Маршрут", 0.14),
                    ],
                ));
                if count == 0 {
                    root = root.child(container_empty(
                        theme,
                        "Нет запущенных приложений",
                        if self.state.app_search.trim().is_empty() {
                            "Список приложений пуст или ещё загружается. Нажмите «Обновить»."
                        } else {
                            "Ни одно приложение не соответствует поиску."
                        },
                    ));
                } else {
                    root = root.child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.content())
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "apps-running-rows",
                                    count,
                                    cx.processor(
                                        move |this: &mut AppCore,
                                              range: std::ops::Range<usize>,
                                              _window,
                                              cx| {
                                            let apps: Vec<Application> = this
                                                .state
                                                .filtered_apps()
                                                .into_iter()
                                                .cloned()
                                                .collect();
                                            let mut out = Vec::new();
                                            for index in range {
                                                let Some(app) = apps.get(index).cloned() else {
                                                    continue;
                                                };
                                                let routed =
                                                    this.state.routed_apps.contains(&app.bundle_id);
                                                let pids = app
                                                    .pids
                                                    .iter()
                                                    .map(|p| p.to_string())
                                                    .collect::<Vec<_>>()
                                                    .join(", ");
                                                let bundle = app.bundle_id.clone();
                                                let action = action_button(
                                                    format!("app-route-{}", index),
                                                    if routed {
                                                        "Снять правило"
                                                    } else {
                                                        "Через прокси"
                                                    },
                                                    if routed {
                                                        UiAction::AppUnroute(bundle.clone())
                                                    } else {
                                                        UiAction::AppRoute(bundle.clone())
                                                    },
                                                    if routed {
                                                        ButtonKind::Ghost
                                                    } else {
                                                        ButtonKind::Primary
                                                    },
                                                    this.state.is_pending("app-route"),
                                                    theme,
                                                    cx,
                                                );
                                                let launch = action_button(
                                                    format!("app-launch-{}", index),
                                                    "Запустить",
                                                    UiAction::AppLaunch(bundle.clone()),
                                                    ButtonKind::Secondary,
                                                    this.state.is_pending("app-launch"),
                                                    theme,
                                                    cx,
                                                );
                                                out.push(
                                                    div()
                                                        .id(format!("{}-{}", "app-running", index))
                                                        .flex()
                                                        .items_center()
                                                        .h(px(44.))
                                                        .px(px(12.))
                                                        .gap_2()
                                                        .border_b_1()
                                                        .border_color(theme.border().opacity(0.6))
                                                        .child(
                                                            div()
                                                                .w(px(240.))
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(13.))
                                                                .text_color(theme.text())
                                                                .child(app.name.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(11.5))
                                                                .text_color(theme.text_secondary())
                                                                .child(app.bundle_id.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .w(px(90.))
                                                                .font(mono_font())
                                                                .text_size(px(11.5))
                                                                .text_color(theme.text_secondary())
                                                                .child(pids),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_2()
                                                                .when(routed, |el| {
                                                                    el.child(badge(
                                                                        "маршрут",
                                                                        theme.active_soft(),
                                                                        theme.active(),
                                                                    ))
                                                                })
                                                                .child(action)
                                                                .child(launch),
                                                        ),
                                                );
                                            }
                                            out
                                        },
                                    ),
                                )
                                .flex_1()
                                .min_h_0(),
                            ),
                    );
                }
            }
            AppsTab::Processes => {
                let count = self.state.filtered_procs().len();
                root = root.child(table_header(
                    theme,
                    &[
                        ("PID", 0.10),
                        ("Процесс", 0.34),
                        ("Порты", 0.20),
                        ("Действия", 0.36),
                    ],
                ));
                if count == 0 {
                    root = root.child(container_empty(
                        theme,
                        "Нет процессов",
                        if self.state.app_search.trim().is_empty() {
                            "Служба не вернула процессы с сетевыми сокетами."
                        } else {
                            "Ни один процесс не соответствует поиску."
                        },
                    ));
                } else {
                    root = root.child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.content())
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "apps-proc-rows",
                                    count,
                                    cx.processor(
                                        move |this: &mut AppCore,
                                              range: std::ops::Range<usize>,
                                              _window,
                                              cx| {
                                            let procs: Vec<ProcInfo> = this
                                                .state
                                                .filtered_procs()
                                                .into_iter()
                                                .cloned()
                                                .collect();
                                            let mut out = Vec::new();
                                            for index in range {
                                                let Some(proc) = procs.get(index).cloned() else {
                                                    continue;
                                                };
                                                let routed =
                                                    this.state.routed_pids.contains(&proc.pid);
                                                let name = proc.name.clone();
                                                out.push(
                                                    div()
                                                        .id(format!("{}-{}", "proc-row", index))
                                                        .flex()
                                                        .items_center()
                                                        .h(px(44.))
                                                        .px(px(12.))
                                                        .gap_2()
                                                        .border_b_1()
                                                        .border_color(theme.border().opacity(0.6))
                                                        .child(
                                                            div()
                                                                .w(px(78.))
                                                                .font(mono_font())
                                                                .text_size(px(12.))
                                                                .text_color(theme.text_secondary())
                                                                .child(proc.pid.to_string()),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(13.))
                                                                .text_color(theme.text())
                                                                .child(proc.label()),
                                                        )
                                                        .child(
                                                            div()
                                                                .w(px(130.))
                                                                .min_w_0()
                                                                .truncate()
                                                                .font(mono_font())
                                                                .text_size(px(11.5))
                                                                .text_color(theme.text_secondary())
                                                                .child(proc.ports.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_1()
                                                                .child(action_button(
                                                                    format!("proc-route-{}", index),
                                                                    if routed {
                                                                        "Снять"
                                                                    } else {
                                                                        "Маршрут"
                                                                    },
                                                                    if routed {
                                                                        UiAction::ProcUnroute(
                                                                            proc.pid,
                                                                        )
                                                                    } else {
                                                                        UiAction::ProcRoute(
                                                                            proc.pid,
                                                                        )
                                                                    },
                                                                    if routed {
                                                                        ButtonKind::Ghost
                                                                    } else {
                                                                        ButtonKind::Secondary
                                                                    },
                                                                    this.state
                                                                        .is_pending("proc-route"),
                                                                    theme,
                                                                    cx,
                                                                ))
                                                                .child(action_button(
                                                                    format!(
                                                                        "proc-restart-{}",
                                                                        index
                                                                    ),
                                                                    "Перезапуск",
                                                                    UiAction::ProcRestart(proc.pid),
                                                                    ButtonKind::Ghost,
                                                                    this.state
                                                                        .is_pending("proc-restart"),
                                                                    theme,
                                                                    cx,
                                                                ))
                                                                .child(action_button(
                                                                    format!("proc-kill-{}", index),
                                                                    "Завершить",
                                                                    UiAction::ProcKillReq(
                                                                        proc.pid, name,
                                                                    ),
                                                                    ButtonKind::Ghost,
                                                                    this.state
                                                                        .is_pending("proc-kill"),
                                                                    theme,
                                                                    cx,
                                                                )),
                                                        ),
                                                );
                                            }
                                            out
                                        },
                                    ),
                                )
                                .flex_1()
                                .min_h_0(),
                            ),
                    );
                }
            }
            AppsTab::Saved => {
                let count = self.state.filtered_proxied_apps().len();
                root = root.child(table_header(
                    theme,
                    &[
                        ("Приложение", 0.30),
                        ("Bundle ID", 0.30),
                        ("Включено", 0.14),
                        ("Действия", 0.26),
                    ],
                ));
                if count == 0 {
                    root = root.child(container_empty(theme, "Нет сохранённых приложений", "Включите маршрут для запущенного приложения, и оно появится в постоянном списке."));
                } else {
                    root = root.child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.content())
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "apps-saved-rows",
                                    count,
                                    cx.processor(
                                        move |this: &mut AppCore,
                                              range: std::ops::Range<usize>,
                                              _window,
                                              cx| {
                                            let apps: Vec<ProxiedApp> = this
                                                .state
                                                .filtered_proxied_apps()
                                                .into_iter()
                                                .cloned()
                                                .collect();
                                            let mut out = Vec::new();
                                            for index in range {
                                                let Some(app) = apps.get(index).cloned() else {
                                                    continue;
                                                };
                                                let bundle = app.bundle_id.clone();
                                                out.push(
                                                    div()
                                                        .id(format!("{}-{}", "saved-app", index))
                                                        .flex()
                                                        .items_center()
                                                        .h(px(44.))
                                                        .px(px(12.))
                                                        .gap_2()
                                                        .border_b_1()
                                                        .border_color(theme.border().opacity(0.6))
                                                        .child(
                                                            div()
                                                                .w(px(240.))
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(13.))
                                                                .text_color(theme.text())
                                                                .child(app.name.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(11.5))
                                                                .text_color(theme.text_secondary())
                                                                .child(app.bundle_id.clone()),
                                                        )
                                                        .child(
                                                            div().w(px(110.)).child(action_button(
                                                                format!("saved-toggle-{}", index),
                                                                if app.enabled {
                                                                    "Вкл"
                                                                } else {
                                                                    "Выкл"
                                                                },
                                                                UiAction::AppSetEnabled(
                                                                    bundle.clone(),
                                                                    !app.enabled,
                                                                ),
                                                                ButtonKind::Chip(app.enabled),
                                                                this.state
                                                                    .is_pending("app-set-enabled"),
                                                                theme,
                                                                cx,
                                                            )),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_1()
                                                                .when(app.running, |el| {
                                                                    el.child(badge(
                                                                        "запущено",
                                                                        theme.active_soft(),
                                                                        theme.active(),
                                                                    ))
                                                                })
                                                                .child(action_button(
                                                                    format!(
                                                                        "saved-launch-{}",
                                                                        index
                                                                    ),
                                                                    "Запустить",
                                                                    UiAction::AppLaunch(
                                                                        bundle.clone(),
                                                                    ),
                                                                    ButtonKind::Ghost,
                                                                    this.state
                                                                        .is_pending("app-launch"),
                                                                    theme,
                                                                    cx,
                                                                ))
                                                                .child(action_button(
                                                                    format!(
                                                                        "saved-remove-{}",
                                                                        index
                                                                    ),
                                                                    "Удалить",
                                                                    UiAction::AppRemoveReq(
                                                                        bundle.clone(),
                                                                        app.name.clone(),
                                                                    ),
                                                                    ButtonKind::Ghost,
                                                                    this.state
                                                                        .is_pending("app-remove"),
                                                                    theme,
                                                                    cx,
                                                                )),
                                                        ),
                                                );
                                            }
                                            out
                                        },
                                    ),
                                )
                                .flex_1()
                                .min_h_0(),
                            ),
                    );
                }
            }
        }
        root.into_any_element()
    }

    // --- Keys ---------------------------------------------------------------

    fn render_keys(
        &mut self,
        theme: Theme,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_3()
            .p(px(if narrow { 16. } else { 24. }));
        let mut add_card = card(theme).gap_2();
        let mut mode_row = div().flex().items_center().flex_wrap().gap_2();
        mode_row = mode_row.child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text())
                .child("Добавить"),
        );
        for mode in AddKeyMode::ALL {
            mode_row = mode_row.child(action_button(
                format!("key-mode-{}", mode.label_ru()),
                mode.label_ru(),
                UiAction::KeyMode(mode),
                ButtonKind::Chip(self.state.add_key_mode == mode),
                false,
                theme,
                cx,
            ));
        }
        add_card = add_card.child(mode_row);
        match self.state.add_key_mode {
            AddKeyMode::Link => {
                add_card = add_card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(input_box(
                            theme,
                            self.input(InputKey::KeyLink).clone(),
                            window,
                            cx,
                        )))
                        .child(action_button(
                            "key-add-link",
                            "Добавить ключ",
                            UiAction::SubmitAddKey,
                            ButtonKind::Primary,
                            self.state.is_pending("add-key"),
                            theme,
                            cx,
                        )),
                );
                add_card = add_card.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.text_secondary())
                        .child("Поддерживаются vless, vmess, trojan, ss, hysteria/hy2, tuic, anytls. Ссылка маскируется и не записывается в журнал. Два и более ключей образуют группу failover."),
                );
            }
            AddKeyMode::Config => {
                add_card = add_card.child(area_box(
                    theme,
                    self.area(AreaKey::KeyConfig).clone(),
                    82.,
                    window,
                    cx,
                ));
                add_card = add_card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(11.5))
                                .text_color(theme.text_secondary())
                                .child("WireGuard ([Interface] / [Peer]) передаётся службе в base64 и маскируется по умолчанию."),
                        )
                        .child(action_button("key-add-config", "Добавить конфигурацию", UiAction::SubmitAddKey, ButtonKind::Primary, self.state.is_pending("add-config"), theme, cx)),
                );
            }
            AddKeyMode::Subscription => {
                add_card = add_card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(input_box(
                            theme,
                            self.input(InputKey::SubUrl).clone(),
                            window,
                            cx,
                        )))
                        .child(action_button(
                            "key-add-sub",
                            "Добавить подписку",
                            UiAction::SubmitAddKey,
                            ButtonKind::Primary,
                            self.state.is_pending("add-subscription"),
                            theme,
                            cx,
                        )),
                );
                add_card = add_card.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.text_secondary())
                        .child("Подписка периодически обновляется службой. Её серверы нельзя переименовать или удалить по одному — удалите подписку целиком."),
                );
            }
        }
        if let Some(err) = &self.state.keys_error_message {
            add_card = add_card.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.error())
                    .child(err.clone()),
            );
        }
        root = root.child(add_card);

        let mut tabs = div().flex().items_center().gap_2();
        tabs = tabs
            .child(action_button(
                "keys-tab-keys",
                format!("Ключи ({})", self.state.keys.len()),
                UiAction::KeysTab(KeysTab::Keys),
                ButtonKind::Chip(self.keys_tab == KeysTab::Keys),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "keys-tab-subs",
                format!("Подписки ({})", self.state.subscriptions.len()),
                UiAction::KeysTab(KeysTab::Subscriptions),
                ButtonKind::Chip(self.keys_tab == KeysTab::Subscriptions),
                false,
                theme,
                cx,
            ))
            .child(div().flex_1())
            .child(action_button(
                "keys-mask-toggle",
                if self.state.keys_masked {
                    "Показать адреса"
                } else {
                    "Скрыть секреты"
                },
                UiAction::KeyToggleMask,
                ButtonKind::Ghost,
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "keys-refresh",
                "Обновить",
                UiAction::RefreshScreen,
                ButtonKind::Ghost,
                false,
                theme,
                cx,
            ));
        root = root.child(tabs);

        match self.keys_tab {
            KeysTab::Keys => {
                let rows = self.state.filtered_keys();
                root = root.child(table_header(
                    theme,
                    &[
                        ("№", 0.08),
                        ("Протокол", 0.12),
                        ("Ключ (секреты скрыты)", 0.52),
                        ("Действия", 0.28),
                    ],
                ));
                if rows.is_empty() {
                    let msg = if let Some(err) = &self.state.keys_error {
                        format!("Не удалось загрузить ключи: {err}")
                    } else if !self.state.keys_search.trim().is_empty() {
                        "Ни один ключ не соответствует поиску.".into()
                    } else {
                        "Ключей пока нет. Добавьте ссылку, конфигурацию или подписку выше.".into()
                    };
                    root = root.child(container_empty(theme, "Нет ключей", &msg));
                } else {
                    let count = rows.len();
                    root = root.child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.content())
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "key-rows",
                                    count,
                                    cx.processor(
                                        move |this: &mut AppCore,
                                              range: std::ops::Range<usize>,
                                              _window,
                                              cx| {
                                            let rows = this.state.filtered_keys();
                                            let mut out = Vec::new();
                                            for index in range {
                                                let Some(row) = rows.get(index).cloned() else {
                                                    continue;
                                                };
                                                let name = row.name.clone();
                                                let disabled_remove = row.subscription_owned;
                                                out.push(
                                                    div()
                                                        .id(format!("{}-{}", "key-row", index))
                                                        .flex()
                                                        .items_center()
                                                        .h(px(46.))
                                                        .px(px(12.))
                                                        .gap_2()
                                                        .border_b_1()
                                                        .border_color(theme.border().opacity(0.6))
                                                        .child(
                                                            div()
                                                                .w(px(44.))
                                                                .font(mono_font())
                                                                .text_size(px(12.))
                                                                .text_color(theme.text_secondary())
                                                                .child(format!(
                                                                    "{}",
                                                                    row.index + 1
                                                                )),
                                                        )
                                                        .child(div().w(px(92.)).child(badge(
                                                            row.protocol.clone(),
                                                            theme.soft(),
                                                            theme.text_secondary(),
                                                        )))
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .flex_col()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .child(
                                                                    div()
                                                                        .truncate()
                                                                        .text_size(px(13.))
                                                                        .text_color(theme.text())
                                                                        .child(row.display.clone()),
                                                                )
                                                                .when(
                                                                    row.subscription_owned,
                                                                    |el| {
                                                                        el.child(
                                                                    div()
                                                                        .text_size(px(10.5))
                                                                        .text_color(
                                                                            theme.text_secondary(),
                                                                        )
                                                                        .child(
                                                                            "управляется подпиской",
                                                                        ),
                                                                )
                                                                    },
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_1()
                                                                .child(action_button(
                                                                    format!("key-rename-{}", index),
                                                                    "Переименовать",
                                                                    UiAction::KeyRenameReq(
                                                                        row.index, name,
                                                                    ),
                                                                    ButtonKind::Ghost,
                                                                    this.state
                                                                        .is_pending("rename-key"),
                                                                    theme,
                                                                    cx,
                                                                ))
                                                                .child(action_button(
                                                                    format!("key-delete-{}", index),
                                                                    "Удалить",
                                                                    UiAction::KeyDeleteReq(
                                                                        row.index,
                                                                    ),
                                                                    ButtonKind::Ghost,
                                                                    this.state
                                                                        .is_pending("remove-key")
                                                                        || disabled_remove,
                                                                    theme,
                                                                    cx,
                                                                )),
                                                        ),
                                                );
                                            }
                                            out
                                        },
                                    ),
                                )
                                .track_scroll(&self.keys_scroll)
                                .flex_1()
                                .min_h_0(),
                            ),
                    );
                }
            }
            KeysTab::Subscriptions => {
                let sub_bar = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.text_secondary())
                            .child(format!(
                                "Загружено подписок: {}",
                                self.state.subscriptions.len()
                            )),
                    )
                    .child(div().flex_1())
                    .child(action_button(
                        "subs-update",
                        "Обновить подписки",
                        UiAction::SubsUpdate,
                        ButtonKind::Secondary,
                        self.state.is_pending("update-subscriptions"),
                        theme,
                        cx,
                    ));
                root = root.child(sub_bar);
                if let Some(err) = &self.state.subs_error {
                    root = root.child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.error())
                            .child(format!("Подписки: {err}")),
                    );
                }
                if self.state.subscriptions.is_empty() {
                    root = root.child(container_empty(theme, "Подписок нет", "Добавьте URL подписки во вкладке «Подписка» выше. Серверы подписки обновляются автоматически."));
                } else {
                    let count = self.state.subscriptions.len();
                    let now = now_unix();
                    root = root.child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.content())
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "subscription-rows",
                                    count,
                                    cx.processor(move |this: &mut AppCore, range: std::ops::Range<usize>, _window, cx| {
                                        let subs = this.state.subscriptions.clone();
                                        let mut out = Vec::new();
                                        for index in range {
                                            let Some(sub) = subs.get(index).cloned() else { continue };
                                            let label = sub.label();
                                            let usage = if sub.meta.total > 0 || sub.meta.upload > 0 || sub.meta.download > 0 {
                                                let used = sub.meta.upload + sub.meta.download;
                                                if sub.meta.total > 0 {
                                                    format!("Использовано {} из {}", format_bytes(used), format_bytes(sub.meta.total))
                                                } else {
                                                    format!("Использовано {}", format_bytes(used))
                                                }
                                            } else {
                                                "Лимиты не сообщены".into()
                                            };
                                            let last_update = if sub.is_never_updated() {
                                                "ещё не обновлялась".into()
                                            } else {
                                                format!("обновлена {}", format_relative_time(&sub.last_update, now))
                                            };
                                            let url = sub.url.clone();
                                            let label2 = label.clone();
                                            out.push(
                                                div()
                                                    .id(format!("{}-{}", "subscription", index))
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    .px(px(14.))
                                                    .py(px(10.))
                                                    .border_b_1()
                                                    .border_color(theme.border().opacity(0.6))
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap_2()
                                                            .child(div().flex_1().min_w_0().truncate().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(theme.text()).child(label.clone()))
                                                            .child(badge(format!("{} серверов", sub.links.len()), theme.soft(), theme.text_secondary()))
                                                            .child(action_button(
                                                                format!("sub-delete-{}", index),
                                                                "Удалить",
                                                                UiAction::SubDeleteReq(url, label2),
                                                                ButtonKind::Ghost,
                                                                this.state.is_pending("remove-subscription"),
                                                                theme,
                                                                cx,
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .flex_wrap()
                                                            .gap_3()
                                                            .text_size(px(11.5))
                                                            .text_color(theme.text_secondary())
                                                            .child(div().font(mono_font()).child(mask_subscription_url(&sub.url)))
                                                            .child(last_update)
                                                            .child(usage),
                                                    )
                                                    .when(!sub.last_error.is_empty(), |el| {
                                                        el.child(
                                                            div()
                                                                .text_size(px(11.5))
                                                                .text_color(theme.error())
                                                                .child(format!("Последнее обновление не удалось: {}", sub.last_error)),
                                                        )
                                                    }),
                                            );
                                        }
                                        out
                                    }),
                                )
                                .track_scroll(&self.subscriptions_scroll)
                                .flex_1()
                                .min_h_0(),
                            ),
                    );
                }
            }
        }
        root.into_any_element()
    }

    // --- Logs ---------------------------------------------------------------

    fn render_logs(&mut self, theme: Theme, narrow: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_3()
            .p(px(if narrow { 16. } else { 24. }));
        let mut toolbar = div().flex().items_center().flex_wrap().gap_2();
        toolbar = toolbar
            .child(action_button(
                "logs-pause",
                if self.state.logs_paused {
                    "Продолжить"
                } else {
                    "Пауза"
                },
                UiAction::LogsPauseToggle,
                ButtonKind::Chip(self.state.logs_paused),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "logs-follow",
                if self.state.log_follow {
                    "Следовать за новыми"
                } else {
                    "Не следовать"
                },
                UiAction::LogsFollowToggle,
                ButtonKind::Chip(self.state.log_follow),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "logs-newest",
                if self.state.new_logs_count > 0 {
                    format!("К новым (+{})", self.state.new_logs_count)
                } else {
                    "К новым".into()
                },
                UiAction::LogsJumpNewest,
                ButtonKind::Secondary,
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "logs-copy",
                "Копировать очищенный текст",
                UiAction::LogsCopy,
                ButtonKind::Secondary,
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "logs-refresh",
                "Обновить",
                UiAction::LogsRefresh,
                ButtonKind::Ghost,
                self.state.is_pending("load-logs"),
                theme,
                cx,
            ));
        root = root.child(toolbar);
        let mut levels = div().flex().items_center().gap_2();
        levels = levels.child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .child("Уровень:"),
        );
        for level in LogLevelFilter::ALL {
            levels = levels.child(action_button(
                format!("log-level-{}", level.label_ru()),
                level.label_ru(),
                UiAction::LogLevel(level),
                ButtonKind::Chip(self.state.log_level == level),
                false,
                theme,
                cx,
            ));
        }
        if self.state.logs_paused {
            levels = levels.child(badge(
                "поток приостановлен",
                theme.warning_soft(),
                theme.warning(),
            ));
        }
        root = root.child(levels);
        if let Some(err) = &self.state.log_error {
            root = root.child(
                div()
                    .p(px(8.))
                    .rounded(px(4.))
                    .bg(theme.error_soft())
                    .text_color(theme.error())
                    .text_size(px(12.))
                    .child(format!("Часть журнала недоступна: {err}")),
            );
        }
        let logs = self.state.filtered_logs();
        let count = logs.len();
        if count == 0 {
            let (title, msg) = if self.state.logs_paused {
                (
                    "Журнал на паузе",
                    "Новые записи не добавляются, пока вы не нажмёте «Продолжить».",
                )
            } else if !self.state.logs_loaded() {
                ("Загрузка журнала…", "Ожидаем ответ службы и файл журнала.")
            } else if !self.state.log_search.trim().is_empty()
                || self.state.log_level != LogLevelFilter::All
            {
                (
                    "Нет подходящих записей",
                    "Измените строку поиска или фильтр уровня.",
                )
            } else {
                (
                    "Журнал пуст",
                    "Служба пока не передала события, а файл журнала не содержит строк.",
                )
            };
            root = root.child(container_empty(theme, title, msg));
        } else {
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.content())
                    .overflow_hidden()
                    .child(
                        uniform_list(
                            "log-rows",
                            count,
                            cx.processor(
                                move |this: &mut AppCore,
                                      range: std::ops::Range<usize>,
                                      _window,
                                      _cx| {
                                    let logs = this.state.filtered_logs();
                                    let mut out = Vec::new();
                                    for index in range {
                                        let Some(entry) = logs.get(index) else {
                                            continue;
                                        };
                                        let color = match entry.level.as_str() {
                                            "error" => theme.error(),
                                            "warn" => theme.warning(),
                                            _ => theme.text(),
                                        };
                                        out.push(
                                            div()
                                                .id(format!("{}-{}", "log-row", index))
                                                .flex()
                                                .items_start()
                                                .gap_2()
                                                .h(px(24.))
                                                .px(px(10.))
                                                .border_b_1()
                                                .border_color(theme.border().opacity(0.35))
                                                .font(mono_font())
                                                .text_size(px(11.5))
                                                .line_height(px(17.))
                                                .text_color(color)
                                                .child(
                                                    div()
                                                        .w(px(140.))
                                                        .flex_shrink_0()
                                                        .truncate()
                                                        .text_color(theme.text_secondary())
                                                        .child(entry.source.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(54.))
                                                        .flex_shrink_0()
                                                        .text_color(color)
                                                        .child(entry.level.to_uppercase()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .child(entry.text.clone()),
                                                ),
                                        );
                                    }
                                    out
                                },
                            ),
                        )
                        .track_scroll(&self.logs_scroll)
                        .flex_1()
                        .min_h_0(),
                    ),
            );
        }
        root.into_any_element()
    }

    // --- Settings -----------------------------------------------------------

    fn render_settings(
        &self,
        theme: Theme,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut col = div().flex().flex_col().gap_4();
        let mut card_width = div().flex().flex_col().gap_4().max_w(px(1040.)).w_full();

        // Appearance
        let mut appearance = card(theme);
        appearance = appearance.child(section_title(
            theme,
            "Оформление",
            "Тема применяется без перезапуска. Системная следует настройке ОС.",
        ));
        let mut theme_row = div().flex().items_center().gap_2();
        for pref in ThemePref::ALL {
            theme_row = theme_row.child(action_button(
                format!("theme-{}", pref.label_ru()),
                pref.label_ru(),
                UiAction::Theme(pref),
                ButtonKind::Chip(self.state.prefs.theme == pref),
                false,
                theme,
                cx,
            ));
        }
        appearance = appearance.child(theme_row);
        let mut opacity_row = div().flex().items_center().flex_wrap().gap_2();
        opacity_row = opacity_row
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child("Прозрачность панелей:"),
            )
            .child(action_button(
                "opacity-minus",
                "−",
                UiAction::OpacityDelta(-5),
                ButtonKind::Secondary,
                self.state.prefs.opacity <= 80,
                theme,
                cx,
            ))
            .child(
                div()
                    .w(px(56.))
                    .flex()
                    .justify_center()
                    .font(mono_font())
                    .text_size(px(13.))
                    .text_color(theme.text())
                    .child(format!("{}%", self.state.prefs.opacity)),
            )
            .child(action_button(
                "opacity-plus",
                "+",
                UiAction::OpacityDelta(5),
                ButtonKind::Secondary,
                self.state.prefs.opacity >= 100,
                theme,
                cx,
            ));
        for preset in [80, 85, 92, 100] {
            opacity_row = opacity_row.child(action_button(
                format!("opacity-preset-{}", preset),
                format!("{preset}%"),
                UiAction::OpacityPreset(preset),
                ButtonKind::Chip(self.state.prefs.opacity == preset),
                false,
                theme,
                cx,
            ));
        }
        appearance = appearance.child(opacity_row).child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .child(if self.solid {
                    "Сейчас используется сплошной фон: системный запрет прозрачности, отсутствие композитора или переменная SINGCTL_UI_SOLID=1."
                } else {
                    "Панели навигации и заголовка полупрозрачны (80–100%). Таблицы, текст, фокус и диалоги всегда непрозрачны."
                }),
        );
        col = col.child(appearance);

        // Service & general
        let mut service = card(theme);
        service = service.child(section_title(theme, "Служба и запуск", "Стартовый режим сохраняется службой. Подтверждение VPN и пункт меню — локальные настройки интерфейса."));
        let mut start_row = div().flex().items_center().flex_wrap().gap_2();
        start_row = start_row.child(
            div()
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .child("Стартовый режим службы:"),
        );
        for mode in ["off", "proxy", "vpn"] {
            start_row = start_row.child(action_button(
                format!("autostart-mode-{}", mode),
                mode_label_ru(mode),
                UiAction::AutostartMode(mode.to_string()),
                ButtonKind::Chip(self.state.settings_draft.autostart_mode == mode),
                false,
                theme,
                cx,
            ));
        }
        service = service.child(start_row);
        let mut pref_row = div().flex().items_center().flex_wrap().gap_2();
        pref_row = pref_row
            .child(action_button(
                "pref-menubar",
                if self.state.prefs.show_menu_bar {
                    "Пункт в строке меню: включён"
                } else {
                    "Пункт в строке меню: выключен"
                },
                UiAction::ToggleMenuBar,
                ButtonKind::Chip(self.state.prefs.show_menu_bar),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "pref-confirm-vpn",
                if self.state.prefs.confirm_before_vpn {
                    "Подтверждать VPN: да"
                } else {
                    "Подтверждать VPN: нет"
                },
                UiAction::ToggleConfirmVpn,
                ButtonKind::Chip(self.state.prefs.confirm_before_vpn),
                false,
                theme,
                cx,
            ));
        service = service.child(pref_row);
        if let Some(err) = &self.tray_error {
            service = service.child(div().text_size(px(12.)).text_color(theme.warning()).child(format!("Трей недоступен: {err}. Закрытие окна завершит приложение, служба продолжит работу.")));
        }
        service = service.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(action_button("settings-stop-service", "Остановить службу…", UiAction::StopService, ButtonKind::Danger, !self.state.daemon_connected, theme, cx))
                .child(div().text_size(px(11.5)).text_color(theme.text_secondary()).child("Ключи и профили сохраняются, маршруты и системный прокси освобождаются.")),
        );
        col = col.child(service);

        // Network & routing
        let mut net = card(theme);
        net = net.child(section_title(
            theme,
            "Сеть и маршрутизация",
            "Изменения применяются к работающей службе после нажатия «Сохранить».",
        ));
        let mut socks_row = div().flex().items_center().gap_3().child(
            div()
                .w(px(180.))
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .child("Порт SOCKS"),
        );
        socks_row = socks_row.child(div().w(px(150.)).child(input_box(
            theme,
            self.input(InputKey::SettingsSocksPort).clone(),
            window,
            cx,
        )));
        net = net.child(socks_row);
        let clash_row = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(action_button(
                "settings-clash",
                if self.state.settings_draft.clash_enabled {
                    "Clash API: включён"
                } else {
                    "Clash API: выключен"
                },
                UiAction::SettingsToggleClash,
                ButtonKind::Chip(self.state.settings_draft.clash_enabled),
                false,
                theme,
                cx,
            ))
            .child(div().w(px(220.)).child(input_box(
                theme,
                self.input(InputKey::SettingsClashAddr).clone(),
                window,
                cx,
            )));
        net = net.child(clash_row);
        let mut urltest_url_row = div().flex().items_center().gap_3().child(
            div()
                .w(px(180.))
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .child("URLTest URL"),
        );
        urltest_url_row = urltest_url_row.child(div().flex_1().min_w_0().child(input_box(
            theme,
            self.input(InputKey::SettingsUrlTest).clone(),
            window,
            cx,
        )));
        net = net.child(urltest_url_row);
        let mut urltest_row = div().flex().items_center().flex_wrap().gap_3();
        urltest_row = urltest_row
            .child(
                div()
                    .w(px(180.))
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child("Интервал URLTest"),
            )
            .child(div().w(px(120.)).child(input_box(
                theme,
                self.input(InputKey::SettingsInterval).clone(),
                window,
                cx,
            )))
            .child(
                div()
                    .w(px(140.))
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child("Допуск переключения, мс"),
            )
            .child(div().w(px(120.)).child(input_box(
                theme,
                self.input(InputKey::SettingsTolerance).clone(),
                window,
                cx,
            )));
        net = net.child(urltest_row);
        let mut toggles = div().flex().items_center().flex_wrap().gap_2();
        toggles = toggles
            .child(action_button(
                "settings-save-profile",
                if self.state.settings_draft.save_profile {
                    "Сохранять профиль: да"
                } else {
                    "Сохранять профиль: нет"
                },
                UiAction::SettingsToggleSaveProfile,
                ButtonKind::Chip(self.state.settings_draft.save_profile),
                false,
                theme,
                cx,
            ))
            .child(action_button(
                "settings-vpn-fail-closed",
                if self.state.settings_draft.vpn_fail_closed.unwrap_or(false) {
                    "Защита при потере VPN: включена"
                } else {
                    "Защита при потере VPN: выключена"
                },
                UiAction::SettingsToggleVpnFailClosed,
                ButtonKind::Chip(self.state.settings_draft.vpn_fail_closed.unwrap_or(false)),
                false,
                theme,
                cx,
            ));
        net = net.child(toggles);
        net = net.child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_secondary())
                .whitespace_normal()
                .child("Защита при потере VPN — опциональная попытка блокировки (best effort): перехватываются только пакеты, попавшие в аварийный TUN. Она не гарантирует защиту всего трафика и DNS и прекращается при завершении процесса Singctl."),
        );
        if let Some(err) = &self.state.settings_error {
            net = net.child(
                div()
                    .p(px(8.))
                    .rounded(px(4.))
                    .bg(theme.error_soft())
                    .text_color(theme.error())
                    .text_size(px(12.))
                    .child(err.clone()),
            );
        }
        if self.state.settings_dirty {
            net = net.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(action_button(
                        "settings-save",
                        "Сохранить",
                        UiAction::SettingsApply,
                        ButtonKind::Primary,
                        self.state.is_pending("save-settings"),
                        theme,
                        cx,
                    ))
                    .child(action_button(
                        "settings-revert",
                        "Отменить изменения",
                        UiAction::SettingsRevert,
                        ButtonKind::Ghost,
                        self.state.is_pending("save-settings"),
                        theme,
                        cx,
                    )),
            );
        }
        col = col.child(net);

        // Updates
        let mut updates = card(theme);
        updates = updates.child(section_title(theme, "Обновления", "Проверка не устанавливает обновление. Установка начинается только после подтверждения конкретной версии в отдельном окне."));
        let current_version = self
            .state
            .update_last_check
            .as_ref()
            .map(|c| c.current.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| crate::VERSION.to_string());
        let mut update_row = div().flex().items_center().flex_wrap().gap_3();
        update_row = update_row
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme.text())
                    .child(format!(
                        "Текущая версия: {current_version} ({})",
                        if crate::VERSION.contains("dev") {
                            "разработка"
                        } else {
                            "стабильная"
                        }
                    )),
            )
            .child(action_button(
                "settings-update-check",
                "Проверить сейчас",
                UiAction::UpdateCheckManual,
                ButtonKind::Secondary,
                self.state.is_pending("update-check")
                    || matches!(
                        self.state.update_dialog().map(|d| &d.phase),
                        Some(UpdatePhase::Installing)
                    ),
                theme,
                cx,
            ));
        updates = updates.child(update_row);
        if let Some(text) = &self.state.update_result_text {
            updates = updates.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child(text.clone()),
            );
        }
        if let Some(err) = &self.state.update_error {
            updates = updates.child(
                div()
                    .p(px(8.))
                    .rounded(px(4.))
                    .bg(theme.error_soft())
                    .text_color(theme.error())
                    .text_size(px(12.))
                    .child(err.clone()),
            );
        }
        if let Some(offer) = self
            .state
            .update_last_check
            .as_ref()
            .filter(|c| c.status == "available")
        {
            let mut row = div().flex().items_center().flex_wrap().gap_2();
            row = row.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.text())
                    .child(format!(
                        "Доступна версия {} · {}",
                        offer.version,
                        format_bytes(offer.size as i64)
                    )),
            );
            row = row.child(action_button(
                "settings-update-open-url",
                "Открыть страницу релиза",
                UiAction::UpdateOpenUrl,
                ButtonKind::Ghost,
                offer.url.is_empty(),
                theme,
                cx,
            ));
            row = row.child(action_button(
                "settings-update-copy-url",
                "Копировать ссылку",
                UiAction::UpdateCopyUrl,
                ButtonKind::Ghost,
                offer.url.is_empty(),
                theme,
                cx,
            ));
            updates = updates.child(row);
        }
        col = col.child(updates);

        // About
        let about = card(theme)
            .child(section_title(
                theme,
                "О программе",
                "Singctl Desktop · GPUI",
            ))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child(format!(
                        "Версия {} · {} · Rust edition 2024",
                        crate::VERSION,
                        std::env::consts::OS
                    )),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.text_secondary())
                    .child(match &self.config_dir {
                        Some(dir) => format!("Каталог конфигурации: {}", dir.display()),
                        None if self.preview => {
                            "Режим предпросмотра: файлы и сокет не используются.".into()
                        }
                        None => "Каталог конфигурации недоступен.".into(),
                    }),
            );
        col = col.child(about);

        card_width = card_width.child(col);
        div()
            .id("settings-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(if narrow { 16. } else { 24. }))
            .child(card_width)
            .into_any_element()
    }

    // --- Dialogs ------------------------------------------------------------

    pub(crate) fn render_dialog(&self, theme: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.state.dialog.as_ref()?;
        let content: AnyElement = match dialog {
            Dialog::Update(dialog) => self.render_update_dialog(dialog, theme, cx),
            Dialog::Confirm(confirm) => self.render_confirm_dialog(confirm, theme, cx),
            Dialog::RenameKey { index, .. } => self.render_rename_dialog(*index, theme, cx),
        };
        Some(
            div()
                .id("modal-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x05070A99))
                .occlude()
                .child(content)
                .into_any_element(),
        )
    }

    fn render_update_dialog(
        &self,
        dialog: &UpdateDialogState,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let offer = &dialog.offer;
        let mut panel = div()
            .id("update-dialog")
            .flex()
            .flex_col()
            .gap_3()
            .w(px(400.))
            .max_w_full()
            .p(px(20.))
            .rounded(px(6.))
            .bg(theme.content())
            .border_1()
            .border_color(theme.border())
            .role(gpui::Role::Dialog)
            .aria_label("Доступна новая версия Singctl");
        let installing = matches!(dialog.phase, UpdatePhase::Installing);
        let mut title_row = div().flex().items_center().gap_2().child(
            div()
                .flex_1()
                .text_size(px(17.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text())
                .child("Доступна новая версия Singctl"),
        );
        if !installing {
            title_row = title_row.child(action_button(
                "update-close-x",
                "×",
                UiAction::UpdateLater,
                ButtonKind::Ghost,
                false,
                theme,
                cx,
            ));
        }
        panel = panel.child(title_row);
        let current = if offer.current.is_empty() {
            crate::VERSION
        } else {
            &offer.current
        };
        panel = panel.child(
            div()
                .font(mono_font())
                .text_size(px(12.5))
                .text_color(theme.text_secondary())
                .child(format!(
                    "{} → {} · {}",
                    current,
                    offer.version,
                    format_bytes(offer.size as i64)
                )),
        );
        if !offer.notes.is_empty() {
            panel = panel.child(
                div()
                    .id("update-notes")
                    .max_h(px(96.))
                    .overflow_y_scroll()
                    .text_size(px(12.5))
                    .text_color(theme.text())
                    .whitespace_normal()
                    .child(offer.notes.clone()),
            );
        }
        if !offer.url.is_empty() {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(theme.accent())
                            .truncate()
                            .child(offer.url.clone()),
                    )
                    .child(action_button(
                        "update-open-url",
                        "Открыть",
                        UiAction::UpdateOpenUrl,
                        ButtonKind::Ghost,
                        false,
                        theme,
                        cx,
                    ))
                    .child(action_button(
                        "update-copy-url",
                        "Копировать ссылку",
                        UiAction::UpdateCopyUrl,
                        ButtonKind::Ghost,
                        false,
                        theme,
                        cx,
                    )),
            );
        }
        panel = panel.child(
            div()
                .p(px(10.))
                .rounded(px(5.))
                .bg(theme.warning_soft())
                .text_color(theme.warning())
                .text_size(px(12.))
                .whitespace_normal()
                .child("Во время перезапуска подключение может прерваться. Настройки и ключи сохранятся."),
        );
        match &dialog.phase {
            UpdatePhase::Consent => {
                let mut install = action_button(
                    "update-install",
                    "Обновить и перезапустить",
                    UiAction::UpdateInstall,
                    ButtonKind::Primary,
                    false,
                    theme,
                    cx,
                )
                .w_full();
                if dialog.focus == UpdateFocus::Install {
                    install = install.border_color(theme.accent()).border_2();
                }
                let mut later = action_button(
                    "update-later",
                    "Позже",
                    UiAction::UpdateLater,
                    ButtonKind::Secondary,
                    false,
                    theme,
                    cx,
                )
                .flex_1();
                if dialog.focus == UpdateFocus::Later {
                    later = later.border_color(theme.accent()).border_2();
                }
                let mut skip = action_button(
                    "update-skip",
                    "Пропустить версию",
                    UiAction::UpdateSkip,
                    ButtonKind::Ghost,
                    false,
                    theme,
                    cx,
                )
                .flex_1();
                if dialog.focus == UpdateFocus::Skip {
                    skip = skip.border_color(theme.accent()).border_2();
                }
                // Compact 400 px layout: primary action gets its own row;
                // secondary choices share the second row.
                panel = panel
                    .child(div().flex().w_full().child(install))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .w_full()
                            .child(later)
                            .child(skip),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_secondary())
                            .child("Esc или «×» отложат предложение на 24 часа. Enter подтверждает выбранную кнопку; безопасный фокус — «Позже»."),
                    );
            }
            UpdatePhase::Installing => {
                let stage = dialog.progress.stage;
                let cancel_available = stage.cancel_allowed() && !dialog.cancel_requested;
                let cancel_label = if dialog.cancel_requested {
                    if stage.cancel_allowed() {
                        "Отмена…"
                    } else {
                        "Отмена недоступна"
                    }
                } else if stage.cancel_allowed() {
                    "Отменить установку"
                } else {
                    "Отмена недоступна"
                };
                let mut progress_box = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .w_full()
                    .p(px(10.))
                    .rounded(px(5.))
                    .bg(theme.soft());
                progress_box = progress_box.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text())
                                .child(stage.label_ru()),
                        )
                        .when_some(dialog.progress.progress_text_ru(), |el, text| {
                            el.child(
                                div()
                                    .font(mono_font())
                                    .text_size(px(11.))
                                    .text_color(theme.text_secondary())
                                    .child(text),
                            )
                        }),
                );
                if let Some(fraction) = dialog.progress.fraction() {
                    let fraction = fraction.clamp(0.0, 1.0);
                    progress_box = progress_box.child(
                        div()
                            .relative()
                            .w_full()
                            .h(px(6.))
                            .rounded(px(3.))
                            .overflow_hidden()
                            .bg(theme.border().opacity(0.7))
                            .child(
                                div()
                                    .h(px(6.))
                                    .w(relative(fraction))
                                    .rounded(px(3.))
                                    .bg(theme.accent()),
                            ),
                    );
                } else if matches!(stage, UpdateStage::Downloading) {
                    progress_box = progress_box.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text_secondary())
                            .child("Ожидаем данные о размере загрузки…"),
                    );
                }
                panel = panel.child(progress_box);
                let mut cancel = action_button(
                    "update-cancel",
                    cancel_label,
                    UiAction::UpdateCancel,
                    ButtonKind::Secondary,
                    !cancel_available,
                    theme,
                    cx,
                )
                .w_full();
                if dialog.focus == UpdateFocus::Cancel && cancel_available {
                    cancel = cancel.border_color(theme.accent()).border_2();
                }
                panel = panel.child(div().w_full().child(cancel));
                let status = if dialog.cancel_requested {
                    if stage.cancel_allowed() {
                        "Запрос отмены отправлен. Дождитесь ответа службы обновления."
                    } else {
                        "Отмена запоздала: замена уже началась, установка продолжится."
                    }
                } else if stage.cancel_allowed() {
                    "Отмену можно запросить до начала замены файлов. Закрытие окна заблокировано до завершения операции."
                } else {
                    "Отмена недоступна: замена уже началась. Дождитесь проверки и перезапуска."
                };
                panel = panel.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.text_secondary())
                        .child(status),
                );
            }
            UpdatePhase::Installed(message) => {
                panel = panel.child(
                    div()
                        .p(px(10.))
                        .rounded(px(5.))
                        .bg(theme.active_soft())
                        .text_color(theme.active())
                        .text_size(px(12.5))
                        .child(message.clone()),
                );
                panel = panel.child(action_button(
                    "update-installed-close",
                    "Закрыть",
                    UiAction::UpdateLater,
                    ButtonKind::Primary,
                    false,
                    theme,
                    cx,
                ));
            }
            UpdatePhase::InstalledNotRestarted(message) => {
                panel = panel.child(
                    div()
                        .p(px(10.))
                        .rounded(px(5.))
                        .bg(theme.warning_soft())
                        .text_color(theme.warning())
                        .text_size(px(12.5))
                        .child(message.clone()),
                );
                panel = panel.child(action_button(
                    "update-installed-not-restarted-close",
                    "Закрыть",
                    UiAction::UpdateLater,
                    ButtonKind::Primary,
                    false,
                    theme,
                    cx,
                ));
            }
            UpdatePhase::Error(message) | UpdatePhase::Cancelled(message) => {
                let cancelled = matches!(&dialog.phase, UpdatePhase::Cancelled(_));
                let (bg, fg) = if cancelled {
                    (theme.warning_soft(), theme.warning())
                } else {
                    (theme.error_soft(), theme.error())
                };
                panel = panel.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p(px(10.))
                        .rounded(px(5.))
                        .bg(bg)
                        .text_color(fg)
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if cancelled {
                                    "Установка отменена"
                                } else {
                                    "Ошибка установки"
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .whitespace_normal()
                                .child(message.clone()),
                        ),
                );
                let mut retry = action_button(
                    "update-retry",
                    "Повторить",
                    UiAction::UpdateInstall,
                    ButtonKind::Primary,
                    false,
                    theme,
                    cx,
                )
                .flex_1();
                if dialog.focus == UpdateFocus::Retry {
                    retry = retry.border_color(theme.accent()).border_2();
                }
                let mut later = action_button(
                    "update-error-later",
                    "Позже",
                    UiAction::UpdateLater,
                    ButtonKind::Secondary,
                    false,
                    theme,
                    cx,
                )
                .flex_1();
                if dialog.focus == UpdateFocus::Later {
                    later = later.border_color(theme.accent()).border_2();
                }
                panel = panel.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .child(retry)
                        .child(later),
                );
            }
        }
        // Note: Esc/Enter/Tab are handled globally by AppCore.
        let _ = cx;
        panel.into_any_element()
    }

    fn render_confirm_dialog(
        &self,
        confirm: &ConfirmDialog,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut panel = div()
            .id("confirm-dialog")
            .flex()
            .flex_col()
            .gap_3()
            .w(px(400.))
            .max_w_full()
            .p(px(20.))
            .rounded(px(6.))
            .bg(theme.content())
            .border_1()
            .border_color(theme.border())
            .role(gpui::Role::AlertDialog)
            .aria_label(confirm.title.clone());
        panel = panel
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text())
                    .child(confirm.title.clone()),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme.text_secondary())
                    .whitespace_normal()
                    .child(confirm.message.clone()),
            );
        let mut buttons = div().flex().items_center().gap_2().child(action_button(
            "confirm-cancel",
            "Отмена",
            UiAction::DialogCancel,
            if confirm.confirm_focused {
                ButtonKind::Secondary
            } else {
                ButtonKind::Primary
            },
            false,
            theme,
            cx,
        ));
        let confirm_kind = if confirm.destructive {
            ButtonKind::Danger
        } else {
            ButtonKind::Primary
        };
        let confirm_button = action_button(
            "confirm-accept",
            confirm.confirm_label.clone(),
            UiAction::DialogAccept,
            confirm_kind,
            false,
            theme,
            cx,
        );
        let confirm_button = if confirm.confirm_focused {
            confirm_button.border_color(theme.accent()).border_2()
        } else {
            confirm_button
        };
        buttons = buttons.child(confirm_button);
        panel = panel.child(buttons).child(
            div()
                .text_size(px(11.))
                .text_color(theme.text_secondary())
                .child("По умолчанию фокус на «Отмене». Tab переключает кнопки, Esc закрывает без действия."),
        );
        panel.into_any_element()
    }

    fn render_rename_dialog(
        &self,
        index: usize,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut panel = div()
            .id("update-dialog")
            .flex()
            .flex_col()
            .gap_3()
            .w(px(400.))
            .max_w_full()
            .p(px(20.))
            .rounded(px(6.))
            .bg(theme.content())
            .border_1()
            .border_color(theme.border())
            .role(gpui::Role::Dialog)
            .aria_label("Переименовать ключ");
        panel = panel
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text())
                    .child(format!("Переименовать ключ №{}", index + 1)),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.text_secondary())
                    .child(
                        "Новое название отображается только в интерфейсе и не меняет секрет ключа.",
                    ),
            );
        // Focused input wrapper; use the current window is unavailable here, so
        // the accent border is shown statically for the active dialog field.
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .h(px(36.))
                .w_full()
                .px(px(10.))
                .rounded(px(5.))
                .bg(theme.soft())
                .border_1()
                .border_color(theme.accent())
                .text_color(theme.text())
                .text_size(px(13.))
                .child(self.input(InputKey::RenameKey).clone()),
        );
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(action_button(
                    "rename-cancel",
                    "Отмена",
                    UiAction::RenameCancel,
                    ButtonKind::Secondary,
                    false,
                    theme,
                    cx,
                ))
                .child(action_button(
                    "rename-save",
                    "Сохранить",
                    UiAction::RenameSubmit,
                    ButtonKind::Primary,
                    self.state.is_pending("rename-key"),
                    theme,
                    cx,
                )),
        );
        panel.into_any_element()
    }
}

fn table_header(theme: Theme, columns: &[(&'static str, f32)]) -> Div {
    let mut row = div()
        .flex()
        .items_center()
        .h(px(34.))
        .px(px(12.))
        .rounded(px(5.))
        .bg(theme.soft())
        .border_1()
        .border_color(theme.border())
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_secondary());
    for (label, _) in columns {
        row = row.child(div().flex_1().min_w_0().child(*label));
    }
    row
}

fn container_empty(theme: Theme, title: &str, text: &str) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border())
        .bg(theme.content())
        .child(empty_state(theme, title, text))
}
