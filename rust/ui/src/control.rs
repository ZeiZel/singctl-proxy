//! Blocking 1.17 control-socket client. Called only from worker threads.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use serde::de::DeserializeOwned;

use crate::types::*;

pub const FAST_DEADLINE: Duration = Duration::from_secs(15);
pub const SLOW_DEADLINE: Duration = Duration::from_secs(180);
const MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LOG_BYTES: u64 = 512 * 1024;
const MAX_LOG_LINES: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketState {
    Alive,
    /// Socket file is missing or a stale socket with no live peer. Only this
    /// state permits an on-demand `singctl --daemon` start.
    Absent,
    /// Ambiguous error (permissions, non-socket path, other I/O). Fail closed.
    Unknown(String),
}

#[derive(Clone, Debug)]
pub struct ControlClient {
    config_dir: PathBuf,
    socket: PathBuf,
}

impl ControlClient {
    pub fn new(config_dir: PathBuf) -> Self {
        let socket = config_dir.join("control.sock");
        Self { config_dir, socket }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Classifies the control socket without starting or signaling anything.
    pub fn socket_state(&self) -> SocketState {
        use std::io::ErrorKind;
        use std::os::unix::fs::FileTypeExt;
        match fs::symlink_metadata(&self.socket) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                    return SocketState::Unknown(format!(
                        "путь {} не является сокетом управления Singctl",
                        self.socket.display()
                    ));
                }
                match UnixStream::connect(&self.socket) {
                    Ok(stream) => {
                        drop(stream);
                        SocketState::Alive
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) =>
                    {
                        SocketState::Absent
                    }
                    Err(e) => SocketState::Unknown(format!(
                        "сокет {} недоступен: {e}",
                        self.socket.display()
                    )),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => SocketState::Absent,
            Err(e) => SocketState::Unknown(format!(
                "не удалось проверить сокет {}: {e}",
                self.socket.display()
            )),
        }
    }

    pub fn request(&self, cmd: &str, arg: &str) -> Result<String, String> {
        let deadline = if cmd.starts_with("SUB-") || cmd.starts_with("SYSPROXY-") {
            SLOW_DEADLINE
        } else {
            FAST_DEADLINE
        };
        self.request_with_deadline(cmd, arg, deadline)
    }

