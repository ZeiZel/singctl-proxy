//! Runs the same `singctl` executable with the shared update CLI contract.
//! All calls happen on worker threads, never on the GPUI thread.

use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::types::{UpdateActionReply, UpdateCheck};

pub const CHECK_TIMEOUT: Duration = Duration::from_secs(90);
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_UPDATE_STREAM_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct UpdateTimeouts {
    pub check: Duration,
    pub action: Duration,
    pub install: Duration,
}

impl Default for UpdateTimeouts {
    fn default() -> Self {
        Self {
            check: CHECK_TIMEOUT,
            action: ACTION_TIMEOUT,
            install: INSTALL_TIMEOUT,
        }
    }
}

#[derive(Clone, Debug)]
pub struct UpdateRunner {
    program: Option<PathBuf>,
    timeouts: UpdateTimeouts,
    resolve_error: Option<String>,
}

impl UpdateRunner {
    /// Production constructor: invokes `std::env::current_exe()`.
    pub fn from_current_exe() -> Self {
        match std::env::current_exe() {
            Ok(path) => Self {
                program: Some(path),
                timeouts: UpdateTimeouts::default(),
                resolve_error: None,
            },
            Err(e) => Self {
                program: None,
                timeouts: UpdateTimeouts::default(),
                resolve_error: Some(format!(
                    "не удалось определить путь к исполняемому файлу Singctl для обновления: {e}"
                )),
            },
        }
    }

    /// Test constructor: runs the supplied synthetic helper program instead
    /// of the running test binary.
    pub fn with_program(program: PathBuf) -> Self {
        Self {
            program: Some(program),
            timeouts: UpdateTimeouts::default(),
            resolve_error: None,
        }
    }

