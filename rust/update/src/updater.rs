//! Update check scheduling, deferral/skip handling and CLI dispatch.

use crate::github::{
    CheckOutcome, Offer, build_offer, fetch_latest_release, fetch_verified_manifest,
};
use crate::install::{install_confirmed, recover_pending};
use crate::manifest::normalize_version;
use crate::reply::{ActionResult, CheckReply};
use crate::runtime::{Ctx, RuntimeOptions};
use crate::state::{
    UpdateLock, UpdateState, cleanup_stale_temp_files, next_auto_time_after_success,
};

fn normalize_skipped(skipped: &str, offer_version: &str) -> bool {
    match (normalize_version(skipped), normalize_version(offer_version)) {
        (Ok(a), Ok(b)) => a == b,
        _ => skipped == offer_version,
    }
}

fn with_note(message: String, note: &Option<String>) -> String {
    if let Some(note) = note {
        format!("{note}. {message}")
    } else {
        message
    }
}

fn cached_offer_usable(state: &UpdateState, now: i64) -> Option<&Offer> {
    let offer = state.offer.as_ref()?;
    if now >= offer.expires_at_unix {
        return None;
    }
    if state
        .skipped_version
        .as_deref()
        .is_some_and(|s| normalize_skipped(s, &offer.version))
    {
        return None;
    }
    if state.deferred_until.is_some_and(|until| now < until) {
        return None;
    }
    Some(offer)
}