    fn request_with_deadline(
        &self,
        cmd: &str,
        arg: &str,
        deadline: Duration,
    ) -> Result<String, String> {
        if cmd.is_empty() || cmd.contains(['\n', '\r', ' ']) {
            return Err("недопустимое имя команды управления".into());
        }
        if arg.contains(['\n', '\r']) {
            return Err("аргумент команды управления содержит перевод строки".into());
        }
        let mut stream = UnixStream::connect(&self.socket).map_err(|e| {
            format!(
                "нет соединения со службой Singctl ({}): {e}",
                self.socket.display()
            )
        })?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_read_timeout(Some(deadline));
        let mut line = String::with_capacity(cmd.len() + arg.len() + 2);
        line.push_str(cmd);
        if !arg.is_empty() {
            line.push(' ');
            line.push_str(arg);
        }
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .map_err(|e| format!("не удалось отправить команду {cmd}: {e}"))?;
        let _ = stream.flush();
        let mut limited = stream.take(MAX_REPLY_BYTES + 1);
        let mut bytes = Vec::new();
        limited
            .read_to_end(&mut bytes)
            .map_err(|e| format!("не удалось прочитать ответ команды {cmd}: {e}"))?;
        if bytes.len() as u64 > MAX_REPLY_BYTES {
            return Err(format!("ответ команды {cmd} превышает допустимый размер"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("ответ команды {cmd} не является корректным UTF-8"))?;
        let reply = text.trim_end_matches(['\r', '\n']);
        if let Some(err) = reply.strip_prefix("ERR ") {
            return Err(err.to_string());
        }
        Ok(reply.to_string())
    }

    fn json<T: DeserializeOwned>(&self, cmd: &str, arg: &str) -> Result<T, String> {
        let raw = self.request(cmd, arg)?;
        serde_json::from_str(&raw).map_err(|e| format!("некорректный JSON в ответе {cmd}: {e}"))
    }

    fn json_vec<T: DeserializeOwned>(&self, cmd: &str, arg: &str) -> Result<Vec<T>, String> {
        let raw = self.request(cmd, arg)?;
        let value: Option<Vec<T>> = serde_json::from_str(&raw)
            .map_err(|e| format!("некорректный JSON в ответе {cmd}: {e}"))?;
        Ok(value.unwrap_or_default())
    }

    pub fn status(&self) -> Result<DaemonStatus, String> {
        self.json("STATUS", "")
    }

    pub fn traffic(&self) -> Result<Traffic, String> {
        self.json("TRAFFIC", "")
    }

    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        self.expect_ok("MODE", mode)
    }

    pub fn stop_service(&self) -> Result<(), String> {
        self.expect_ok("STOP", "")
    }

    pub fn settings_get(&self) -> Result<Settings, String> {
        self.json("SETTINGS-GET", "")
    }

    pub fn settings_set(&self, settings: &Settings) -> Result<(), String> {
        let payload = serde_json::to_string(settings)
            .map_err(|e| format!("не удалось сериализовать настройки: {e}"))?;
        self.expect_ok("SETTINGS-SET", &payload)
    }

    pub fn keys_get(&self) -> Result<Vec<String>, String> {
        let raw = self.request("KEYS-GET", "")?;
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        Ok(raw
            .split('\n')
            .map(|line| line.trim_end_matches('\r').to_string())
            .filter(|line| !line.is_empty())
            .collect())
    }

    pub fn keys_add(&self, link: &str) -> Result<(), String> {
        self.expect_ok("KEYS-ADD", link.trim())
    }

    pub fn keys_add_config(&self, config: &str) -> Result<(), String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(config.as_bytes());
        self.expect_ok("KEYS-ADD-CONFIG", &encoded)
    }

    pub fn keys_remove(&self, index: usize) -> Result<(), String> {
        self.expect_ok("KEYS-REMOVE", &index.to_string())
    }

    pub fn keys_rename(&self, index: usize, name: &str) -> Result<(), String> {
        let name = name.replace(['\n', '\r'], " ");
        self.expect_ok("KEYS-RENAME", &format!("{index} {}", name.trim()))
    }

    pub fn proxy_group(&self) -> Result<ProxyGroup, String> {
        let mut group: ProxyGroup = self.json("PROXY-GROUP", "")?;
        if group.auto && group.selected.is_empty() {
            group.auto = true;
        }
        Ok(group)
    }

    pub fn proxy_select(&self, tag: &str) -> Result<(), String> {
        self.expect_ok("PROXY-SELECT", tag.trim())
    }

    pub fn sysproxy_status(&self) -> Result<SysProxyStatus, String> {
        self.json("SYSPROXY-STATUS", "")
    }

    pub fn sysproxy_set_mode(&self, mode: &str) -> Result<(), String> {
        let body = serde_json::to_string(&SysProxySetRequest {
            mode: mode.to_string(),
        })
        .map_err(|e| e.to_string())?;
        self.expect_ok("SYSPROXY-SET", &body)
    }

    pub fn sysproxy_config(&self) -> Result<String, String> {
        self.request("SYSPROXY-CONFIG", "")
    }

