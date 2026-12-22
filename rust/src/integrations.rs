use std::path::Path;

#[cfg(feature = "platform")]
mod platform_cache {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock};

    use singctl_platform::Platform;

    static PLATFORMS: OnceLock<Mutex<HashMap<PathBuf, Arc<Platform>>>> = OnceLock::new();

    /// One Platform instance per config directory, shared by control-verb
    /// dispatch and daemon lifecycle hooks (sysproxy startup restore, mode
    /// suspend/resume, shutdown restore).
    pub fn get(config_dir: &Path) -> Result<Arc<Platform>, String> {
        let key = config_dir.to_path_buf();
        let reg = PLATFORMS.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let guard = reg.lock().unwrap();
            if let Some(p) = guard.get(&key) {
                return Ok(p.clone());
            }
        }
        let platform = Arc::new(singctl_platform::default_platform(config_dir)?);
        let mut guard = reg.lock().unwrap();
        Ok(guard.entry(key).or_insert(platform).clone())
    }
}

/// Dispatch platform-owned verbs (SYSPROXY-*, PROC-*, APP-*). The reply is the
/// exact unframed payload produced by singctl-platform (or its explicit
/// error); without the `platform` feature the operation fails with a precise
/// build error rather than pretending success.
pub fn platform_handle(verb: &str, arg: &str, config_dir: &Path) -> Result<String, String> {
    #[cfg(feature = "platform")]
    {
        platform_cache::get(config_dir)?.handle(verb, arg)
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = (verb, arg, config_dir);
        Err(format!(
            "{} is unavailable: this build does not link the singctl-platform crate (rebuild with --features platform)",
            verb
        ))
    }
}

/// Daemon startup hook: restore persisted system-proxy intent (and crash
/// ownership journal) before serving. Best-effort at caller level; returns the
/// exact platform error when restore fails.
pub fn platform_startup_restore(config_dir: &Path) -> Result<bool, String> {
    #[cfg(feature = "platform")]
    {
        platform_cache::get(config_dir)?.restore_sysproxy_on_startup()
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = config_dir;
        Ok(false)
    }
}

#[cfg(feature = "platform")]
pub fn platform_vpn_controller(
    config_dir: &Path,
) -> Result<std::sync::Arc<singctl_platform::vpn::VpnOsController>, String> {
    let platform = platform_cache::get(config_dir)?;
    platform
        .vpn_controller()
        .cloned()
        .ok_or_else(|| "platform VPN controller is unavailable in this build".to_string())
}

pub fn platform_sysproxy_resume(config_dir: &Path) -> Result<(), String> {
    #[cfg(feature = "platform")]
    {
        platform_cache::get(config_dir)?.sysproxy().resume()
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = config_dir;
        Ok(())
    }
}

pub fn platform_sysproxy_suspend(config_dir: &Path) -> Result<(), String> {
    #[cfg(feature = "platform")]
    {
        platform_cache::get(config_dir)?.sysproxy().suspend()
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = config_dir;
        Ok(())
    }
}

pub fn platform_shutdown_restore(config_dir: &Path) -> Vec<String> {
    #[cfg(feature = "platform")]
    {
        match platform_cache::get(config_dir) {
            Ok(p) => p.shutdown_restore().errors,
            Err(e) => vec![e],
        }
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = config_dir;
        Vec::new()
    }
}

pub fn ui_available() -> bool {
    cfg!(feature = "ui")
}

pub fn run_ui() -> i32 {
    #[cfg(feature = "ui")]
    {
        singctl_ui::run();
        0
    }
    #[cfg(not(feature = "ui"))]
    {
        eprintln!(
            "error: gui is unavailable: this build does not link the singctl-ui crate (rebuild with --features ui)"
        );
        1
    }
}

pub fn run_update(args: &[String]) -> i32 {
    #[cfg(feature = "update")]
    {
        singctl_update::run(args)
    }
    #[cfg(not(feature = "update"))]
    {
        let _ = args;
        eprintln!(
            "error: update is unavailable: this build does not link the singctl-update crate (rebuild with --features update)"
        );
        1
    }
}

pub fn trigger_auto_update_check(config_dir: &Path) {
    #[cfg(feature = "update")]
    {
        if std::env::var("SINGCTL_DISABLE_UPDATE_CHECK")
            .ok()
            .as_deref()
            == Some("1")
        {
            return;
        }
        let state_dir = config_dir.to_path_buf();
        std::thread::spawn(move || {
            // Service-initiated scheduled check only; never installs and uses
            // the library API so the reply is never printed to stdout/stderr
            // (which may be redirected to the CLI pipe or singbox.log). The
            // backend caches the offer state for the UI without leaking it
            // into logs.
            let mut options = singctl_update::RuntimeOptions::production();
            options.state_dir = Some(state_dir);
            let _reply = singctl_update::check(options, true);
        });
    }
    #[cfg(not(feature = "update"))]
    {
        let _ = config_dir;
    }
}