pub(crate) fn check_command(ctx: &Ctx, auto: bool) -> CheckReply {
    let current = ctx.current_label.clone();
    let _lock = match UpdateLock::try_acquire(&ctx.paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            if auto {
                return CheckReply::deferred(
                    &current,
                    None,
                    "",
                    "another update check is already in progress",
                );
            }
            return CheckReply::error(
                &current,
                "another update check or installation is already in progress",
            );
        }
        Err(err) => return CheckReply::error(&current, err.0),
    };
    let note = match recover_pending(ctx) {
        Ok(note) => note,
        Err(err) => {
            return CheckReply::error(
                &current,
                format!(
                    "could not recover a previously interrupted update: {}",
                    err.0
                ),
            );
        }
    };
    cleanup_stale_temp_files(&ctx.paths);
    let mut state = match UpdateState::load(&ctx.paths) {
        Ok(state) => state,
        Err(err) => return CheckReply::error(&current, with_note(err.0, &note)),
    };
    let now = ctx.now();

    if auto {
        if let Some(until) = state.backoff_until {
            if now < until {
                let base = state.backoff_message.clone().unwrap_or_else(|| {
                    "automatic update checks are temporarily paused".to_string()
                });
                let message = format!("{base}; retry after {until}");
                if let Some(offer) = cached_offer_usable(&state, now) {
                    return CheckReply::deferred(
                        &current,
                        Some(offer),
                        "",
                        with_note(message, &note),
                    );
                }
                let hint = state.skipped_version.clone().unwrap_or_default();
                return CheckReply::deferred(&current, None, &hint, with_note(message, &note));
            }
        }
        if let Some(next) = state.next_auto_check_at {
            if now < next {
                if let Some(offer) = cached_offer_usable(&state, now) {
                    let mut reply = CheckReply::available(offer);
                    reply.message = with_note(
                        format!(
                            "singctl {} is available (cached offer); confirm to install",
                            offer.version
                        ),
                        &note,
                    );
                    return reply;
                }
                if state.offer.is_some() && state.deferred_until.is_some_and(|until| now < until) {
                    return CheckReply::deferred(
                        &current,
                        state.offer.as_ref(),
                        "",
                        with_note(
                            format!(
                                "update postponed until {}; next automatic check is scheduled for {next}",
                                state.deferred_until.unwrap_or(next)
                            ),
                            &note,
                        ),
                    );
                }
                if let Some(skipped) = &state.skipped_version {
                    if state
                        .offer
                        .as_ref()
                        .is_some_and(|o| normalize_skipped(skipped, &o.version))
                        || state.offer.is_none()
                    {
                        return CheckReply::deferred(
                            &current,
                            None,
                            skipped,
                            with_note(
                                format!(
                                    "version {skipped} is skipped; run a manual check to review it again"
                                ),
                                &note,
                            ),
                        );
                    }
                }
                return CheckReply::deferred(
                    &current,
                    None,
                    "",
                    with_note(
                        format!("next automatic update check is scheduled for {next}"),
                        &note,
                    ),
                );
            }
        }
    }

    let key = match &ctx.key {
        Ok(key) => key.clone(),
        Err(err) => return CheckReply::error(&current, with_note(err.0.clone(), &note)),
    };
    let client = match &ctx.client {
        Ok(client) => client,
        Err(err) => return CheckReply::error(&current, with_note(err.0.clone(), &note)),
    };

    let etag = if state.cached_release.is_some() {
        state.etag.as_deref()
    } else {
        None
    };
    let fetched = match fetch_latest_release(client, &ctx.opts.policy, etag, now, &|d| ctx.sleep(d))
    {
        Ok(f) => f,
        Err(err) => {
            state.last_check_at = Some(now);
            if let Some(retry_after) = err.retry_after {
                let secs = retry_after.as_secs() as i64;
                state.backoff_until = Some(now + secs);
                state.backoff_message = Some(err.message.clone());
                if auto {
                    state.next_auto_check_at = Some(now + secs);
                }
                let _ = state.save(&ctx.paths);
                let message = with_note(err.message, &note);
                if auto {
                    if let Some(offer) = cached_offer_usable(&state, now) {
                        return CheckReply::deferred(&current, Some(offer), "", message);
                    }
                    return CheckReply::deferred(&current, None, "", message);
                }
                return CheckReply::error(&current, message);
            }
            if auto {
                state.next_auto_check_at = Some(now + ctx.opts.policy.auto_error_retry_secs);
            }
            let _ = state.save(&ctx.paths);
            return CheckReply::error_with_offer(
                &current,
                state.offer.as_ref(),
                with_note(format!("update check failed: {}", err.message), &note),
            );
        }
    };

    let release = if fetched.not_modified {
        match state.cached_release.clone() {
            Some(release) => release,
            None => {
                return CheckReply::error(
                    &current,
                    with_note(
                        "GitHub API returned 304 Not Modified but no cached release metadata exists".to_string(),
                        &note,
                    ),
                );
            }
        }
    } else {
        state.cached_release = Some(fetched.release.clone());
        state.etag = fetched.etag.clone();
        fetched.release.clone()
    };
    state.last_check_at = Some(now);
    state.backoff_until = None;
    state.backoff_message = None;
    match next_auto_time_after_success(now, &ctx.opts.policy, ctx.opts.jitter_override) {
        Ok(next) => state.next_auto_check_at = Some(next),
        Err(err) => {
            state.next_auto_check_at = Some(now + ctx.opts.policy.auto_error_retry_secs);
            let _ = state.save(&ctx.paths);
            return CheckReply::error(&current, with_note(err.0, &note));
        }
    }

    let finish_current = |mut state: UpdateState, message: String| -> CheckReply {
        state.offer = None;
        state.offer_checked_at = None;
        state.deferred_until = None;
        if let Some(skipped) = state.skipped_version.clone() {
            if let Ok(skipped_v) = normalize_version(&skipped) {
                if skipped_v <= ctx.current_version {
                    state.skipped_version = None;
                }
            }
        }
        let _ = state.save(&ctx.paths);
        CheckReply::current(&current, with_note(message, &note))
    };

    if release.draft {
        return finish_current(
            state.clone(),
            format!(
                "latest GitHub release {} is a draft and is ignored",
                release.tag
            ),
        );
    }
    if release.prerelease {
        return finish_current(
            state.clone(),
            format!(
                "latest GitHub release {} is marked prerelease and is ignored",
                release.tag
            ),
        );
    }
    let remote_version = match normalize_version(&release.version) {
        Ok(v) => v,
        Err(err) => {
            state.offer = None;
            let _ = state.save(&ctx.paths);
            return CheckReply::error(&current, with_note(err.0, &note));
        }
    };
    if !remote_version.pre.is_empty() {
        return finish_current(
            state.clone(),
            format!(
                "latest GitHub release {} is a prerelease and is ignored",
                release.tag
            ),
        );
    }
    if remote_version <= ctx.current_version {
        return finish_current(state.clone(), format!("singctl {current} is up to date"));
    }

    let verified = match fetch_verified_manifest(client, &ctx.opts.policy, &release, &key, now) {
        Ok(verified) => verified,
        Err(err) => {
            state.offer = None;
            state.offer_checked_at = None;
            if auto {
                state.next_auto_check_at = Some(now + ctx.opts.policy.auto_error_retry_secs);
            }
            let _ = state.save(&ctx.paths);
            return CheckReply::error(&current, with_note(err.0, &note));
        }
    };
    match build_offer(
        &release,
        &verified,
        &ctx.target,
        &ctx.current_version,
        &ctx.opts.policy,
    ) {
        Ok(CheckOutcome::Available(offer)) => {
            if auto {
                if let Some(until) = state.deferred_until {
                    if now < until {
                        state.offer = Some(offer.clone());
                        state.offer_checked_at = Some(now);
                        let _ = state.save(&ctx.paths);
                        return CheckReply::deferred(
                            &current,
                            Some(&offer),
                            "",
                            with_note(
                                format!(
                                    "update postponed until {until}; choose Install to apply the confirmed offer"
                                ),
                                &note,
                            ),
                        );
                    }
                }
                if state
                    .skipped_version
                    .as_deref()
                    .is_some_and(|s| normalize_skipped(s, &offer.version))
                {
                    state.offer = None;
                    state.offer_checked_at = None;
                    let _ = state.save(&ctx.paths);
                    return CheckReply::deferred(
                        &current,
                        None,
                        &offer.version,
                        with_note(
                            format!(
                                "version {} is skipped; run a manual check to review it again",
                                offer.version
                            ),
                            &note,
                        ),
                    );
                }
                if state.deferred_until.is_some_and(|until| until <= now) {
                    state.deferred_until = None;
                }
                state.offer = Some(offer.clone());
                state.offer_checked_at = Some(now);
                let _ = state.save(&ctx.paths);
                let mut reply = CheckReply::available(&offer);
                reply.message = with_note(reply.message, &note);
                return reply;
            }
            // Manual check: shows the offer even if it was postponed or
            // skipped, and lifts this version's skip marker.
            state.deferred_until = None;
            if state
                .skipped_version
                .as_deref()
                .is_some_and(|s| normalize_skipped(s, &offer.version))
            {
                state.skipped_version = None;
            }
            state.offer = Some(offer.clone());
            state.offer_checked_at = Some(now);
            let _ = state.save(&ctx.paths);
            let mut reply = CheckReply::available(&offer);
            reply.message = with_note(reply.message, &note);
            reply
        }
        Ok(CheckOutcome::Current { .. }) => {
            finish_current(state.clone(), format!("singctl {current} is up to date"))
        }
        Ok(CheckOutcome::Ignored { reason }) => finish_current(state.clone(), reason),
        Err(err) => {
            state.offer = None;
            state.offer_checked_at = None;
            if auto {
                state.next_auto_check_at = Some(now + ctx.opts.policy.auto_error_retry_secs);
            }
            let _ = state.save(&ctx.paths);
            CheckReply::error(&current, with_note(err.0, &note))
        }
    }
}

