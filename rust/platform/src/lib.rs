//! Native macOS/Linux OS integration for the Rust `singctl` executable.
//!
//! The crate is a standalone Cargo package (no workspace). Its central entry
//! point is [`handle`], which implements the raw 1.17 control payloads for
//! `SYSPROXY-*`, `PROC-*` and `APP-*` without adding control-socket framing:
//!
//! ```no_run
//! let reply = singctl_platform::handle(
//!     "SYSPROXY-CONFIG",
//!     "",
//!     std::path::Path::new("/tmp/singctl-config"),
//! )?;
//! # Ok::<(), String>(())
//! ```
//!
//! Additional documented APIs cover TUN VPN safe restoration, DNS rollback,
//! network-change detection, user startup and the reversible staged installer:
//!
//! * [`sysproxy`] — PAC generation/server, system proxy manager, macOS
//!   `networksetup` and Linux GNOME `gsettings` backends, ownership journal.
//! * [`process`] — process enumeration (macOS `lsof`/`ps`, Linux `/proc`),
//!   proxy-env/Chromium launch fallback, persistent app store and routing.
//! * [`neetext`] — macOS `NETransparentProxyProvider` extension status/config
//!   contract (App Group `config.json`, bundle IDs) with fail-closed statuses.
//! * [`dns`] — journaled DNS override/restore with readback verification and
//!   refusal to overwrite external changes.
//! * [`netstate`] / [`netmon`] — passive interface/route/TUN classification,
//!   strict orphan cleanup, and network-change/wake polling reset plans.
//! * [`vpn`] — TUN VPN preflight, safe cleanup, DNS coordination, network
//!   change hook and 1.17-compatible 3s/2-check fail-closed loss detector.
//! * [`startup`] — per-user launchd LaunchAgent / systemd --user unit.
//! * [`installer`] — reversible staged `.app` / Linux desktop installer with
//!   checksum verification, journal, crash recovery and ownership-checked
//!   uninstall.
//!
//! Parameters that take OS actions are always injected behind traits and can
//! be replaced by mocks; tests in this crate use temporary roots and never
//! touch real network, DNS, proxy, process or startup state.

pub mod dns;
pub mod files;
pub mod installer;
pub mod macos_native;
pub mod neetext;
pub mod netext_core;
pub mod netext_provider;
pub mod netmon;
pub mod netstate;
pub mod osrun;
pub mod platform;
pub mod process;
pub mod startup;
pub mod sysproxy;
pub mod vpn;

pub use platform::{
    Platform, PlatformDeps, PlatformShutdownReport, default_platform, handle, handle_with,
};
