//! Consent-based, signed self-update subsystem for `singctl`.
//!
//! This crate is a standalone package (no Cargo workspace). The `singctl`
//! binary calls [`run`] for `singctl update ...`; the GUI and service worker can
//! call [`run_with`] or the lower-level [`check_command`]/[`install_confirmed`]
//! APIs with the production [`RuntimeOptions::production`] configuration.

pub mod archive;
pub mod error;
pub mod github;
pub mod http;
pub mod install;
pub mod manifest;
pub mod platform;
pub mod reply;
pub mod runtime;
pub mod sign;
pub mod state;
pub mod updater;

use std::sync::Arc;

pub use error::{Result, UpdateError};
pub use github::{CheckOutcome, Offer, Policy, ReleaseInfo};
pub use manifest::{Artifact, Manifest, Target, VerifiedManifest};
pub use reply::{ActionResult, CheckReply};
pub use runtime::{RuntimeOptions, TestFaults, TrustKeySpec, UpdateProgress};
pub use updater::run_with;

/// Execute `singctl update <args>` using production trust settings: the
/// Ed25519 public key embedded at build time, real webpki TLS roots, GitHub's
/// fixed endpoints and the current executable as the installation target.
/// Runtime environment variables cannot replace the trusted key or endpoints.
pub fn run(args: &[String]) -> i32 {
    run_with(args, RuntimeOptions::production())
}

/// Check for an update.
pub fn check(options: RuntimeOptions, auto: bool) -> CheckReply {
    match runtime::Ctx::build(options) {
        Ok(ctx) => updater::check_command(&ctx, auto),
        Err(err) => CheckReply::error(
            option_env!("SINGCTL_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            err.0,
        ),
    }
}

/// Perform an explicitly confirmed installation. No download or execution
/// happens without a token matching the pending verified offer.
pub fn install(options: RuntimeOptions, confirm_token: &str) -> ActionResult {
    match runtime::Ctx::build(options) {
        Ok(ctx) => install::install_confirmed(&ctx, confirm_token),
        Err(err) => ActionResult::error(err.0),
    }
}

/// Postpone the pending offer for 24 hours.
pub fn later(options: RuntimeOptions, token: &str) -> ActionResult {
    match runtime::Ctx::build(options) {
        Ok(ctx) => updater::later_for_api(&ctx, token),
        Err(err) => ActionResult::error(err.0),
    }
}

/// Skip the pending version (manual checks can review it again).
pub fn skip(options: RuntimeOptions, token: &str) -> ActionResult {
    match runtime::Ctx::build(options) {
        Ok(ctx) => updater::skip_for_api(&ctx, token),
        Err(err) => ActionResult::error(err.0),
    }
}

/// Full production configuration with an explicit trusted key for embedding
/// builds that manage their own compile-time key. Not used by `run`.
pub fn production_options_with_key(key: sign::TrustedKey) -> RuntimeOptions {
    let mut options = RuntimeOptions::production();
    options.trust_key = TrustKeySpec::Explicit(key);
    options
}

/// Helper for GUI/service workers that want a cancellation flag.
pub fn new_cancel_flag() -> Arc<std::sync::atomic::AtomicBool> {
    Arc::new(std::sync::atomic::AtomicBool::new(false))
}
