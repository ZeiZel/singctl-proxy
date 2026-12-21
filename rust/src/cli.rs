use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::watch;

use crate::control::{self, Server};
use crate::daemon::{self, DaemonConfig};
use crate::help::{HELP_TEXT, MAN_PAGE};
use crate::integrations::{platform_handle, platform_startup_restore, run_ui, run_update};
use crate::logger::redact_secrets;
use crate::service::{Service, ServiceConfig, register_handlers};
use crate::settings::parse_go_duration;
use crate::util::{config_dir, ensure_private_dir};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_CLASH_API: &str = "127.0.0.1:9090";

#[derive(Debug, Clone)]
struct Parsed {
    version: bool,
    man: bool,
    yes: bool,
    env_file: String,
    keys: Vec<String>,
    subs: Vec<String>,
    no_save: bool,
    proxy: bool,
    vpn: bool,
    port: i32,
    headless: bool,
    logs: bool,
    verbose: bool,
    daemon: bool,
    vpn_fail_closed: bool,
    clash_api: String,
    clash_api_explicit: bool,
    no_clash: bool,
    clash_secret: String,
    urltest_url: String,
    urltest_url_set: bool,
    urltest_interval: String,
    urltest_interval_set: bool,
    urltest_tolerance: i32,
    urltest_tolerance_set: bool,
    route_pid_raw: Vec<String>,
    restart_pid_raw: Vec<String>,
    launch: bool,
    launch_argv: Vec<String>,
    attach: bool,
    stop: bool,
    status: bool,
}

impl Default for Parsed {
    fn default() -> Self {
        Self {
            version: false,
            man: false,
            yes: false,
            env_file: String::new(),
            keys: Vec::new(),
            subs: Vec::new(),
            no_save: false,
            proxy: false,
            vpn: false,
            port: 0,
            headless: false,
            logs: false,
            verbose: false,
            daemon: false,
            vpn_fail_closed: false,
            clash_api: DEFAULT_CLASH_API.to_string(),
            clash_api_explicit: false,
            no_clash: false,
            clash_secret: String::new(),
            urltest_url: String::new(),
            urltest_url_set: false,
            urltest_interval: String::new(),
            urltest_interval_set: false,
            urltest_tolerance: 0,
            urltest_tolerance_set: false,
            route_pid_raw: Vec::new(),
            restart_pid_raw: Vec::new(),
            launch: false,
            launch_argv: Vec::new(),
            attach: false,
            stop: false,
            status: false,
        }
    }
}

impl Parsed {
    fn effective_clash_api(&self) -> String {
        if self.no_clash {
            String::new()
        } else {
            self.clash_api.clone()
        }
    }
    fn combined_keys(&self) -> String {
        self.keys.join("\n")
    }
    fn subscriptions(&self) -> Vec<String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for raw in &self.subs {
            for u in raw.split(|c: char| matches!(c, '\n' | '\r' | '\t' | ' ' | ';' | ',')) {
                let t = u.trim();
                if !t.is_empty() && seen.insert(t.to_string()) {
                    out.push(t.to_string());
                }
            }
        }
        out
    }
    fn route_pids(&self) -> Result<Vec<i32>, String> {
        parse_pids("--route-pid", &self.route_pid_raw)
    }
    fn restart_pids(&self) -> Result<Vec<i32>, String> {
        parse_pids("--restart-pid", &self.restart_pid_raw)
    }
    fn validate_proxy(&self) -> Result<(), String> {
        if self.vpn && self.proxy {
            return Err("--vpn and --proxy are mutually exclusive".into());
        }
        if self.vpn_fail_closed && !cfg!(target_os = "macos") {
            return Err("--vpn-fail-closed is supported only on macOS".into());
        }
        if self.port != 0 && !(1..=65534).contains(&self.port) {
            return Err(format!(
                "--port must be in range 1..65534, got {}",
                self.port
            ));
        }
        Ok(())
    }
    fn validate(&self) -> Result<(), String> {
        self.validate_proxy()?;
        if self.daemon {
            if self.attach || self.stop || self.status {
                return Err("--daemon cannot be combined with --attach/--stop/--status".into());
            }
            if self.no_save {
                return Err(
                    "--daemon needs a saved key (the background process loads it); drop --no-save"
                        .into(),
                );
            }
        }
        if self.launch && self.launch_argv.is_empty() {
            return Err("--launch needs a command, e.g. --launch -- curl https://...".into());
        }
        self.route_pids()?;
        self.restart_pids()?;
        Ok(())
    }
}