pub(crate) fn later_for_api(ctx: &Ctx, token: &str) -> ActionResult {
    later_command(ctx, token)
}
pub(crate) fn skip_for_api(ctx: &Ctx, token: &str) -> ActionResult {
    skip_command(ctx, token)
}

fn later_command(ctx: &Ctx, token: &str) -> ActionResult {
    let _lock = match UpdateLock::try_acquire(&ctx.paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return ActionResult::error(
                "another update check or installation is already in progress",
            );
        }
        Err(err) => return ActionResult::error(format!("could not lock update state: {}", err.0)),
    };
    if let Err(err) = recover_pending(ctx) {
        return ActionResult::error(format!(
            "could not recover a previously interrupted update: {}",
            err.0
        ));
    }
    let mut state = match UpdateState::load(&ctx.paths) {
        Ok(state) => state,
        Err(err) => return ActionResult::error(err.0),
    };
    let Some(offer) = state.offer.clone() else {
        return ActionResult::error("no pending update offer to postpone");
    };
    if offer.token != token {
        return ActionResult::error("confirmation token does not match the pending update offer");
    }
    let now = ctx.now();
    let until = now + ctx.opts.policy.defer_secs;
    state.deferred_until = Some(until);
    if let Some(next) = state.next_auto_check_at {
        if next < until {
            state.next_auto_check_at = Some(until);
        }
    }
    if let Err(err) = state.save(&ctx.paths) {
        return ActionResult::error(format!("could not save deferred update state: {}", err.0));
    }
    let hours = (ctx.opts.policy.defer_secs + 3599) / 3600;
    ActionResult::deferred(format!(
        "Update postponed for {hours} hours; run a manual check to review it sooner."
    ))
}

