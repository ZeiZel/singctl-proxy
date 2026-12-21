use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener as TokioUnixListener, UnixStream};

use crate::util::{
    MAX_CONTROL_LINE, MAX_CONTROL_REPLY, atomic_write, euid, now_rfc3339, process_alive,
    unix_peer_uid,
};

pub const FAST_DEADLINE: Duration = Duration::from_secs(15);
pub const SLOW_DEADLINE: Duration = Duration::from_secs(180);

pub fn deadline_for(cmd: &str) -> Duration {
    match cmd.trim().to_ascii_uppercase().as_str() {
        "SUB-LIST" | "SUB-ADD" | "SUB-REMOVE" | "SUB-UPDATE" | "SYSPROXY-STATUS"
        | "SYSPROXY-SET" | "SYSPROXY-CONFIG" | "SYSPROXY-IMPORT" => SLOW_DEADLINE,
        _ => FAST_DEADLINE,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub pid: i32,
    pub mode: String,
    pub started_at: String,
    /// Optional service version used by update restart verification. Older
    /// clients ignore extra fields; omitted if empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cisco_active: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub proxy_bypass: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phys_iface: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub netext_supported: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub netext_available: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub warning: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub protection_active: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub vpn_fail_closed: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Traffic {
    pub up: i64,
    pub down: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub pid: i32,
    pub mode: String,
    pub log_path: String,
    pub control_socket: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clash_api_addr: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clash_secret: String,
    pub started_at: String,
}

pub fn instance_path(dir: &Path) -> PathBuf {
    dir.join("instance.json")
}
pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join("instance.lock")
}
pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("control.sock")
}

pub fn write_instance(dir: &Path, inst: &Instance) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(inst)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    atomic_write(&instance_path(dir), &data, 0o600)
}

pub fn read_instance(dir: &Path) -> io::Result<Instance> {
    let path = instance_path(dir);
    let md = fs::symlink_metadata(&path)?;
    if md.file_type().is_symlink() || !md.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if md.uid() != euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is owned by another user", path.display()),
        ));
    }
    if md.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} has insecure permissions {:04o}",
                path.display(),
                md.mode() & 0o777
            ),
        ));
    }
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn remove_instance(dir: &Path) {
    let _ = fs::remove_file(instance_path(dir));
}

pub fn is_alive(pid: i32) -> bool {
    process_alive(pid)
}

pub fn is_current(inst: &Instance) -> bool {
    if inst.pid <= 0
        || inst.started_at.is_empty()
        || !is_alive(inst.pid)
        || inst.control_socket.is_empty()
    {
        return false;
    }
    match query_status(Path::new(&inst.control_socket)) {
        Ok(st) => st.pid == inst.pid && st.started_at == inst.started_at,
        Err(_) => false,
    }
}

/// Confirms the control path is either absent or a confirmed-stale socket.
/// Ambiguous errors keep the pathname untouched and fail startup safely.
pub fn socket_probe(path: &Path) -> Result<(), String> {
    match StdUnixStream::connect(path) {
        Ok(_) => Err("control socket has a live peer".into()),
        Err(e) => {
            let code = e.raw_os_error().unwrap_or(0);
            if code == libc::ENOENT {
                match fs::symlink_metadata(path) {
                    Err(se) if se.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Ok(_) => return Err("refusing to remove non-socket control pathname".into()),
                    Err(se) => return Err(format!("stat control socket failed: {}", se)),
                }
            }
            if code == libc::ECONNREFUSED {
                match fs::symlink_metadata(path) {
                    Err(se) if se.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Ok(md)
                        if md.file_type().is_socket()
                            && md.uid() == euid()
                            && !md.file_type().is_symlink() =>
                    {
                        return Ok(());
                    }
                    Ok(md) if md.file_type().is_socket() => {
                        return Err(
                            "refusing to remove control socket owned by another user".into()
                        );
                    }
                    Ok(_) => return Err("refusing to remove non-socket control pathname".into()),
                    Err(se) => return Err(format!("stat control socket failed: {}", se)),
                }
            }
            Err(format!("cannot establish socket ownership: {}", e))
        }
    }
}

/// Called with the lifetime lock held before any startup writes: removes only
/// advertisements and sockets proven stale.
pub fn recover_state(dir: &Path) -> Result<(), String> {
    let sock = socket_path(dir);
    socket_probe(&sock)?;
    let inst = instance_path(dir);
    if let Ok(md) = fs::symlink_metadata(&inst) {
        if md.file_type().is_symlink() || !md.is_file() || md.uid() != euid() {
            return Err(format!(
                "refusing to remove advertisement {} (not a regular file owned by the current user)",
                inst.display()
            ));
        }
    }
    for p in [sock, inst] {
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove stale {}: {}", p.display(), e)),
        }
    }
    Ok(())
}