fn parse_pids(flag: &str, raw: &[String]) -> Result<Vec<i32>, String> {
    let mut pids = Vec::new();
    for r in raw {
        let p = r.trim().parse::<i32>().ok().filter(|p| *p > 0);
        match p {
            Some(p) => pids.push(p),
            None => return Err(format!("{}: invalid pid {:?}", flag, r)),
        }
    }
    Ok(pids)
}

enum ParseErr {
    Help,
    Msg(String),
}

fn parse_bool_flag(v: &str) -> Result<bool, String> {
    match v {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        _ => Err(format!("invalid boolean value {:?}", v)),
    }
}

fn parse_flags(args: &[String]) -> Result<Parsed, ParseErr> {
    let mut p = Parsed::default();
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            positional.extend(args[i + 1..].iter().cloned());
            break;
        }
        if !a.starts_with('-') || a == "-" {
            positional.extend(args[i..].iter().cloned());
            break;
        }
        let mut body = &a[1..];
        if let Some(rest) = body.strip_prefix('-') {
            if rest.is_empty() {
                positional.extend(args[i + 1..].iter().cloned());
                break;
            }
            body = rest;
        }
        let (name, eq_val) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        if name == "h" || name == "help" {
            return Err(ParseErr::Help);
        }
        let bool_flags = [
            "version",
            "v",
            "man",
            "yes",
            "y",
            "no-save",
            "p",
            "proxy",
            "vpn",
            "headless",
            "l",
            "logs",
            "verbose",
            "daemon",
            "vpn-fail-closed",
            "no-clash-api",
            "launch",
            "attach",
            "stop",
            "status",
        ];
        let val_flags = [
            "env-file",
            "k",
            "key",
            "sub",
            "port",
            "clash-api",
            "clash-secret",
            "urltest-url",
            "urltest-interval",
            "urltest-tolerance",
            "route-pid",
            "restart-pid",
        ];
        if bool_flags.contains(&name) {
            let val = match eq_val {
                Some(v) => parse_bool_flag(&v).map_err(|e| {
                    ParseErr::Msg(format!("invalid value {:?} for flag -{}: {}", v, name, e))
                })?,
                None => true,
            };
            match name {
                "version" | "v" => p.version = val,
                "man" => p.man = val,
                "yes" | "y" => p.yes = val,
                "no-save" => p.no_save = val,
                "p" | "proxy" => p.proxy = val,
                "vpn" => p.vpn = val,
                "headless" => p.headless = val,
                "l" | "logs" => p.logs = val,
                "verbose" => p.verbose = val,
                "daemon" => p.daemon = val,
                "vpn-fail-closed" => p.vpn_fail_closed = val,
                "no-clash-api" => p.no_clash = val,
                "launch" => p.launch = val,
                "attach" => p.attach = val,
                "stop" => p.stop = val,
                "status" => p.status = val,
                _ => {}
            }
        } else if val_flags.contains(&name) {
            let val = match eq_val {
                Some(v) => v,
                None => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ParseErr::Msg(format!("flag needs an argument: -{}", name)));
                    }
                    args[i].clone()
                }
            };
            match name {
                "env-file" => p.env_file = val,
                "k" | "key" => p.keys.push(val),
                "sub" => p.subs.push(val),
                "port" => {
                    p.port = val.parse::<i32>().map_err(|e| {
                        ParseErr::Msg(format!("invalid value {:?} for flag -port: {}", val, e))
                    })?;
                }
                "clash-api" => {
                    p.clash_api = val;
                    p.clash_api_explicit = true;
                }
                "clash-secret" => p.clash_secret = val,
                "urltest-url" => {
                    p.urltest_url = val;
                    p.urltest_url_set = true;
                }
                "urltest-interval" => {
                    if !val.trim().is_empty() {
                        parse_go_duration(&val).map_err(|e| {
                            ParseErr::Msg(format!(
                                "invalid value {:?} for flag -urltest-interval: {}",
                                val, e
                            ))
                        })?;
                    }
                    p.urltest_interval = val;
                    p.urltest_interval_set = true;
                }
                "urltest-tolerance" => {
                    p.urltest_tolerance = val.parse::<i32>().map_err(|e| {
                        ParseErr::Msg(format!(
                            "invalid value {:?} for flag -urltest-tolerance: {}",
                            val, e
                        ))
                    })?;
                    p.urltest_tolerance_set = true;
                }
                "route-pid" => p.route_pid_raw.push(val),
                "restart-pid" => p.restart_pid_raw.push(val),
                _ => {}
            }
        } else {
            return Err(ParseErr::Msg(format!(
                "flag provided but not defined: -{}",
                name
            )));
        }
        i += 1;
    }
    if p.launch {
        p.launch_argv = positional;
    } else if !positional.is_empty() {
        return Err(ParseErr::Msg(format!(
            "unexpected argument {:?} (see --help)",
            positional[0]
        )));
    }
    p.validate().map_err(ParseErr::Msg)?;
    Ok(p)
}