    pub fn with_timeouts(mut self, timeouts: UpdateTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    pub fn check(&self, auto: bool) -> Result<UpdateCheck, String> {
        let mut args = vec!["check"];
        if auto {
            args.push("--auto");
        }
        args.push("--json");
        let out = self.run_raw(&args, self.timeouts.check)?;
        let parsed: UpdateCheck = match serde_json::from_str(out.stdout.trim()) {
            Ok(parsed) => parsed,
            Err(_) if !out.success => return Err(out.failure_message()),
            Err(_) => {
                return Err(
                    "Некорректный ответ проверки обновлений: ожидался JSON по контракту"
                        .to_string(),
                );
            }
        };
        match parsed.status.as_str() {
            "available" => {
                if parsed.version.trim().is_empty() || parsed.token.trim().is_empty() {
                    return Err(
                        "Проверка обновлений вернула предложение без версии или токена подтверждения"
                            .into(),
                    );
                }
                if parsed.size == 0 {
                    return Err("Проверка обновлений вернула предложение без размера пакета".into());
                }
            }
            "current" | "deferred" | "error" => {}
            other => {
                return Err(format!("Неизвестный статус проверки обновлений: {other:?}"));
            }
        }
        Ok(parsed)
    }

    pub fn install(&self, token: &str) -> Result<UpdateActionReply, String> {
        validate_token(token)?;
        let out = self.run_raw(
            &["install", "--confirm", token, "--json"],
            self.timeouts.install,
        )?;
        let reply = parse_action_output(out, &["installed", "error"])?;
        Ok(reply)
    }

    pub fn later(&self, token: &str) -> Result<UpdateActionReply, String> {
        validate_token(token)?;
        let out = self.run_raw(&["later", token, "--json"], self.timeouts.action)?;
        let reply = parse_action_output(out, &["deferred", "error"])?;
        Ok(reply)
    }

    pub fn skip(&self, token: &str) -> Result<UpdateActionReply, String> {
        validate_token(token)?;
        let out = self.run_raw(&["skip", token, "--json"], self.timeouts.action)?;
        let reply = parse_action_output(out, &["deferred", "error"])?;
        Ok(reply)
    }

    fn run_raw(&self, args: &[&str], timeout: Duration) -> Result<RawOutput, String> {
        let program = self.program.as_ref().ok_or_else(|| {
            self.resolve_error
                .clone()
                .unwrap_or_else(|| "программа обновления недоступна".to_string())
        })?;
        let mut command = Command::new(program);
        command
            .arg("update")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Dedicated process group: timeout cleanup kills only this helper
            // and its descendants, never the GUI or unrelated processes.
            .process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| format!("не удалось запустить встроенное обновление: {e}"))?;
        let helper_pid = child.id();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let pipe_setup = stdout
            .as_ref()
            .map(set_pipe_nonblocking)
            .unwrap_or(Ok(()))
            .and_then(|_| stderr.as_ref().map(set_pipe_nonblocking).unwrap_or(Ok(())));
        if let Err(e) = pipe_setup {
            terminate_helper_group(helper_pid);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("не удалось настроить канал обновления: {e}"));
        }
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let mut out_eof = false;
        let mut err_eof = false;
        let mut out_exceeded = false;
        let mut err_exceeded = false;
        let started = Instant::now();
        let status = loop {
            drain_pipe(&mut stdout, &mut out_buf, &mut out_exceeded, &mut out_eof);
            drain_pipe(&mut stderr, &mut err_buf, &mut err_exceeded, &mut err_eof);
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        terminate_helper_group(helper_pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        // Close our read ends immediately; no reader threads are
                        // joined, so an escaped descendant cannot stretch the
                        // configured timeout.
                        drop(stdout.take());
                        drop(stderr.take());
                        return Err("Операция обновления не завершилась вовремя".into());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    terminate_helper_group(helper_pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(stdout.take());
                    drop(stderr.take());
                    return Err(format!("не удалось дождаться обновления: {e}"));
                }
            }
        };
        // The direct child exited; kill any leftover background descendants
        // that inherited its pipes (same dedicated process group only).
        terminate_helper_group(helper_pid);
        // Drain bytes already buffered in the pipes, then close our ends. All
        // reads are non-blocking and capped, so this cannot hang or grow
        // without bound even if an escaped process keeps a write end open.
        for _ in 0..8 {
            drain_pipe(&mut stdout, &mut out_buf, &mut out_exceeded, &mut out_eof);
            drain_pipe(&mut stderr, &mut err_buf, &mut err_exceeded, &mut err_eof);
            if out_eof && err_eof {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        drop(stdout.take());
        drop(stderr.take());
        let _ = err_exceeded;
        if out_exceeded {
            return Err("Ответ программы обновления превышает допустимый размер".into());
        }
        let stdout = String::from_utf8(out_buf)
            .map_err(|_| "Ответ программы обновления не является корректным UTF-8".to_string())?;
        let stderr = String::from_utf8_lossy(&err_buf).into_owned();
        Ok(RawOutput {
            success: status.success(),
            code: status.code(),
            stdout,
            stderr,
        })
    }
}

fn set_pipe_nonblocking<R: AsRawFd>(reader: &R) -> std::io::Result<()> {
    let fd = reader.as_raw_fd();
    // SAFETY: fd is a live pipe descriptor owned by the child process handle.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: same live descriptor; only O_NONBLOCK is added.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Kills only the process group created for this update helper. Negative PID
/// targets that group; PID 0/1 and our own group are never passed.
fn terminate_helper_group(helper_pid: u32) {
    if helper_pid > 1 && helper_pid <= i32::MAX as u32 {
        // SAFETY: the helper was spawned with process_group(0), so its group
        // id equals helper_pid and contains no unrelated process.
        unsafe {
            libc::kill(-(helper_pid as i32), libc::SIGKILL);
        }
    }
}

fn drain_pipe<R: Read>(
    reader: &mut Option<R>,
    buf: &mut Vec<u8>,
    exceeded: &mut bool,
    eof: &mut bool,
) {
    if *exceeded {
        *reader = None;
        return;
    }
    if *eof || reader.is_none() {
        return;
    }
    {
        let Some(stream) = reader.as_mut() else {
            return;
        };
        loop {
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk) {
                Ok(0) => {
                    *eof = true;
                    break;
                }
                Ok(n) => {
                    let remaining = MAX_UPDATE_STREAM_BYTES.saturating_sub(buf.len());
                    if n > remaining {
                        buf.extend_from_slice(&chunk[..remaining]);
                        *exceeded = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    *eof = true;
                    break;
                }
            }
        }
    }
    if *exceeded {
        // Drop the read end so a writer cannot remain blocked on a full pipe.
        *reader = None;
    }
}

struct RawOutput {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl RawOutput {
    fn failure_message(&self) -> String {
        let detail = crate::control::redact_log_line(self.stderr.trim());
        let detail: String = detail.chars().take(300).collect();
        if detail.is_empty() {
            format!("программа обновления завершилась с кодом {:?}", self.code)
        } else {
            format!("Ошибка обновления: {detail}")
        }
    }
}

fn parse_action_output(
    out: RawOutput,
    allowed_statuses: &[&str],
) -> Result<UpdateActionReply, String> {
    let reply = match parse_action_reply(out.stdout.trim()) {
        Ok(reply) => reply,
        Err(err) => {
            if !out.success {
                return Err(out.failure_message());
            }
            return Err(err);
        }
    };
    if !allowed_statuses.contains(&reply.status.as_str()) {
        return Err(format!(
            "Неожиданный статус операции обновления: {:?}",
            reply.status
        ));
    }
    Ok(reply)
}

fn parse_action_reply(stdout: &str) -> Result<UpdateActionReply, String> {
    let reply: UpdateActionReply = serde_json::from_str(stdout.trim()).map_err(|_| {
        "Некорректный ответ обновления: ожидался JSON {status, message}".to_string()
    })?;
    if reply.status.is_empty() {
        return Err("Ответ обновления не содержит статуса".into());
    }
    Ok(reply)
}

/// Installed executable target captured before replacement. It is verified
/// again after the updater reports success and is the exact path used to spawn
/// the new `singctl gui`; the old GUI is closed only after that spawn succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelaunchTarget {
    path: PathBuf,
}

impl RelaunchTarget {
    pub fn capture_current() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| {
            format!("не удалось определить путь текущего исполняемого файла Singctl: {e}")
        })?;
        Self::capture_from_path(&exe)
    }