fn skip_command(ctx: &Ctx, token: &str) -> ActionResult {
    let _lock = match UpdateLock::try_acquire(&ctx.paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return ActionResult::error(
                "another update check or installation is already in progress",
            );
        }
        Err(err) => return ActionResult::error(format!("could not lock update state: {}", err.0)),
    };
    if let Err(err) = recover_pending(ctx) {
        return ActionResult::error(format!(
            "could not recover a previously interrupted update: {}",
            err.0
        ));
    }
    let mut state = match UpdateState::load(&ctx.paths) {
        Ok(state) => state,
        Err(err) => return ActionResult::error(err.0),
    };
    let Some(offer) = state.offer.clone() else {
        return ActionResult::error("no pending update offer to skip");
    };
    if offer.token != token {
        return ActionResult::error("confirmation token does not match the pending update offer");
    }
    state.skipped_version = Some(offer.version.clone());
    state.offer = None;
    state.offer_checked_at = None;
    state.deferred_until = None;
    if let Err(err) = state.save(&ctx.paths) {
        return ActionResult::error(format!("could not save skipped version state: {}", err.0));
    }
    ActionResult::deferred(format!(
        "Version {} will be skipped; run a manual check to review it again.",
        offer.version
    ))
}

#[derive(Debug)]
enum ParsedCommand {
    Check { auto: bool, json: bool },
    Install { confirm: String, json: bool },
    Later { token: String, json: bool },
    Skip { token: String, json: bool },
    Help,
}