fn load_env_file(path: &str) -> Result<(), String> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("load env file: open {}: {}", path, e))?;
    for (lineno, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export ")
            .map(|s| s.trim())
            .unwrap_or(line);
        let Some((key, val)) = line.split_once('=') else {
            return Err(format!(
                "load env file: {}:{}: unexpected line without '='",
                path,
                lineno + 1
            ));
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            return Err(format!(
                "load env file: {}:{}: invalid variable name {:?}",
                path,
                lineno + 1,
                key
            ));
        }
        let mut val = val.trim().to_string();
        if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
            let inner = &val[1..val.len() - 1];
            let mut out = String::new();
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('r') => out.push('\r'),
                        Some('t') => out.push('\t'),
                        Some('"') => out.push('"'),
                        Some('\\') => out.push('\\'),
                        Some(other) => {
                            out.push('\\');
                            out.push(other);
                        }
                        None => out.push('\\'),
                    }
                } else {
                    out.push(c);
                }
            }
            val = out;
        } else if val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2 {
            val = val[1..val.len() - 1].to_string();
        } else if let Some(idx) = val.find(" #") {
            val = val[..idx].trim().to_string();
        }
        if std::env::var_os(key).is_none() {
            // SAFETY: single-threaded CLI startup before any worker threads
            // read the environment.
            unsafe {
                std::env::set_var(key, val);
            }
        }
    }
    Ok(())
}

fn apply_env(p: &mut Parsed) -> Result<(), String> {
    if p.subs.is_empty() {
        if let Ok(v) = std::env::var("SINGCTL_SUB") {
            let v = v.trim();
            if !v.is_empty() {
                p.subs.push(v.to_string());
            }
        }
    }
    if p.keys.is_empty() {
        if let Ok(v) = std::env::var("SINGCTL_KEYS") {
            let v = v.trim();
            if !v.is_empty() {
                p.keys.push(v.to_string());
            }
        }
        if p.keys.is_empty() {
            if let Ok(v) = std::env::var("SINGCTL_KEY") {
                let v = v.trim();
                if !v.is_empty() {
                    p.keys.push(v.to_string());
                }
            }
        }
    }
    if p.port == 0 {
        if let Ok(v) = std::env::var("SINGCTL_PORT") {
            let v = v.trim();
            if !v.is_empty() {
                p.port = v
                    .parse::<i32>()
                    .map_err(|_| format!("SINGCTL_PORT: invalid port {:?}", v))?;
            }
        }
    }
    if p.clash_secret.is_empty() {
        if let Ok(v) = std::env::var("SINGCTL_CLASH_SECRET") {
            let v = v.trim();
            if !v.is_empty() {
                p.clash_secret = v.to_string();
            }
        }
    }
    if let Ok(v) = std::env::var("SINGCTL_CLASH_API") {
        let v = v.trim();
        if !v.is_empty() && p.clash_api == DEFAULT_CLASH_API {
            p.clash_api = v.to_string();
            p.clash_api_explicit = true;
        }
    }
    p.validate_proxy()?;
    if p.launch && p.launch_argv.is_empty() {
        return Err("--launch needs a command, e.g. --launch -- curl https://...".into());
    }
    p.route_pids()?;
    p.restart_pids()?;
    Ok(())
}

fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

fn confirm(title: &str, desc: &str, skip: bool) -> bool {
    if skip {
        return true;
    }
    if !is_tty(0) {
        return false;
    }
    println!("{}", title);
    println!("{}", desc);
    print!("Yes / Cancel: ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    let t = line.trim().to_ascii_lowercase();
    t == "y" || t == "yes"
}

static ATTACH_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn attach_signal_handler(_sig: i32) {
    ATTACH_STOP.store(true, Ordering::SeqCst);
}

fn tail_file(path: &Path) -> Result<(), String> {
    ATTACH_STOP.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGINT,
            attach_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            attach_signal_handler as *const () as libc::sighandler_t,
        );
    }
    let mut f = std::fs::File::open(path).map_err(|e| format!("open {}: {}", path.display(), e))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > 4096 {
        let _ = f.seek(SeekFrom::End(-4096));
    }
    let mut buf = [0u8; 8192];
    loop {
        if ATTACH_STOP.load(Ordering::SeqCst) {
            return Ok(());
        }
        match f.read(&mut buf) {
            Ok(0) => {
                std::thread::sleep(Duration::from_millis(300));
            }
            Ok(n) => {
                let _ = std::io::stdout().write_all(&buf[..n]);
                let _ = std::io::stdout().flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read {}: {}", path.display(), e)),
        }
    }
}

