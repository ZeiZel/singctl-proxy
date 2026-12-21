//! Runtime configuration, clock/sleep injectability and command context.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdateError};
use crate::github::Policy;
use crate::http::{HttpsClient, TlsRoots};
use crate::manifest::{Target, host_target, normalize_version};
use crate::platform::{RealMacSignatureVerifier, RealSpaceProbe, SignatureVerifier, SpaceProbe};
use crate::sign::{TrustedKey, trusted_key_from_build};
use crate::state::{UpdatePaths, resolve_config_dir_from_env};

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum TrustKeySpec {
    /// Public key embedded at build time via `SINGCTL_UPDATE_PUBLIC_KEY`.
    /// This is the only mode used by the `singctl update` CLI entry point.
    Compiled,
    /// Explicit key for embedding/tests. Runtime environment cannot select
    /// this through the CLI.
    Explicit(TrustedKey),
}

#[derive(Debug, Clone, Default)]
pub struct TestFaults {
    /// Test-only: stop immediately after replacing the installation, leaving
    /// the operation journal in place to exercise crash recovery.
    pub crash_after_replace: bool,
}

/// Progress event for the GUI/worker. Messages never contain keys, profile
/// contents or signature material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProgress {
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub downloaded: Option<u64>,
    #[serde(default)]
    pub total: Option<u64>,
}

#[derive(Clone)]
pub struct RuntimeOptions {
    /// Override config directory (production resolves SINGCTL_CONFIG_DIR/HOME).
    pub state_dir: Option<PathBuf>,
    /// Override installation target (app bundle root or binary path); used by
    /// the isolated test root and embedding callers. `None` uses current_exe.
    pub install_target: Option<PathBuf>,
    /// Override host target (tests only; CLI always uses the real host).
    pub target: Option<Target>,
    pub trust_key: TrustKeySpec,
    pub policy: Policy,
    pub tls_roots: TlsRoots,
    pub now_unix: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub sleep: Option<Arc<dyn Fn(Duration) + Send + Sync>>,
    pub space_probe: Option<Arc<dyn SpaceProbe>>,
    pub signature_verifier: Option<Arc<dyn SignatureVerifier>>,
    pub current_version: Option<String>,
    pub jitter_override: Option<i64>,
    pub progress: Option<Arc<dyn Fn(UpdateProgress) + Send + Sync>>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub test_faults: TestFaults,
    pub service_timeout: Duration,
    pub service_command_timeout: Duration,
    pub binary_check_timeout: Duration,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self::production()
    }
}

impl RuntimeOptions {
    pub fn production() -> Self {
        Self {
            state_dir: None,
            install_target: None,
            target: None,
            trust_key: TrustKeySpec::Compiled,
            policy: Policy::production(),
            tls_roots: TlsRoots::Webpki,
            now_unix: None,
            sleep: None,
            space_probe: None,
            signature_verifier: None,
            current_version: None,
            jitter_override: None,
            progress: None,
            cancel: None,
            test_faults: TestFaults::default(),
            service_timeout: Duration::from_secs(10),
            service_command_timeout: Duration::from_secs(5),
            binary_check_timeout: Duration::from_secs(5),
        }
    }
}

pub(crate) struct Ctx {
    pub opts: RuntimeOptions,
    pub paths: UpdatePaths,
    pub config_dir: PathBuf,
    pub target: Target,
    pub current_label: String,
    pub current_version: Version,
    pub key: Result<TrustedKey>,
    pub client: Result<HttpsClient>,
    pub space: Arc<dyn SpaceProbe>,
    pub verifier: Arc<dyn SignatureVerifier>,
}

impl Ctx {
    pub fn build(opts: RuntimeOptions) -> Result<Self> {
        let config_dir = match &opts.state_dir {
            Some(path) => path.clone(),
            None => resolve_config_dir_from_env()?,
        };
        let paths = UpdatePaths::new(config_dir.clone());
        paths.ensure()?;
        let target = match &opts.target {
            Some(target) => target.clone(),
            None => host_target()?,
        };
        target.validate()?;
        let current_label = match &opts.current_version {
            Some(v) => v.clone(),
            None => option_env!("SINGCTL_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_string(),
        };
        let current_version = normalize_version(&current_label).map_err(|e| {
            UpdateError::new(format!(
                "installed singctl version {:?} is not valid SemVer: {}",
                current_label, e.0
            ))
        })?;
        let key = match &opts.trust_key {
            TrustKeySpec::Compiled => {
                trusted_key_from_build(option_env!("SINGCTL_UPDATE_PUBLIC_KEY"))
            }
            TrustKeySpec::Explicit(key) => Ok(key.clone()),
        };
        let client = HttpsClient::new(
            &opts.tls_roots,
            opts.policy.connect_timeout,
            opts.policy.request_timeout,
            opts.policy.max_redirects,
        );
        let space: Arc<dyn SpaceProbe> = opts
            .space_probe
            .clone()
            .unwrap_or_else(|| Arc::new(RealSpaceProbe));
        let verifier: Arc<dyn SignatureVerifier> = opts
            .signature_verifier
            .clone()
            .unwrap_or_else(|| Arc::new(RealMacSignatureVerifier));
        Ok(Self {
            opts,
            paths,
            config_dir,
            target,
            current_label,
            current_version,
            key,
            client,
            space,
            verifier,
        })
    }

    pub fn now(&self) -> i64 {
        match &self.opts.now_unix {
            Some(clock) => clock(),
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        }
    }

    pub fn sleep(&self, duration: Duration) {
        match &self.opts.sleep {
            Some(sleep) => sleep(duration),
            None => {
                if !duration.is_zero() {
                    std::thread::sleep(duration);
                }
            }
        }
    }

    pub fn cancel_requested(&self) -> bool {
        self.opts
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    }

    pub fn progress(
        &self,
        stage: &str,
        message: &str,
        downloaded: Option<u64>,
        total: Option<u64>,
    ) {
        if let Some(callback) = &self.opts.progress {
            callback(UpdateProgress {
                stage: stage.to_string(),
                message: message.to_string(),
                downloaded,
                total,
            });
        }
    }
}