    pub fn sysproxy_import(&self, text: &str) -> Result<(), String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        self.expect_ok("SYSPROXY-IMPORT", &encoded)
    }

    pub fn sysproxy_reclaim_port(&self) -> Result<(), String> {
        self.expect_ok("SYSPROXY-RECLAIM-PORT", "")
    }

    pub fn sub_list(&self) -> Result<Vec<Subscription>, String> {
        self.json_vec("SUB-LIST", "")
    }

    pub fn sub_add(&self, url: &str) -> Result<(), String> {
        self.expect_ok("SUB-ADD", url.trim())
    }

    pub fn sub_remove(&self, url: &str) -> Result<(), String> {
        self.expect_ok("SUB-REMOVE", url.trim())
    }

    pub fn sub_update(&self) -> Result<i32, String> {
        let raw = self.request("SUB-UPDATE", "")?;
        raw.trim()
            .parse::<i32>()
            .map_err(|_| format!("некорректный ответ SUB-UPDATE: {raw:?}"))
    }

    pub fn proc_list(&self) -> Result<Vec<ProcInfo>, String> {
        self.json_vec("PROC-LIST", "")
    }

    pub fn proc_list_routed(&self) -> Result<Vec<i32>, String> {
        self.json_vec("PROC-LIST-ROUTED", "")
    }

    pub fn proc_route(&self, pid: i32) -> Result<(), String> {
        self.expect_ok("PROC-ROUTE", &pid.to_string())
    }

    pub fn proc_unroute(&self, pid: i32) -> Result<(), String> {
        self.expect_ok("PROC-UNROUTE", &pid.to_string())
    }

    pub fn proc_kill(&self, pid: i32) -> Result<(), String> {
        self.expect_ok("PROC-KILL", &pid.to_string())
    }

    pub fn proc_restart(&self, pid: i32) -> Result<i32, String> {
        let raw = self.request("PROC-RESTART", &pid.to_string())?;
        raw.trim()
            .parse::<i32>()
            .map_err(|_| format!("некорректный PID в ответе PROC-RESTART: {raw:?}"))
    }

    pub fn proc_launch(&self, argv: &[String]) -> Result<i32, String> {
        let body = serde_json::to_string(argv).map_err(|e| e.to_string())?;
        let raw = self.request("PROC-LAUNCH", &body)?;
        raw.trim()
            .parse::<i32>()
            .map_err(|_| format!("некорректный PID в ответе PROC-LAUNCH: {raw:?}"))
    }

    pub fn app_list(&self) -> Result<Vec<Application>, String> {
        self.json_vec("APP-LIST", "")
    }

    pub fn app_list_routed(&self) -> Result<Vec<String>, String> {
        self.json_vec("APP-LIST-ROUTED", "")
    }

    pub fn app_route(&self, bundle_id: &str) -> Result<(), String> {
        self.expect_ok("APP-ROUTE", bundle_id.trim())
    }

    pub fn app_unroute(&self, bundle_id: &str) -> Result<(), String> {
        self.expect_ok("APP-UNROUTE", bundle_id.trim())
    }

    pub fn app_list_proxied(&self) -> Result<Vec<ProxiedApp>, String> {
        self.json_vec("APP-LIST-PROXIED", "")
    }

    pub fn app_launch(&self, bundle_id: &str) -> Result<i32, String> {
        let raw = self.request("APP-LAUNCH", bundle_id.trim())?;
        raw.trim()
            .parse::<i32>()
            .map_err(|_| format!("некорректный PID в ответе APP-LAUNCH: {raw:?}"))
    }

    pub fn app_set_enabled(&self, bundle_id: &str, enabled: bool) -> Result<(), String> {
        let body = serde_json::json!({"bundleID": bundle_id, "enabled": enabled});
        self.expect_ok("APP-SET-ENABLED", &body.to_string())
    }

    pub fn app_remove(&self, bundle_id: &str) -> Result<(), String> {
        self.expect_ok("APP-REMOVE", bundle_id.trim())
    }

    pub fn connections(&self) -> Result<ConnectionsPayload, String> {
        self.json("CONNECTIONS", "")
    }

    pub fn close_connection(&self, id: &str) -> Result<(), String> {
        self.expect_ok("CONNECTION-CLOSE", id.trim())
    }

    pub fn firewall_list(&self) -> Result<Vec<FirewallRule>, String> {
        self.json_vec("FIREWALL-LIST", "")
    }

    pub fn firewall_add(&self, rule: &FirewallRule) -> Result<FirewallRule, String> {
        let body = serde_json::to_string(rule).map_err(|e| e.to_string())?;
        self.json("FIREWALL-ADD", &body)
    }

    pub fn firewall_remove(&self, id: &str) -> Result<(), String> {
        self.expect_ok("FIREWALL-REMOVE", id.trim())
    }

    pub fn console_poll(&self, since: i32) -> Result<Vec<ConsoleLine>, String> {
        self.json_vec("CONSOLE-POLL", &since.to_string())
    }

    fn expect_ok(&self, cmd: &str, arg: &str) -> Result<(), String> {
        let reply = self.request(cmd, arg)?;
        if reply == "OK" {
            Ok(())
        } else {
            Err(format!("неожиданный ответ {cmd}: {reply:?}"))
        }
    }

    /// Reads bounded, redacted daemon log lines that live inside the config
    /// directory. Rejects symlinks, non-regular files and paths outside it.
    pub fn read_log_tail(&self) -> Result<Vec<String>, String> {
        let config_canon = fs::canonicalize(&self.config_dir).map_err(|e| {
            format!(
                "каталог конфигурации {} недоступен: {e}",
                self.config_dir.display()
            )
        })?;
        let mut candidates = Vec::new();
        let inst_path = self.config_dir.join("instance.json");
        if let Ok(meta) = fs::symlink_metadata(&inst_path)
            && meta.file_type().is_file()
            && meta.len() <= 64 * 1024
            && let Ok(data) = fs::read(&inst_path)
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&data)
            && let Some(path) = v.get("log_path").and_then(|v| v.as_str())
        {
            candidates.push(PathBuf::from(path));
        }
        candidates.push(self.config_dir.join("singbox.log"));
        let mut last_error = None;
        let mut found = false;
        for path in candidates {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                last_error = Some(format!(
                    "файл журнала {} отклонён: не обычный файл",
                    path.display()
                ));
                continue;
            }
            let parent = match path.parent() {
                Some(p) => p,
                None => continue,
            };
            let Ok(parent_canon) = fs::canonicalize(parent) else {
                continue;
            };
            if !parent_canon.starts_with(&config_canon) {
                last_error = Some(format!(
                    "файл журнала {} находится вне каталога конфигурации",
                    path.display()
                ));
                continue;
            }
            found = true;
            let len = meta.len();
            let start = len.saturating_sub(MAX_LOG_BYTES);
            let mut file = match fs::File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    last_error = Some(format!("не удалось открыть {}: {e}", path.display()));
                    continue;
                }
            };
            use std::io::{Seek, SeekFrom};
            if let Err(e) = file.seek(SeekFrom::Start(start)) {
                last_error = Some(format!("не удалось прочитать {}: {e}", path.display()));
                continue;
            }
            let mut buf = Vec::new();
            if let Err(e) = file.take(MAX_LOG_BYTES).read_to_end(&mut buf) {
                last_error = Some(format!("не удалось прочитать {}: {e}", path.display()));
                continue;
            }
            let text = String::from_utf8_lossy(&buf);
            let mut lines: Vec<String> = text
                .lines()
                .map(|line| redact_log_line(line.trim_end_matches('\r')))
                .collect();
            if start > 0 && !lines.is_empty() {
                // The first line may be a partial tail of a longer line.
                lines.remove(0);
            }
            if lines.len() > MAX_LOG_LINES {
                lines.drain(0..lines.len() - MAX_LOG_LINES);
            }
            return Ok(lines);
        }
        if found {
            Ok(Vec::new())
        } else if let Some(err) = last_error {
            Err(err)
        } else if config_canon.exists() {
            Ok(Vec::new())
        } else {
            Err(format!(
                "каталог конфигурации {} не найден",
                self.config_dir.display()
            ))
        }
    }
}

