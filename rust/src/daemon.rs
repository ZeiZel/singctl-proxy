use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::control;
use crate::util::ensure_private_dir;

pub const CHILD_ENV: &str = "SINGCTL_DAEMON_CHILD";
pub const LOCK_FD_ENV: &str = "SINGCTL_DAEMON_LOCK_FD";
pub const CLASH_SECRET_ENV: &str = "SINGCTL_DAEMON_CLASH_SECRET";
pub const DAEMON_OFF_ENV: &str = "SINGCTL_DAEMON_OFF";

#[derive(Debug, Clone, Default)]
pub struct DaemonConfig {
    pub mode: String,
    pub port: i32,
    pub no_clash: bool,
    pub clash_addr: String,
    pub clash_secret: String,
    pub urltest_url: String,
    pub urltest_interval: String,
    pub urltest_tolerance: i32,
    pub log_path: String,
    pub vpn_fail_closed: bool,
}

/// Pure argument builder (unit-testable). The key is intentionally never
/// passed: the child loads it from the saved profile. The Clash secret is
/// also kept out of argv and passed through the child environment.
pub fn build_args(c: &DaemonConfig) -> Vec<String> {
    let mut args = vec!["--headless".to_string()];
    if c.mode == "vpn" {
        args.push("--vpn".into());
    } else if c.mode == "proxy" {
        args.push("--proxy".into());
    }
    // mode == "off": no mode flag; the child starts/stays off.
    if c.port > 0 {
        args.push("--port".into());
        args.push(c.port.to_string());
    }
    if c.no_clash {
        args.push("--no-clash-api".into());
    } else if !c.clash_addr.is_empty() {
        args.push("--clash-api".into());
        args.push(c.clash_addr.clone());
    }
    if !c.urltest_url.is_empty() {
        args.push("--urltest-url".into());
        args.push(c.urltest_url.clone());
    }
    if !c.urltest_interval.is_empty() {
        args.push("--urltest-interval".into());
        args.push(c.urltest_interval.clone());
    }
    if c.urltest_tolerance > 0 {
        args.push("--urltest-tolerance".into());
        args.push(c.urltest_tolerance.to_string());
    }
    if c.vpn_fail_closed {
        args.push("--vpn-fail-closed".into());
    }
    args
}

pub fn is_child() -> bool {
    std::env::var(CHILD_ENV).ok().as_deref() == Some("1")
}

pub fn inherited_lock_fd() -> Option<String> {
    std::env::var(LOCK_FD_ENV).ok().filter(|s| !s.is_empty())
}

/// Re-exec the current binary detached in a new session with the lifetime
/// lock handed off on fd 3. stdout/stderr append to the log file.
pub fn spawn(c: &DaemonConfig, lock_fd: i32, config_dir: &Path) -> Result<(), String> {
    spawn_with_program(c, lock_fd, config_dir, None)
}

/// Same as [`spawn`] with an optional explicit program path (used by the GUI
/// bootstrap helper and tests). Production passes `None` (current executable).
pub fn spawn_with_program(
    c: &DaemonConfig,
    lock_fd: i32,
    config_dir: &Path,
    program: Option<&Path>,
) -> Result<(), String> {
    let exe = match program {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe().map_err(|e| format!("locate executable: {}", e))?,
    };
    ensure_private_dir(config_dir).map_err(|e| e.to_string())?;
    let log_path = if c.log_path.is_empty() {
        config_dir.join("singbox.log")
    } else {
        std::path::PathBuf::from(&c.log_path)
    };
    if let Some(parent) = log_path.parent() {
        let _ = ensure_private_dir(parent);
    }
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|e| format!("open daemon log {}: {}", log_path.display(), e))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("clone daemon log: {}", e))?;
    let devnull = OpenOptions::new()
        .read(true)
        .open("/dev/null")
        .map_err(|e| format!("open /dev/null: {}", e))?;

    let args = build_args(c);
    let mut cmd = Command::new(exe);
    cmd.args(&args);
    cmd.stdin(Stdio::from(devnull));
    cmd.stdout(Stdio::from(out));
    cmd.stderr(Stdio::from(err));
    let envs: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            let key = k.to_string_lossy();
            !(key.starts_with("MallocStackLogging")
                || key == LOCK_FD_ENV
                || key == CHILD_ENV
                || key == CLASH_SECRET_ENV
                || key == DAEMON_OFF_ENV
                || key == "SINGCTL_KEY"
                || key == "SINGCTL_KEYS"
                || key == "SINGCTL_SUB"
                || key == "SINGCTL_CLASH_SECRET"
                || key == "SINGCTL_PORT"
                || key == "SINGCTL_CLASH_API")
        })
        .collect();
    cmd.env_clear();
    for (k, v) in envs {
        cmd.env(k, v);
    }
    // Hand the lock to the child on a high private descriptor. Low fds (3+)
    // can be used transiently by Rust's own process-spawn plumbing or an
    // embedded test harness, so duplicate to >=64 and clear CLOEXEC there.
    let handed = unsafe { libc::fcntl(lock_fd, libc::F_DUPFD_CLOEXEC, 64) };
    if handed < 0 {
        return Err(format!(
            "duplicate lock descriptor: {}",
            std::io::Error::last_os_error()
        ));
    }
    cmd.env(CHILD_ENV, "1");
    cmd.env(LOCK_FD_ENV, handed.to_string());
    // Always pin the child to the exact config directory resolved by the
    // caller; never let an inherited/unset environment redirect daemon state.
    cmd.env("SINGCTL_CONFIG_DIR", config_dir);
    if !c.clash_secret.is_empty() {
        cmd.env(CLASH_SECRET_ENV, &c.clash_secret);
    }
    if c.mode == "off" {
        cmd.env(DAEMON_OFF_ENV, "1");
    }
    let raw_fd = handed;
    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::setsid();
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    unsafe {
        libc::close(handed);
    }
    let mut child = spawned.map_err(|e| format!("start daemon: {}", e))?;
    // Reap the child in a detached helper thread so it never becomes a zombie
    // while this short-lived parent waits for readiness.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn wait_for_instance(dir: &Path, not_pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(inst) = control::read_instance(dir)
            && inst.pid != not_pid
            && control::is_current(&inst)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

pub fn open_daemon_log(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}
