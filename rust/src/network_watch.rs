//! OS network-change / wake watcher for the service.
//!
//! Uses the platform crate's snapshot monitor (read-only interface/route
//! queries) and feeds changes into the engine's network generation API plus
//! the proxy/URLTest reset path. Tests disable the watcher via
//! `SINGCTL_DISABLE_NETWORK_WATCH=1` so they never invoke real OS commands.

use std::sync::Arc;
use tokio::sync::watch;

use crate::service::Service;

pub const DISABLE_ENV: &str = "SINGCTL_DISABLE_NETWORK_WATCH";

#[cfg(feature = "platform")]
fn disabled() -> bool {
    std::env::var(DISABLE_ENV).ok().as_deref() == Some("1")
}

/// Spawn the background watcher. Returns `None` when the platform feature is
/// unavailable or the watcher is explicitly disabled for hermetic tests.
pub fn spawn(
    svc: Arc<Service>,
    mut shutdown: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    #[cfg(feature = "platform")]
    {
        use std::sync::Mutex;
        use std::time::Duration;

        use singctl_platform::netmon::NetworkMonitor;
        use singctl_platform::netstate::{CommandNetworkSource, TargetOs};
        use singctl_platform::osrun::{CommandRunner, SystemRunner};

        if disabled() {
            return None;
        }
        let os = match TargetOs::current() {
            Ok(os) => os,
            Err(e) => {
                svc.logger
                    .warn(&format!("network watcher unavailable: {}", e));
                return None;
            }
        };
        let runner: Arc<dyn CommandRunner> = Arc::new(SystemRunner::new());
        let source = Arc::new(CommandNetworkSource::new(runner, os));
        let monitor = Arc::new(Mutex::new(NetworkMonitor::new(source)));
        let handle = tokio::spawn(async move {
            let mut last_err: Option<String> = None;
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { break; }
                        continue;
                    }
                }
                let m = monitor.clone();
                let poll = tokio::task::spawn_blocking(move || {
                    let mut guard = m.lock().unwrap_or_else(|e| e.into_inner());
                    guard.poll()
                })
                .await;
                match poll {
                    Ok(Ok(Some(change))) => {
                        last_err = None;
                        let reason = change.kind_name();
                        svc.logger.info(&format!(
                            "network change detected ({}): resetting connections/probes (previous iface {}, current iface {})",
                            reason, change.previous.default_iface, change.current.default_iface
                        ));
                        if change.plan.reset_connections {
                            svc.handle_network_change(reason);
                        }
                    }
                    Ok(Ok(None)) => {
                        last_err = None;
                    }
                    Ok(Err(e)) => {
                        if last_err.as_deref() != Some(e.as_str()) {
                            svc.logger
                                .warn(&format!("network watcher snapshot failed: {}", e));
                            last_err = Some(e);
                        }
                    }
                    Err(e) => {
                        let msg = format!("network watcher task error: {}", e);
                        if last_err.as_deref() != Some(msg.as_str()) {
                            svc.logger.warn(&msg);
                            last_err = Some(msg);
                        }
                    }
                }
            }
        });
        Some(handle)
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = (&svc, &mut shutdown);
        None
    }
}
