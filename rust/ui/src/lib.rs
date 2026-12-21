//! Singctl desktop UI library.
//!
//! The public entry point is [`run`], invoked by the `singctl gui` command.
//! The crate keeps the model, control-socket worker and update command bridge
//! independent from GPUI so state and actions can be tested without a display.

pub mod backend;
pub mod control;
mod gpui_app;
mod input;
pub mod model;
pub mod prefs;
pub mod theme;
mod tray;
pub mod types;
pub mod update;
mod views;

pub const VERSION: &str = "1.18.0-dev.0";

/// Periodic auto-update tick. The update backend owns the real 24h throttle
/// and jittered schedule; the UI simply asks it periodically.
pub const AUTO_UPDATE_TICK_MS: u64 = 60 * 60 * 1000;

pub fn run() {
    gpui_app::run_app();
}