fn run_control_command(p: &Parsed) -> i32 {
    let dir = config_dir();
    let inst = match control::read_instance(&dir) {
        Ok(i) => Some(i),
        Err(_) => None,
    };
    let alive = inst.as_ref().map(control::is_current).unwrap_or(false);
    if !alive {
        if inst.is_some() {
            eprintln!(
                "note: stale advertisement found (PID {} is not verified); startup will clean it under the lifetime lock",
                inst.as_ref().unwrap().pid
            );
        }
        eprintln!("error: no running singctl instance found.");
        #[cfg(target_os = "macos")]
        {
            eprintln!("  If the port is held by the system daemon — reinstall it (make install),");
            eprintln!(
                "  or stop it: sudo launchctl bootout system /Library/LaunchDaemons/com.singctl.proxy.plist"
            );
        }
        return 1;
    }
    let inst = inst.unwrap();
    if p.stop {
        if !confirm(
            &format!("Stop singctl (PID {})?", inst.pid),
            "The proxy will stop working.",
            p.yes,
        ) {
            println!("cancelled");
            return 0;
        }
        if let Err(e) = control::stop(Path::new(&inst.control_socket)) {
            eprintln!("error: stop: {}", redact_secrets(&e));
            return 1;
        }
        println!("singctl: asked PID {} to stop", inst.pid);
        return 0;
    }
    if p.status {
        match control::query_status(Path::new(&inst.control_socket)) {
            Ok(st) => {
                println!(
                    "singctl: PID {}, mode {}, started {}",
                    st.pid, st.mode, st.started_at
                );
                if st.protection_active {
                    println!(
                        "  VPN lost — best-effort blocking TUN is active (only packets reaching it are rejected)"
                    );
                }
                if !st.warning.is_empty() {
                    println!("  Warning: {}", st.warning);
                }
                if st.vpn_fail_closed {
                    println!("  Fail-closed on VPN loss: enabled");
                }
                if st.cisco_active {
                    if st.proxy_bypass {
                        println!(
                            "  Cisco: active — proxy is bypassing Cisco (egress via {})",
                            st.phys_iface
                        );
                    } else {
                        println!(
                            "  Cisco: active — proxy is using the system routes alongside the corporate VPN"
                        );
                    }
                }
                return 0;
            }
            Err(e) => {
                eprintln!("error: status: {}", redact_secrets(&e));
                return 1;
            }
        }
    }
    // --attach
    println!(
        "singctl: attached to PID {} (mode {}) — tailing {}, ctrl+c to detach",
        inst.pid, inst.mode, inst.log_path
    );
    match tail_file(Path::new(&inst.log_path)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: attach: {}", e);
            1
        }
    }
}

fn print_startup_warnings(svc: &Service) {
    for w in svc.warnings_snapshot() {
        let text = w.strip_prefix("warning: ").unwrap_or(&w);
        eprintln!("warning: {}", text);
    }
}

fn print_bare_status() {
    println!("singctl: no running instance.");
    println!("Start it with --headless (foreground) or --daemon (background), e.g.:");
    println!("  sudo singctl --headless --key <vless://...>");
    println!("  sudo singctl --daemon --key <vless://...>");
    println!();
    print!("{}", HELP_TEXT);
}

fn print_help_err() {
    eprint!("{}", HELP_TEXT);
}

fn service_config(
    p: &Parsed,
    dir: &Path,
    log_stdout: bool,
    clash_secret_override: Option<String>,
) -> ServiceConfig {
    let clash_secret = if !p.clash_secret.is_empty() {
        Some(p.clash_secret.clone())
    } else {
        clash_secret_override
    };
    ServiceConfig {
        config_dir: dir.to_path_buf(),
        initial_link: p.combined_keys(),
        no_save: p.no_save,
        socks_port: p.port,
        no_clash_api: p.no_clash,
        clash_api: p.clash_api.clone(),
        clash_api_explicit: p.clash_api_explicit,
        clash_secret,
        urltest_url: p.urltest_url.clone(),
        urltest_url_set: p.urltest_url_set,
        urltest_interval: p.urltest_interval.clone(),
        urltest_interval_set: p.urltest_interval_set,
        urltest_tolerance: p.urltest_tolerance,
        urltest_tolerance_set: p.urltest_tolerance_set,
        vpn_fail_closed: p.vpn_fail_closed,
        log_to_stdout: log_stdout,
    }
}