/// Lifetime exclusive lock. Closing the File releases the flock; we never call
/// LOCK_UN explicitly because --daemon shares the same open file description
/// with its adopted child and an explicit unlock would unlock the child too.
pub struct InstanceLock {
    file: File,
}

impl InstanceLock {
    pub fn file(&self) -> &File {
        &self.file
    }
    pub fn raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // File::drop closes the descriptor only.
    }
}

pub fn acquire_instance_lock(dir: &Path) -> Result<InstanceLock, String> {
    if dir.as_os_str().is_empty() {
        return Err("empty config directory".into());
    }
    crate::util::ensure_private_dir(dir).map_err(|e| e.to_string())?;
    let path = lock_path(dir);
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(&path)
        .map_err(|e| format!("open instance lock: {}", e))?;
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(format!(
            "instance already locked: {}",
            io::Error::last_os_error()
        ));
    }
    let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    Ok(InstanceLock { file: f })
}

pub fn adopt_instance_lock(dir: &Path, fd: i32) -> Result<InstanceLock, String> {
    if fd < 3 {
        return Err("invalid inherited lock descriptor".into());
    }
    // Ensure CLOEXEC so later execs (launched apps, helpers) never inherit it.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!(
            "invalid inherited lock descriptor: {}",
            io::Error::last_os_error()
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!(
            "set inherited lock cloexec: {}",
            io::Error::last_os_error()
        ));
    }
    let f = unsafe { File::from_raw_fd(fd) };
    let actual = f
        .metadata()
        .map_err(|e| format!("stat inherited lock: {}", e))?;
    let expected =
        fs::metadata(lock_path(dir)).map_err(|e| format!("stat instance lock: {}", e))?;
    if actual.dev() != expected.dev() || actual.ino() != expected.ino() || !actual.is_file() {
        return Err("inherited descriptor is not the instance lock".into());
    }
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(format!(
            "inherit instance lock: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(InstanceLock { file: f })
}

// ---------------------------------------------------------------------------
// Sync client (used by CLI/ctl and status probing)
// ---------------------------------------------------------------------------

pub fn request(socket_path: &Path, cmd: &str, arg: &str) -> Result<String, String> {
    let mut stream = StdUnixStream::connect(socket_path)
        .map_err(|e| format!("control socket connect failed: {}", e))?;
    let deadline = deadline_for(cmd);
    let _ = stream.set_read_timeout(Some(deadline));
    let _ = stream.set_write_timeout(Some(deadline));
    let line = if arg.is_empty() {
        format!("{}\n", cmd)
    } else {
        format!("{} {}\n", cmd, arg)
    };
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("control socket write failed: {}", e))?;
    let mut buf = Vec::new();
    let mut limited = (&stream).take((MAX_CONTROL_REPLY + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("control socket read failed: {}", e))?;
    if buf.len() > MAX_CONTROL_REPLY {
        return Err("control socket reply too large".into());
    }
    let reply = String::from_utf8_lossy(&buf);
    let reply = reply.trim_end_matches(['\r', '\n']);
    if let Some(err) = reply.strip_prefix("ERR ") {
        return Err(err.to_string());
    }
    Ok(reply.to_string())
}

pub fn stop(socket_path: &Path) -> Result<(), String> {
    let resp = request(socket_path, "STOP", "")?;
    if resp != "OK" {
        return Err(format!("unexpected control reply: {:?}", resp));
    }
    Ok(())
}

pub fn query_status(socket_path: &Path) -> Result<Status, String> {
    let resp = request(socket_path, "STATUS", "")?;
    serde_json::from_str(&resp).map_err(|e| format!("bad status reply {:?}: {}", resp, e))
}

pub fn query_traffic(socket_path: &Path) -> Result<Traffic, String> {
    let resp = request(socket_path, "TRAFFIC", "")?;
    serde_json::from_str(&resp).map_err(|e| format!("bad traffic reply {:?}: {}", resp, e))
}

// ---------------------------------------------------------------------------
// Async control server
// ---------------------------------------------------------------------------

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
pub type Handler = Arc<dyn Fn(String) -> HandlerFuture + Send + Sync>;

#[derive(Clone)]
pub struct Server {
    path: PathBuf,
    handlers: Arc<StdMutex<HashMap<String, Handler>>>,
    listener: Arc<StdMutex<Option<TokioUnixListener>>>,
    expected_uid: u32,
}

impl Server {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            path: socket_path,
            handlers: Arc::new(StdMutex::new(HashMap::new())),
            listener: Arc::new(StdMutex::new(None)),
            expected_uid: euid(),
        }
    }

    pub fn handle<F, Fut>(&self, cmd: &str, f: F)
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        let h: Handler = Arc::new(move |arg| Box::pin(f(arg)));
        self.handlers
            .lock()
            .unwrap()
            .insert(cmd.to_ascii_uppercase(), h);
    }

    pub fn registered(&self) -> Vec<String> {
        let mut v: Vec<String> = self.handlers.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    /// Start listening. Never unlinks a socket that answers; stale paths are
    /// only removed after SocketProbe proves they are dead sockets.
    pub fn start(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            crate::util::ensure_private_dir(parent).map_err(|e| e.to_string())?;
        }
        match socket_probe(&self.path) {
            Ok(()) => {
                if fs::symlink_metadata(&self.path).is_ok() {
                    fs::remove_file(&self.path)
                        .map_err(|e| format!("remove stale control socket: {}", e))?;
                }
            }
            Err(e) => return Err(e),
        }
        let std_listener = StdUnixListener::bind(&self.path)
            .map_err(|e| format!("control socket: bind {}: {}", self.path.display(), e))?;
        fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("control socket: chmod: {}", e))?;
        match fs::symlink_metadata(&self.path) {
            Ok(md) => {
                if md.uid() != euid() || !md.file_type().is_socket() || md.mode() & 0o777 != 0o600 {
                    return Err(format!(
                        "control socket {} failed owner/mode verification",
                        self.path.display()
                    ));
                }
            }
            Err(e) => return Err(format!("control socket stat: {}", e)),
        }
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("control socket nonblocking: {}", e))?;
        let listener = TokioUnixListener::from_std(std_listener)
            .map_err(|e| format!("control socket adopt: {}", e))?;
        *self.listener.lock().unwrap() = Some(listener);
        Ok(())
    }

    /// Serve accepted connections until the listener is closed or aborted.
    /// Call after start() inside a tokio runtime.
    pub async fn serve(self) {
        let listener = self.listener.lock().unwrap().take();
        let Some(listener) = listener else { return };
        loop {
            match listener.accept().await {
                Ok((stream, _addr)) => {
                    let handlers = self.handlers.clone();
                    let expected = self.expected_uid;
                    tokio::spawn(async move {
                        serve_conn(stream, handlers, expected).await;
                    });
                }
                Err(_) => {
                    // EMFILE/transient errors should not kill the daemon; brief
                    // backoff avoids a hot loop.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    pub fn close(&self) {
        let _ = fs::remove_file(&self.path);
    }

    /// Owned listener for callers that spawn serve themselves.
    pub fn take_listener(&self) -> Option<TokioUnixListener> {
        self.listener.lock().unwrap().take()
    }

    pub fn set_listener(&self, listener: TokioUnixListener) {
        *self.listener.lock().unwrap() = Some(listener);
    }
}

async fn serve_conn(
    mut stream: UnixStream,
    handlers: Arc<StdMutex<HashMap<String, Handler>>>,
    expected_uid: u32,
) {
    let fd = stream.as_raw_fd();
    match unix_peer_uid(fd) {
        Ok(uid) if uid == expected_uid => {}
        _ => {
            // Peer credential check failed or belongs to another user: close
            // without executing any command.
            return;
        }
    }
    // Bound reading the request line to FAST_DEADLINE and MAX_CONTROL_LINE.
    let read_result = tokio::time::timeout(FAST_DEADLINE, async {
        let mut buf = Vec::new();
        let mut reader = BufReader::new((&mut stream).take((MAX_CONTROL_LINE + 1) as u64));
        let n = reader.read_until(b'\n', &mut buf).await.unwrap_or(0);
        let _ = n;
        buf
    })
    .await;
    let buf = match read_result {
        Ok(b) => b,
        Err(_) => return,
    };
    if buf.len() > MAX_CONTROL_LINE {
        let _ = stream.write_all(b"ERR request too large\n").await;
        return;
    }
    let line = String::from_utf8_lossy(&buf);
    let line = line.trim_end_matches(['\r', '\n']);
    let (cmd, arg) = match line.split_once(' ') {
        Some((c, a)) => (c.to_ascii_uppercase(), a.to_string()),
        None => (line.to_ascii_uppercase(), String::new()),
    };
    let cmd = cmd.trim().to_string();
    let handler = handlers.lock().unwrap().get(&cmd).cloned();
    let Some(handler) = handler else {
        let _ = stream.write_all(b"ERR unknown command\n").await;
        return;
    };
    let dl = deadline_for(&cmd);
    let result = match tokio::time::timeout(dl, handler(arg)).await {
        Ok(r) => r,
        Err(_) => Err(format!("command {} timed out after {}s", cmd, dl.as_secs())),
    };
    let out = match result {
        Ok(reply) => format!("{}\n", reply),
        Err(err) => {
            let clean = crate::logger::redact_secrets(&err).replace(['\r', '\n'], " ");
            format!("ERR {}\n", clean)
        }
    };
    if out.len() > MAX_CONTROL_REPLY {
        let _ = stream.write_all(b"ERR reply too large\n").await;
    } else {
        let _ = stream.write_all(out.as_bytes()).await;
    }
    let _ = stream.shutdown().await;
}

/// Convenience for tests/daemon: two timestamps making a fresh started_at.
pub fn new_started_at() -> String {
    now_rfc3339()
}

#[allow(dead_code)]
fn _assert_send(_: &dyn Fn(i32) -> i32) {}