    /// Captures from an explicit path (unit tests / embedding). A Linux
    /// `/proc/self/exe` path of an already-unlinked binary may end in
    /// `" (deleted)"`; that suffix is stripped before resolving the path.
    pub fn capture_from_path(path: &Path) -> Result<Self, String> {
        let normalized = normalize_installed_exe_path(path);
        let canonical = fs::canonicalize(&normalized).map_err(|e| {
            format!(
                "установленный исполняемый файл Singctl {} недоступен: {e}",
                normalized.display()
            )
        })?;
        verify_gui_executable(&canonical)?;
        Ok(Self { path: canonical })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verify_after_install(&self) -> Result<(), String> {
        verify_gui_executable(&self.path)
    }

    pub fn spawn_new_gui(&self, config_dir: Option<&Path>) -> Result<(), String> {
        self.verify_after_install()?;
        spawn_gui_relaunch(&self.path, config_dir)
    }
}

/// Strips the Linux procfs suffix `" (deleted)"` from an executable path.
pub fn normalize_installed_exe_path(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = path.as_os_str().as_bytes();
        if let Some(stripped) = bytes.strip_suffix(b" (deleted)") {
            return PathBuf::from(OsString::from_vec(stripped.to_vec()));
        }
    }
    path.to_path_buf()
}