/// Top-level dispatch decision (pure, unit/integration-testable). Finder
/// launches the .app binary with no arguments and Info.plist's LSEnvironment
/// sets SINGCTL_GUI_LAUNCH=1; a CLI symlink invocation without that env keeps
/// the normal CLI behavior. Non-empty CLI arguments always mean CLI (except
/// the explicit `gui`/`update`/`ctl` subcommands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    Gui,
    Update(Vec<String>),
    Ctl(Vec<String>),
    Cli,
}

pub fn classify_invocation(args: &[String], gui_launch_env: Option<&str>) -> Invocation {
    if let Some(first) = args.first() {
        match first.as_str() {
            "gui" => return Invocation::Gui,
            "update" => return Invocation::Update(args[1..].to_vec()),
            "ctl" => return Invocation::Ctl(args[1..].to_vec()),
            _ => {}
        }
    }
    let gui_env = gui_launch_env.map(|v| v.trim() == "1").unwrap_or(false);
    let finder_no_args = args.is_empty() || args.iter().all(|a| a.starts_with("-psn_"));
    if gui_env && finder_no_args {
        return Invocation::Gui;
    }
    Invocation::Cli
}

fn run_ctl_command(rest: &[String]) -> i32 {
    if rest.is_empty() {
        eprintln!("error: ctl needs a VERB (e.g. singctl ctl STATUS)");
        return 1;
    }
    let verb = rest[0].clone();
    let arg = if rest.len() > 1 {
        rest[1..].join(" ")
    } else {
        String::new()
    };
    let dir = config_dir();
    let sock = control::socket_path(&dir);
    match control::request(&sock, &verb, &arg) {
        Ok(reply) => {
            println!("{}", reply);
            0
        }
        Err(e) => {
            eprintln!("error: {}", redact_secrets(&e));
            1
        }
    }
}

fn run_gui_entry() -> i32 {
    // Opening the window (including Finder/preview/post-update relaunch) must
    // never start a service, write files/settings, or change OS state. The UI
    // starts the daemon on an explicit user action via `singctl --daemon`.
    run_ui()
}