/// Redacts share-link credentials and common secret query fields from log
/// lines. Deliberately errs on the side of hiding a token rather than echoing
/// it into the UI or clipboard.
pub fn redact_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for (idx, token) in line.split_inclusive(char::is_whitespace).enumerate() {
        let _ = idx;
        let trimmed = token.trim_end();
        let suffix = &token[trimmed.len()..];
        let lower = trimmed.to_ascii_lowercase();
        let sensitive_scheme = [
            "vless://",
            "vmess://",
            "trojan://",
            "ss://",
            "hysteria://",
            "hysteria2://",
            "hy2://",
            "hy://",
            "tuic://",
            "anytls://",
            "wireguard://",
        ]
        .iter()
        .any(|scheme| lower.contains(scheme));
        let sensitive_param = [
            "secret=",
            "token=",
            "password=",
            "passwd=",
            "private_key=",
            "private-key=",
            "preshared_key=",
            "uuid=",
            "auth=",
        ]
        .iter()
        .any(|key| lower.contains(key));
        let has_url_userinfo = (lower.starts_with("http://") || lower.starts_with("https://"))
            && trimmed
                .split_once("://")
                .map(|(_, rest)| {
                    let host_part = rest.split('/').next().unwrap_or(rest);
                    host_part.contains('@')
                })
                .unwrap_or(false);
        if sensitive_scheme || sensitive_param || has_url_userinfo {
            out.push_str("[скрыто]");
        } else {
            out.push_str(trimmed);
        }
        out.push_str(suffix);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn spawn_socket(
        dir: &Path,
        reply: &'static str,
        capture: Arc<Mutex<Vec<String>>>,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(dir.join("control.sock")).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut s = stream.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap();
                capture
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = s.write_all(reply.as_bytes());
            }
        })
    }

    #[test]
    fn request_frames_one_line_and_strips_err() {
        let tmp = tempfile::tempdir().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let h = spawn_socket(tmp.path(), "ERR bad thing\n", captured.clone());
        let c = ControlClient::new(tmp.path().to_path_buf());
        let err = c.request("KEYS-ADD", "vless://x").unwrap_err();
        assert_eq!(err, "bad thing");
        h.join().unwrap();
        assert_eq!(captured.lock().unwrap()[0], "KEYS-ADD vless://x\n");
        assert!(c.request("STATUS", "a\nb").is_err());
    }

    #[test]
    fn base64_config_import_is_single_line() {
        let tmp = tempfile::tempdir().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let h = spawn_socket(tmp.path(), "OK\n", captured.clone());
        let c = ControlClient::new(tmp.path().to_path_buf());
        c.keys_add_config("[Interface]\nPrivateKey = abcd\n")
            .unwrap();
        h.join().unwrap();
        let line = captured.lock().unwrap()[0].clone();
        assert_eq!(line.matches('\n').count(), 1);
        let body = line.strip_prefix("KEYS-ADD-CONFIG ").unwrap().trim();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "[Interface]\nPrivateKey = abcd\n"
        );
    }

    #[test]
    fn log_tail_stays_inside_config_dir_and_redacts_links() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("singbox.log");
        fs::write(
            &log,
            "INFO started\nDEBUG vless://uuid@host:443?security=reality#node password=hunter2\ntoken=abc\n",
        )
        .unwrap();
        let c = ControlClient::new(tmp.path().to_path_buf());
        let lines = c.read_log_tail().unwrap();
        assert_eq!(lines.len(), 3);
        assert!(!lines.join("\n").contains("uuid@host"));
        assert!(!lines.join("\n").contains("hunter2"));
        assert!(lines[1].contains("[скрыто]"));
        assert!(lines[2].contains("[скрыто]"));

        let outside = tempfile::tempdir().unwrap();
        let outside_log = outside.path().join("other.log");
        fs::write(&outside_log, "secret").unwrap();
        fs::write(
            tmp.path().join("instance.json"),
            serde_json::json!({"log_path": outside_log}).to_string(),
        )
        .unwrap();
        // Outside path is rejected; fallback inside tail still only exposes own log.
        let lines = c.read_log_tail().unwrap();
        assert!(lines.iter().all(|l| !l.contains("secret")));
    }
    #[test]
    fn socket_state_distinguishes_alive_absent_and_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let c = ControlClient::new(tmp.path().to_path_buf());
        assert_eq!(c.socket_state(), SocketState::Absent);
        fs::write(tmp.path().join("control.sock"), b"not a socket").unwrap();
        assert!(matches!(c.socket_state(), SocketState::Unknown(_)));
        fs::remove_file(tmp.path().join("control.sock")).unwrap();

        let listener = UnixListener::bind(tmp.path().join("control.sock")).unwrap();
        assert_eq!(c.socket_state(), SocketState::Alive);
        drop(listener);
        // The pathname remains after close, but no peer answers.
        assert_eq!(c.socket_state(), SocketState::Absent);
    }
}
