use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::util::now_rfc3339;

pub const MAX_LOG_BYTES: u64 = 8 << 20; // 8 MiB

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub id: i64,
    pub pid: i32,
    pub app: String,
    pub stream: String,
    pub text: String,
}

struct Inner {
    path: Option<PathBuf>,
    file: Option<BufWriter<File>>,
    console: Vec<ConsoleEntry>,
    console_seq: i64,
    stream_stdout: bool,
    verbose: bool,
}

pub struct Logger {
    inner: Mutex<Inner>,
}

impl Logger {
    pub fn new(path: Option<PathBuf>, stream_stdout: bool) -> Self {
        if let Some(p) = &path {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = rotate_log_if_large(p, MAX_LOG_BYTES);
            // Pre-create 0600 (log may include hosts but not secrets).
            if let Ok(f) = OpenOptions::new().create(true).append(true).open(p) {
                drop(f);
            }
        }
        Self {
            inner: Mutex::new(Inner {
                path,
                file: None,
                console: Vec::new(),
                console_seq: 0,
                stream_stdout,
                verbose: false,
            }),
        }
    }

    pub fn set_stream_stdout(&self, v: bool) {
        self.inner.lock().unwrap().stream_stdout = v;
    }

    pub fn set_verbose(&self, v: bool) {
        self.inner.lock().unwrap().verbose = v;
    }

    pub fn verbose(&self) -> bool {
        self.inner.lock().unwrap().verbose
    }

    pub fn log(&self, level: &str, message: &str) {
        let line = format!(
            "{} {} {}",
            now_rfc3339(),
            level.to_ascii_uppercase(),
            sanitize_log_line(message)
        );
        let mut inner = self.inner.lock().unwrap();
        if inner.stream_stdout {
            println!("{}", line);
        }
        if let Some(path) = inner.path.clone() {
            if inner.file.is_none() {
                if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
                    inner.file = Some(BufWriter::new(f));
                }
            }
            if let Some(w) = inner.file.as_mut() {
                let _ = writeln!(w, "{}", line);
                let _ = w.flush();
            }
        }
    }

    pub fn info(&self, message: &str) {
        self.log("INFO", message);
    }
    pub fn warn(&self, message: &str) {
        self.log("WARN", message);
    }
    pub fn error(&self, message: &str) {
        self.log("ERROR", message);
    }

    pub fn append_console(&self, pid: i32, app: &str, stream: &str, text: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.console_seq += 1;
        let id = inner.console_seq;
        inner.console.push(ConsoleEntry {
            id,
            pid,
            app: app.to_string(),
            stream: stream.to_string(),
            text: sanitize_log_line(text),
        });
        if inner.console.len() > 2000 {
            let drop_n = inner.console.len() - 2000;
            inner.console.drain(0..drop_n);
        }
    }

    pub fn console_since(&self, since: i64) -> Vec<ConsoleEntry> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<ConsoleEntry> = inner
            .console
            .iter()
            .filter(|e| e.id > since)
            .cloned()
            .collect();
        if out.len() > 500 {
            let start = out.len() - 500;
            out = out[start..].to_vec();
        }
        out
    }

    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(w) = inner.file.as_mut() {
            let _ = w.flush();
        }
        inner.file = None;
    }
}

pub fn rotate_log_if_large(path: &Path, cap: u64) {
    let Ok(fi) = fs::metadata(path) else {
        return;
    };
    if fi.len() <= cap {
        return;
    }
    let rolled = PathBuf::from(format!("{}.1", path.display()));
    let _ = fs::rename(path, rolled);
}

pub fn sanitize_log_line(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(4096)
        .collect()
}

/// Remove obvious credential material from text destined for user-facing
/// errors/logs (share links, UUIDs and long base64 secrets).
pub fn redact_secrets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Redact well-known share-link schemes and their entire token.
        let rest = &s[i..];
        let lower = rest.to_ascii_lowercase();
        let mut matched_scheme = None;
        for scheme in [
            "vless://",
            "vmess://",
            "trojan://",
            "ss://",
            "hysteria2://",
            "hy2://",
            "hysteria://",
            "hy://",
            "tuic://",
            "anytls://",
        ] {
            if lower.starts_with(scheme) {
                matched_scheme = Some(scheme.len());
                break;
            }
        }
        if matched_scheme.is_some() {
            out.push_str("<redacted-key>");
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        // Redact canonical UUIDs embedded in parse errors.
        if i + 36 <= bytes.len() && bytes[i..i + 36].iter().all(|b| b.is_ascii()) {
            let cand = &s[i..i + 36];
            if is_uuid_text(cand) {
                out.push_str("<redacted-id>");
                i += 36;
                continue;
            }
        }
        // Redact subscription URLs (panel tokens live in path/query).
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let mut end = 0usize;
            for (idx, c) in rest.char_indices() {
                if c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | ']') {
                    break;
                }
                end = idx + c.len_utf8();
            }
            let token = &rest[..end.max(1)];
            out.push_str(&redact_url_token(token));
            i += end.max(1);
            continue;
        }
        // Redact WireGuard PrivateKey values on a line.
        if lower.starts_with("privatekey") {
            let line_end = rest.find('\n').unwrap_or(rest.len());
            out.push_str("<redacted-wireguard-key>");
            i += line_end;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_url_token(token: &str) -> String {
    match url::Url::parse(token) {
        Ok(u) => {
            let scheme = u.scheme();
            let host = u.host_str().unwrap_or("<redacted-host>");
            let mut s = format!("{}://{}", scheme, host);
            let path = u.path();
            let segments: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
            if !segments.is_empty() {
                s.push('/');
                for seg in &segments[..segments.len() - 1] {
                    s.push_str(seg);
                    s.push('/');
                }
                s.push_str("<redacted>");
            } else if !path.is_empty() {
                s.push('/');
            }
            if u.query().is_some() {
                s.push_str("?<redacted>");
            }
            if u.fragment().is_some() {
                s.push_str("#<redacted>");
            }
            s
        }
        Err(_) => "<redacted-url>".to_string(),
    }
}

fn is_uuid_text(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &c) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}