/// Run cli as an async future inside a tokio runtime created by run_cli.
async fn run_cli_inner(args: Vec<String>) -> i32 {
    let p = match parse_flags(&args) {
        Ok(p) => p,
        Err(ParseErr::Help) => {
            print_help_err();
            return 0;
        }
        Err(ParseErr::Msg(e)) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    if p.version {
        println!("singctl {}", VERSION);
        return 0;
    }
    if p.man {
        print!("{}", MAN_PAGE);
        return 0;
    }
    if p.attach || p.stop || p.status {
        return run_control_command(&p);
    }

    // .env (explicit or best-effort ./.env) feeds env defaults; real env wins.
    if !p.env_file.is_empty() {
        if let Err(e) = load_env_file(&p.env_file) {
            eprintln!("error: {}", e);
            return 1;
        }
    } else if Path::new(".env").exists() {
        let _ = load_env_file("./.env");
    }
    let mut p = p;
    if let Err(e) = apply_env(&mut p) {
        eprintln!("error: {}", e);
        return 1;
    }

    let dir = config_dir();
    let live = control::read_instance(&dir)
        .ok()
        .filter(control::is_current);
    let child = daemon::is_child();

    if !p.daemon && !child {
        if let Some(inst) = live {
            // A live instance owns state: apply requested mode via socket and
            // exit, never bind a second instance.
            let sock = PathBuf::from(&inst.control_socket);
            if p.vpn {
                if let Err(e) = control::request(&sock, "MODE", "vpn") {
                    eprintln!("error: {}", redact_secrets(&e));
                    return 1;
                }
            } else if p.proxy {
                if let Err(e) = control::request(&sock, "MODE", "proxy") {
                    eprintln!("error: {}", redact_secrets(&e));
                    return 1;
                }
            }
            if let Ok(st) = control::query_status(&sock) {
                println!("singctl: instance PID {}, mode {}", st.pid, st.mode);
            }
            return 0;
        }
        if !p.headless {
            print_bare_status();
            return 0;
        }
    }

    if p.daemon && !child {
        return run_daemon_parent(p, &dir).await;
    }

    run_local(p, &dir, child).await
}

async fn run_daemon_parent(p: Parsed, dir: &Path) -> i32 {
    if let Err(e) = ensure_private_dir(dir) {
        eprintln!("error: config directory: {}", e);
        return 1;
    }
    if let Some(inst) = control::read_instance(dir).ok().filter(control::is_current) {
        eprintln!(
            "error: a singctl instance is already running (PID {}) — stop it first: singctl --stop",
            inst.pid
        );
        return 1;
    }
    let lock = match control::acquire_instance_lock(dir) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: acquire lifetime lock: {}", e);
            return 1;
        }
    };
    if let Err(e) = control::recover_state(dir) {
        eprintln!("error: recover state: {}", e);
        return 1;
    }
    if let Some(inst) = control::read_instance(dir).ok().filter(control::is_current) {
        eprintln!(
            "error: a singctl instance is already running (PID {}) — stop it first: singctl --stop",
            inst.pid
        );
        return 1;
    }
    let cfg = service_config(&p, dir, false, None);
    let svc = match Service::open(cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", redact_secrets(&e));
            return 1;
        }
    };
    print_startup_warnings(&svc);
    // --sub URLs are registered and fetched before spawning the child; the
    // child restores the persisted subscription cache.
    for url in p.subscriptions() {
        let known = svc.subscriptions_snapshot().iter().any(|s| s.url == url);
        if known {
            continue;
        }
        let fut = svc.add_subscription(&url);
        match tokio::time::timeout(Duration::from_secs(30), fut).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("warning: subscription {}: {}", url, redact_secrets(&e)),
            Err(_) => eprintln!("warning: subscription {}: timed out after 30s", url),
        }
    }
    let has_links = !svc.effective_links().is_empty();
    // Guard on-demand `--daemon` (used by the GUI on explicit actions and by
    // update restart): without an explicit --proxy/--vpn flag the child starts
    // in off mode and ignores persisted autostart/active state, so starting a
    // service never changes the selected mode or opens listeners by itself.
    // Explicit mode stays available for scripts; update restart re-applies the
    // previous mode through an explicit MODE request.
    let mode = if p.vpn {
        "vpn"
    } else if p.proxy {
        "proxy"
    } else {
        "off"
    }
    .to_string();
    if mode != "off" && !has_links {
        eprintln!(
            "error: --daemon needs a key or a subscription (--key/--sub, $SINGCTL_KEY/$SINGCTL_SUB, or a saved profile)"
        );
        return 1;
    }
    let dcfg = DaemonConfig {
        mode,
        port: p.port,
        no_clash: p.no_clash,
        clash_addr: p.effective_clash_api(),
        clash_secret: p.clash_secret.clone(),
        urltest_url: p.urltest_url.clone(),
        urltest_interval: p.urltest_interval.clone(),
        urltest_tolerance: p.urltest_tolerance,
        log_path: dir.join("singbox.log").display().to_string(),
        vpn_fail_closed: cfg!(target_os = "macos") && p.vpn_fail_closed,
    };
    let lock_fd = lock.raw_fd();
    if let Err(e) = daemon::spawn(&dcfg, lock_fd, dir) {
        eprintln!("error: {}", e);
        return 1;
    }
    // Release our descriptor; the child holds the same open file description
    // (and therefore the flock) until it exits.
    drop(lock);
    drop(svc);
    let my_pid = std::process::id() as i32;
    if !daemon::wait_for_instance(dir, my_pid, Duration::from_secs(5)) {
        eprintln!(
            "error: daemon did not come up — check the log: {}",
            dir.join("singbox.log").display()
        );
        return 1;
    }
    println!(
        "singctl: daemon started in the background — manage it with --status / --attach / --stop"
    );
    0
}

fn report_mode_result(mode: &str, socks_port: i32, result: Result<(), String>) {
    match result {
        Ok(()) => {
            let socks = if socks_port == 0 { 1080 } else { socks_port };
            let http = if socks_port == 0 {
                2080
            } else {
                socks_port + 1
            };
            println!(
                "singctl {}: {} mode up — socks 127.0.0.1:{}, http 127.0.0.1:{} (ctrl+c to stop)",
                VERSION,
                mode.to_ascii_lowercase(),
                socks,
                http
            );
        }
        Err(e) => {
            let msg = redact_secrets(&e);
            if msg.contains("address already in use") {
                eprintln!(
                    "error: enable {}: {} — another instance is already running; use --attach/--status/--stop. Staying up in off mode.",
                    mode, msg
                );
            } else {
                eprintln!(
                    "error: enable {}: {} — staying up in off mode; retry via MODE or the GUI",
                    mode, msg
                );
            }
        }
    }
}