/// The target must be a real, non-empty regular executable file. Symlinks are
/// rejected here because `capture_from_path` already canonicalized the target;
/// a symlink appearing after replacement is unsafe and fails closed.
pub fn verify_gui_executable(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        format!(
            "новый исполняемый файл Singctl {} не найден: {e}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "путь нового Singctl {} не является обычным исполняемым файлом",
            path.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!(
            "новый исполняемый файл Singctl {} пуст",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "новый файл Singctl {} не имеет прав на запуск",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Spawns the verified installed executable as `singctl gui` in a detached
/// process group. No secrets are placed in argv; SINGCTL_CONFIG_DIR is passed
/// explicitly when known so all child state resolves to the same directory.
pub fn spawn_gui_relaunch(target: &Path, config_dir: Option<&Path>) -> Result<(), String> {
    verify_gui_executable(target)?;
    let mut cmd = Command::new(target);
    cmd.arg("gui")
        .env_remove("SINGCTL_UI_PREVIEW")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = config_dir {
        cmd.env("SINGCTL_CONFIG_DIR", dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "не удалось запустить новую версию Singctl {} gui: {e}",
            target.display()
        )
    })?;
    // Reap the child when it eventually exits so it does not linger as a
    // zombie while the old GUI finishes shutting down.
    let _ = thread::Builder::new()
        .name("singctl-gui-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

pub fn validate_token(token: &str) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty()
        || token.len() > 512
        || token.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Некорректный токен подтверждения обновления".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn helper(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("fake-singctl");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn check_uses_shared_args_and_parses_json() {
        let tmp = tempfile::tempdir().unwrap();
        let path = helper(
            tmp.path(),
            r#"printf '%s\n' "$@" > "$(dirname "$0")/args"
printf '%s\n' '{"status":"available","version":"1.19.0","current":"1.18.0","size":100,"notes":"N","url":"https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.19.0","token":"offer-1","message":""}'"#,
        );
        let runner = UpdateRunner::with_program(path);
        let offer = runner.check(true).unwrap();
        assert_eq!(offer.status, "available");
        assert_eq!(offer.token, "offer-1");
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(args, "update\ncheck\n--auto\n--json\n");
    }

    #[test]
    fn install_later_skip_precise_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let path = helper(
            tmp.path(),
            r#"printf '%s\n' "$@" >> "$(dirname "$0")/args"
case "$2" in
  install) printf '%s\n' '{"status":"installed","message":"Готово"}' ;;
  later|skip) printf '%s\n' '{"status":"deferred","message":"Отложено"}' ;;
esac"#,
        );
        let runner = UpdateRunner::with_program(path);
        let r = runner.install("tok-1").unwrap();
        assert!(!r.relaunch_started);
        assert_eq!(r.status, "installed");
        assert_eq!(runner.later("tok-1").unwrap().status, "deferred");
        assert_eq!(runner.skip("tok-1").unwrap().status, "deferred");
        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        assert_eq!(
            args,
            "update\ninstall\n--confirm\ntok-1\n--json\nupdate\nlater\ntok-1\n--json\nupdate\nskip\ntok-1\n--json\n"
        );
        assert!(runner.install("bad token").is_err());
        assert!(runner.install("").is_err());
    }

    #[test]
    fn malformed_or_unknown_reply_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = helper(tmp.path(), r#"printf 'not json\n'"#);
        let runner = UpdateRunner::with_program(path);
        assert!(runner.check(true).is_err());
        let path = helper(
            tmp.path(),
            r#"printf '{"status":"proceed","version":"1"}\n'"#,
        );
        assert!(UpdateRunner::with_program(path).check(false).is_err());
    }

    #[test]
    fn timeout_kills_helper() {
        let tmp = tempfile::tempdir().unwrap();
        let path = helper(tmp.path(), "sleep 5");
        let runner = UpdateRunner::with_program(path).with_timeouts(UpdateTimeouts {
            check: Duration::from_millis(80),
            action: Duration::from_millis(80),
            install: Duration::from_millis(80),
        });
        let started = Instant::now();
        let err = runner.check(true).unwrap_err();
        assert!(err.contains("вовремя"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    #[test]
    fn json_error_reply_is_parsed_even_with_nonzero_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = helper(
            tmp.path(),
            r#"printf '%s\n' '{"status":"error","message":"не хватает места"}'
exit 1"#,
        );
        let runner = UpdateRunner::with_program(path);
        let reply = runner.install("tok-1").unwrap();
        assert_eq!(reply.status, "error");
        assert_eq!(reply.message, "не хватает места");
        let check = runner.check(true).unwrap();
        assert_eq!(check.status, "error");
    }

    #[test]
    fn non_json_nonzero_exit_uses_redacted_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let path = helper(
            tmp.path(),
            r#"printf 'failed with password=hunter2\n' >&2
exit 3"#,
        );
        let runner = UpdateRunner::with_program(path);
        let err = runner.install("tok-1").unwrap_err();
        assert!(err.contains("Ошибка обновления"));
        assert!(err.contains("[скрыто]"));
        assert!(!err.contains("hunter2"));
        assert!(!err.contains("password="));
    }
    #[test]
    fn deleted_procfs_suffix_is_normalized_and_captured() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("singctl");
        fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let deleted = PathBuf::from(format!("{} (deleted)", exe.display()));
        assert_eq!(normalize_installed_exe_path(&deleted), exe);
        let target = RelaunchTarget::capture_from_path(&deleted).unwrap();
        assert_eq!(target.path(), fs::canonicalize(&exe).unwrap());
        target.verify_after_install().unwrap();
        let plain = normalize_installed_exe_path(&exe);
        assert_eq!(plain, exe);
    }

    #[test]
    fn invalid_relaunch_executables_fail_verification() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let no_exec = tmp.path().join("noexec");
        fs::write(&no_exec, b"data").unwrap();
        fs::set_permissions(&no_exec, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(RelaunchTarget::capture_from_path(&no_exec).is_err());
        assert!(verify_gui_executable(&tmp.path().join("missing")).is_err());
        let real = tmp.path().join("real");
        fs::write(&real, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(verify_gui_executable(&link).is_err());
    }

    #[test]
    fn spawn_gui_relaunch_runs_verified_path_with_gui_and_config_env_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("marker");
        let script = tmp.path().join("fake-installed-singctl");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}.args\"\nprintf '%s\\n' \"$SINGCTL_CONFIG_DIR\" > \"{}.env\"\n",
                marker.display(),
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let config = tmp.path().join("cfg");
        spawn_gui_relaunch(&script, Some(&config)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while (!marker.with_extension("args").exists() || !marker.with_extension("env").exists())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        let args = fs::read_to_string(marker.with_extension("args")).unwrap();
        let env = fs::read_to_string(marker.with_extension("env")).unwrap();
        assert_eq!(args, "gui\n");
        assert_eq!(env, format!("{}\n", config.display()));
        assert!(spawn_gui_relaunch(&tmp.path().join("missing"), Some(&config)).is_err());
    }
    #[test]
    fn timeout_kills_helper_process_group_and_descendant() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("child-survived");
        let path = tmp.path().join("fake-singctl");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n( sleep 0.4; printf survived > \"{}\" ) &\nwait\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let runner = UpdateRunner::with_program(path).with_timeouts(UpdateTimeouts {
            check: Duration::from_millis(60),
            action: Duration::from_millis(60),
            install: Duration::from_millis(60),
        });
        let started = Instant::now();
        let err = runner.check(true).unwrap_err();
        assert!(err.contains("вовремя"));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "timeout must not wait for descendant pipes"
        );
        thread::sleep(Duration::from_millis(600));
        assert!(
            !marker.exists(),
            "background descendant must be killed with helper's process group"
        );
    }

    #[test]
    fn successful_helper_exit_is_bounded_when_descendant_keeps_pipes_open() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("normal-child-survived");
        let path = tmp.path().join("fake-singctl");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n( sleep 0.5; printf survived > \"{}\" ) &\nprintf '%s\\n' '{{\"status\":\"current\",\"version\":\"1.18.0\",\"current\":\"1.18.0\",\"size\":0,\"notes\":\"\",\"url\":\"\",\"token\":\"\",\"message\":\"ok\"}}'\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let runner = UpdateRunner::with_program(path);
        let started = Instant::now();
        let reply = runner.check(false).unwrap();
        assert_eq!(reply.status, "current");
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "successful exit must not wait for surviving child pipes"
        );
        thread::sleep(Duration::from_millis(650));
        assert!(
            !marker.exists(),
            "normal completion must clean up helper process group descendants"
        );
    }
}