fn parse_args(args: &[String]) -> std::result::Result<ParsedCommand, (bool, String)> {
    if args.is_empty() {
        return Err((
            false,
            "usage: singctl update check [--auto] [--json] | install --confirm TOKEN [--json] | later TOKEN [--json] | skip TOKEN [--json]".to_string(),
        ));
    }
    let mut json = args.iter().any(|a| a == "--json");
    let verb = args[0].as_str();
    let rest = &args[1..];
    match verb {
        "check" => {
            let mut auto = false;
            for arg in rest {
                match arg.as_str() {
                    "--auto" => auto = true,
                    "--json" => json = true,
                    "-h" | "--help" => return Ok(ParsedCommand::Help),
                    other => {
                        return Err((json, format!("unknown update check argument {other:?}")));
                    }
                }
            }
            Ok(ParsedCommand::Check { auto, json })
        }
        "install" => {
            let mut confirm: Option<String> = None;
            let mut i = 0usize;
            while i < rest.len() {
                let arg = &rest[i];
                match arg.as_str() {
                    "--json" => json = true,
                    "--confirm" => {
                        i += 1;
                        let Some(value) = rest.get(i) else {
                            return Err((json, "--confirm requires a TOKEN argument".to_string()));
                        };
                        confirm = Some(value.clone());
                    }
                    other if other.starts_with("--confirm=") => {
                        confirm = Some(other["--confirm=".len()..].to_string());
                    }
                    other => {
                        return Err((json, format!("unknown update install argument {other:?}")));
                    }
                }
                i += 1;
            }
            let Some(confirm) = confirm.filter(|t| !t.trim().is_empty()) else {
                return Err((json, "update install requires --confirm TOKEN".to_string()));
            };
            Ok(ParsedCommand::Install { confirm, json })
        }
        "later" | "skip" => {
            let mut token: Option<String> = None;
            for arg in rest {
                if arg == "--json" {
                    json = true;
                } else if arg.starts_with('-') {
                    return Err((json, format!("unknown update {verb} argument {arg:?}")));
                } else if token.is_none() {
                    token = Some(arg.clone());
                } else {
                    return Err((json, format!("unexpected extra argument for update {verb}")));
                }
            }
            let Some(token) = token.filter(|t| !t.trim().is_empty()) else {
                return Err((json, format!("update {verb} requires a TOKEN argument")));
            };
            if verb == "later" {
                Ok(ParsedCommand::Later { token, json })
            } else {
                Ok(ParsedCommand::Skip { token, json })
            }
        }
        "-h" | "--help" | "help" => Ok(ParsedCommand::Help),
        other => Err((json, format!("unknown update command {other:?}"))),
    }
}

fn print_help() {
    println!(
        "Usage:\n  singctl update check [--auto] [--json]\n  singctl update install --confirm TOKEN [--json]\n  singctl update later TOKEN [--json]\n  singctl update skip TOKEN [--json]"
    );
}

fn print_check(reply: &CheckReply, json: bool) -> i32 {
    if json {
        match serde_json::to_string(reply) {
            Ok(line) => println!("{line}"),
            Err(_) => {
                println!(
                    "{{\"status\":\"error\",\"version\":\"\",\"current\":\"\",\"size\":0,\"notes\":\"\",\"url\":\"\",\"token\":\"\",\"message\":\"could not encode reply\"}}"
                );
                return 1;
            }
        }
    } else {
        match reply.status.as_str() {
            "available" => {
                println!(
                    "singctl {} is available ({} bytes). Run 'singctl update install --confirm {}' to install.",
                    reply.version, reply.size, reply.token
                );
                if !reply.notes.is_empty() {
                    println!("{}", reply.notes);
                }
                if !reply.url.is_empty() {
                    println!("Release: {}", reply.url);
                }
            }
            "current" | "deferred" => println!("{}", reply.message),
            _ => eprintln!("error: {}", reply.message),
        }
    }
    if reply.status == "error" { 1 } else { 0 }
}

fn print_action(reply: &ActionResult, json: bool) -> i32 {
    if json {
        match serde_json::to_string(reply) {
            Ok(line) => println!("{line}"),
            Err(_) => {
                println!("{{\"status\":\"error\",\"message\":\"could not encode reply\"}}");
                return 1;
            }
        }
    } else if reply.status == "error" {
        eprintln!("error: {}", reply.message);
    } else {
        println!("{}", reply.message);
    }
    if reply.status == "error" { 1 } else { 0 }
}