async fn run_local(p: Parsed, dir_in: &Path, child: bool) -> i32 {
    let dir_owned: PathBuf = dir_in.to_path_buf();
    let dir: &Path = &dir_owned;
    if let Err(e) = ensure_private_dir(dir) {
        eprintln!("error: config directory: {}", e);
        return 1;
    }
    let lock = if child && daemon::inherited_lock_fd().is_some() {
        let raw = daemon::inherited_lock_fd().unwrap();
        let fd: i32 = match raw.parse() {
            Ok(fd) if fd >= 3 => fd,
            _ => {
                eprintln!("error: invalid inherited lock");
                return 1;
            }
        };
        match control::adopt_instance_lock(dir, fd) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: acquire lifetime lock: {}", e);
                return 1;
            }
        }
    } else {
        match control::acquire_instance_lock(dir) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("error: acquire lifetime lock: {}", e);
                return 1;
            }
        }
    };
    if let Err(e) = control::recover_state(dir) {
        eprintln!("error: recover state: {}", e);
        return 1;
    }

    // Daemon child receives the Clash secret via environment (never argv);
    // consume and remove it so launched children do not inherit it.
    let mut clash_secret_override = None;
    if let Ok(v) = std::env::var(daemon::CLASH_SECRET_ENV) {
        if !v.is_empty() {
            clash_secret_override = Some(v);
        }
        // SAFETY: startup before spawning worker threads.
        unsafe {
            std::env::remove_var(daemon::CLASH_SECRET_ENV);
        }
    }
    let daemon_off = std::env::var(daemon::DAEMON_OFF_ENV).ok().as_deref() == Some("1");
    if daemon_off {
        // SAFETY: startup before spawning worker threads.
        unsafe {
            std::env::remove_var(daemon::DAEMON_OFF_ENV);
        }
    }
    let log_stdout = p.headless && p.logs;
    let cfg = service_config(&p, dir, log_stdout, clash_secret_override);
    let svc = match Service::open(cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", redact_secrets(&e));
            return 1;
        }
    };
    if p.verbose {
        svc.logger.set_verbose(true);
    }
    // Daemon startup hook: reapply/restore persisted system-proxy intent (and
    // crash ownership journal) before serving for normal headless/unit starts.
    // On-demand `--daemon` off-mode children skip this so starting a service
    // from a GUI action never changes OS proxy/DNS/VPN state by itself.
    if !daemon_off {
        match platform_startup_restore(dir) {
            Ok(true) => svc.logger.info("system proxy restored on startup"),
            Ok(false) => {}
            Err(e) => {
                svc.add_warning(&format!("restore system-proxy config: {}", e));
            }
        }
    }
    print_startup_warnings(&svc);

    // --sub URLs not already configured are fetched before any mode starts.
    for url in p.subscriptions() {
        let known = svc.subscriptions_snapshot().iter().any(|s| s.url == url);
        if known {
            continue;
        }
        match tokio::time::timeout(Duration::from_secs(30), svc.add_subscription(&url)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("warning: subscription {}: {}", url, redact_secrets(&e)),
            Err(_) => eprintln!("warning: subscription {}: timed out after 30s", url),
        }
    }

    if p.headless && svc.effective_links().is_empty() && p.combined_keys().trim().is_empty() {
        if svc.subscriptions_snapshot().is_empty() {
            println!(
                "singctl: no key or subscription configured yet — waiting (add one via the GUI, --attach, or KEYS-ADD)"
            );
        }
    }

    let sock = control::socket_path(dir);
    let server = Server::new(sock.clone());
    register_handlers(&svc, &server);
    if let Err(e) = server.start() {
        eprintln!("error: control socket: {}", e);
        return 1;
    }
    let serve_srv = server.clone();
    let serve_task = tokio::spawn(async move {
        serve_srv.serve().await;
    });
    svc.start_background().await;

    // Requested / autostart mode (best effort; failure keeps daemon up off).
    let result_mode: Option<(String, Result<(), String>)> = if daemon_off && !p.vpn && !p.proxy {
        // On-demand daemon starts off without applying autostart or changing
        // mode; explicit actions send MODE when a connection is intended.
        svc.mark_active_mode_off();
        println!(
            "singctl: starting in off mode (autostart is off) — enable proxy/vpn via the GUI, --attach, or MODE"
        );
        None
    } else if p.vpn {
        Some(("VPN".into(), svc.set_mode("vpn").await))
    } else if p.proxy {
        Some(("PROXY".into(), svc.set_mode("proxy").await))
    } else {
        let am = {
            // current autostart mode via settings snapshot is private; use
            // the public status by applying autostart directly.
            String::new()
        };
        let _ = am;
        match svc.apply_autostart().await {
            Ok(()) => {
                // Determine whether autostart actually enabled something.
                let mode = svc.mode_label();
                if mode == "proxy" {
                    Some(("PROXY".into(), Ok(())))
                } else {
                    println!(
                        "singctl: starting in off mode (autostart is off) — enable proxy/vpn via the GUI, --attach, or MODE"
                    );
                    None
                }
            }
            Err(e) => Some(("VPN".into(), Err(e))),
        }
    };
    if let Some((label, res)) = result_mode {
        report_mode_result(&label, p.port, res);
    }
    // Advertise only after the requested/autostart mode transition finished,
    // so discovery sees the actual ready mode (or explicit off on failure).
    svc.enable_advertisement();

    // Per-process actions (best-effort; errors reported, never fatal).
    let proxy_mode = svc.mode_label() == "proxy";
    match p.route_pids() {
        Ok(pids) => {
            for pid in pids {
                if !proxy_mode {
                    eprintln!(
                        "route-pid {}: start PROXY or VPN mode first, then route a process",
                        pid
                    );
                    continue;
                }
                let dir_for_task = dir_owned.clone();
                match tokio::task::spawn_blocking(move || {
                    platform_handle("PROC-ROUTE", &pid.to_string(), &dir_for_task)
                })
                .await
                {
                    Ok(Ok(_)) => println!("singctl: routing PID {} through the proxy", pid),
                    Ok(Err(e)) => eprintln!("route-pid {}: {}", pid, redact_secrets(&e)),
                    Err(e) => eprintln!("route-pid {}: {}", pid, e),
                }
            }
        }
        Err(e) => eprintln!("route-pid: {}", e),
    }
    match p.restart_pids() {
        Ok(pids) => {
            for pid in pids {
                if !confirm(
                    &format!("Restart PID {} in proxy mode?", pid),
                    "The process will be terminated and relaunched with the proxy environment.",
                    p.yes,
                ) {
                    println!("restart-pid {}: cancelled", pid);
                    continue;
                }
                if !proxy_mode {
                    eprintln!(
                        "restart-pid {}: start PROXY or VPN mode first, then route a process",
                        pid
                    );
                    continue;
                }
                let dir_for_task = dir_owned.clone();
                match tokio::task::spawn_blocking(move || {
                    platform_handle("PROC-RESTART", &pid.to_string(), &dir_for_task)
                })
                .await
                {
                    Ok(Ok(new_pid)) => {
                        println!(
                            "singctl: restarted PID {} in proxy mode (new PID {})",
                            pid,
                            new_pid.trim()
                        )
                    }
                    Ok(Err(e)) => eprintln!("restart-pid {}: {}", pid, redact_secrets(&e)),
                    Err(e) => eprintln!("restart-pid {}: {}", pid, e),
                }
            }
        }
        Err(e) => eprintln!("restart-pid: {}", e),
    }
    if p.launch {
        if !proxy_mode {
            eprintln!("launch: start PROXY or VPN mode first, then route a process");
        } else {
            let argv_json = serde_json::to_string(&p.launch_argv).unwrap_or_else(|_| "[]".into());
            let dir_for_task = dir_owned.clone();
            match tokio::task::spawn_blocking(move || {
                platform_handle("PROC-LAUNCH", &argv_json, &dir_for_task)
            })
            .await
            {
                Ok(Ok(pid)) => println!("singctl: launched PID {} through the proxy", pid.trim()),
                Ok(Err(e)) => eprintln!("launch: {}", redact_secrets(&e)),
                Err(e) => eprintln!("launch: {}", e),
            }
        }
    }

    // Wait for STOP control request or SIGINT/SIGTERM.
    let mut rx: watch::Receiver<bool> = svc.shutdown_receiver();
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|_| {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap()
        });
    loop {
        if *rx.borrow() {
            break;
        }
        tokio::select! {
            r = rx.changed() => {
                if r.is_err() || *rx.borrow() { break; }
            }
            _ = tokio::signal::ctrl_c() => { break; }
            _ = sigterm.recv() => { break; }
        }
    }
    println!("singctl: shutting down");
    svc.shutdown().await;
    control::remove_instance(dir);
    server.close();
    let _ = std::fs::remove_file(&sock);
    serve_task.abort();
    drop(lock);
    0
}

pub fn run_cli(args: Vec<String>) -> i32 {
    // GPUI and the updater must run outside Tokio (both create/own their own
    // runtimes/event loops and nesting them inside a Tokio worker causes
    // panics or stalled workers). Handle these top-level entry points before
    // constructing the async runtime; Finder's no-arg .app launch is detected
    // through SINGCTL_GUI_LAUNCH without changing normal symlink CLI behavior.
    let gui_launch_env = std::env::var("SINGCTL_GUI_LAUNCH").ok();
    match classify_invocation(&args, gui_launch_env.as_deref()) {
        Invocation::Gui => return run_gui_entry(),
        Invocation::Update(rest) => return run_update(&rest),
        Invocation::Ctl(rest) => return run_ctl_command(&rest),
        Invocation::Cli => {}
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let rt = match rt {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: runtime init: {}", e);
            return 1;
        }
    };
    rt.block_on(run_cli_inner(args))
}