/// Run `singctl update ...` with explicit runtime options. The production
/// `singctl` entry point calls [`crate::run`], which uses build-time trust.
pub fn run_with(args: &[String], options: RuntimeOptions) -> i32 {
    let parsed = match parse_args(args) {
        Ok(cmd) => cmd,
        Err((json, message)) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&ActionResult::error(message.clone())).unwrap_or_else(
                        |_| "{\"status\":\"error\",\"message\":\"invalid arguments\"}".to_string()
                    )
                );
            } else {
                eprintln!("error: {message}");
            }
            return 2;
        }
    };
    let fallback_current = options.current_version.clone().unwrap_or_else(|| {
        option_env!("SINGCTL_VERSION")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_string()
    });
    match parsed {
        ParsedCommand::Help => {
            print_help();
            0
        }
        ParsedCommand::Check { auto, json } => {
            let ctx = match Ctx::build(options) {
                Ok(ctx) => ctx,
                Err(err) => {
                    return print_check(&CheckReply::error(&fallback_current, err.0), json);
                }
            };
            let reply = check_command(&ctx, auto);
            print_check(&reply, json)
        }
        ParsedCommand::Install { confirm, json } => {
            let ctx = match Ctx::build(options) {
                Ok(ctx) => ctx,
                Err(err) => return print_action(&ActionResult::error(err.0), json),
            };
            let reply = install_confirmed(&ctx, &confirm);
            print_action(&reply, json)
        }
        ParsedCommand::Later { token, json } => {
            let ctx = match Ctx::build(options) {
                Ok(ctx) => ctx,
                Err(err) => return print_action(&ActionResult::error(err.0), json),
            };
            let reply = later_command(&ctx, &token);
            print_action(&reply, json)
        }
        ParsedCommand::Skip { token, json } => {
            let ctx = match Ctx::build(options) {
                Ok(ctx) => ctx,
                Err(err) => return print_action(&ActionResult::error(err.0), json),
            };
            let reply = skip_command(&ctx, &token);
            print_action(&reply, json)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_shared_cli_shapes() {
        match parse_args(&s(&["check", "--json"])).unwrap() {
            ParsedCommand::Check {
                auto: false,
                json: true,
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        match parse_args(&s(&["check", "--auto", "--json"])).unwrap() {
            ParsedCommand::Check {
                auto: true,
                json: true,
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        match parse_args(&s(&["install", "--confirm", "u1-abc", "--json"])).unwrap() {
            ParsedCommand::Install {
                confirm,
                json: true,
            } => assert_eq!(confirm, "u1-abc"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_args(&s(&["install", "--confirm=u1-xyz", "--json"])).unwrap() {
            ParsedCommand::Install {
                confirm,
                json: true,
            } => assert_eq!(confirm, "u1-xyz"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_args(&s(&["later", "u1-abc", "--json"])).unwrap() {
            ParsedCommand::Later { token, json: true } => assert_eq!(token, "u1-abc"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_args(&s(&["skip", "--json", "u1-abc"])).unwrap() {
            ParsedCommand::Skip { token, json: true } => assert_eq!(token, "u1-abc"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(parse_args(&s(&["install", "--json"])).is_err());
        assert!(parse_args(&s(&["install", "--confirm"])).is_err());
        assert!(parse_args(&s(&["check", "--bogus"])).is_err());
        assert!(parse_args(&s(&["later"])).is_err());
        assert!(parse_args(&s(&["later", "a", "b"])).is_err());
        assert!(parse_args(&s(&["unknown"])).is_err());
        assert!(matches!(
            parse_args(&s(&["help"])).unwrap(),
            ParsedCommand::Help
        ));
        let err = parse_args(&s(&["bogus", "--json"])).unwrap_err();
        assert!(err.0 && err.1.contains("unknown update command"));
    }

    #[test]
    fn reply_status_sets_match_contract() {
        let current = CheckReply::current("1.0.0", "up to date");
        assert_eq!(current.status, "current");
        let error = CheckReply::error("1.0.0", "boom");
        assert_eq!(error.status, "error");
        let deferred = CheckReply::deferred("1.0.0", None, "2.0.0", "later");
        assert_eq!(deferred.status, "deferred");
        assert_eq!(deferred.version, "2.0.0");
        assert_eq!(ActionResult::installed("ok").status, "installed");
        assert_eq!(ActionResult::deferred("later").status, "deferred");
        assert_eq!(ActionResult::error("x").status, "error");
    }
}
