use crate::files::{FILE_MODE, MAX_STATE_BYTES, atomic_write, ensure_private_dir, read_limited};
use crate::neetext::{ExtensionControl, ExtensionState, bundle_id_for_path};
use crate::netstate::TargetOs;
use crate::osrun::CommandRunner;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcInfo {
    #[serde(rename = "PID")]
    pub pid: u32,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Ports")]
    pub ports: String,
    #[serde(rename = "Children")]
    pub children: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawProcess {
    pub pid: u32,
    pub name: String,
    pub ports: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Application {
    pub name: String,
    #[serde(rename = "bundleID")]
    pub bundle_id: String,
    pub running: bool,
    pub pids: Vec<u32>,
}

pub trait ProcessProvider: Send + Sync {
    fn list_processes(&self) -> Result<Vec<ProcInfo>, String>;
    fn bundle_id_for_pid(&self, pid: u32) -> Option<String>;
    fn process_argv(&self, pid: u32) -> Result<Vec<String>, String>;

    fn list_applications(&self) -> Result<Vec<Application>, String> {
        let rows = self.list_processes()?;
        let mut by_id: BTreeMap<String, Application> = BTreeMap::new();
        for row in rows {
            let Some(id) = self.bundle_id_for_pid(row.pid) else {
                continue;
            };
            let entry = by_id.entry(id.clone()).or_insert_with(|| Application {
                name: row.name.clone(),
                bundle_id: id,
                running: true,
                pids: Vec::new(),
            });
            entry.pids.push(row.pid);
        }
        let mut out: Vec<Application> = by_id.into_values().collect();
        out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.bundle_id.cmp(&b.bundle_id))
        });
        Ok(out)
    }

    fn running_pids_for_bundle(&self, bundle_id: &str) -> Result<Vec<u32>, String> {
        let rows = self.list_processes()?;
        let mut out = Vec::new();
        for row in rows {
            if self.bundle_id_for_pid(row.pid).as_deref() == Some(bundle_id) {
                out.push(row.pid);
            }
        }
        out.sort_unstable();
        Ok(out)
    }
}

pub trait ProcessSignals: Send + Sync {
    fn terminate(&self, pid: u32) -> Result<(), String>;
}

pub trait ProcessLauncher: Send + Sync {
    fn launch(
        &self,
        argv: &[String],
        env: &[(String, String)],
        cwd: Option<&Path>,
        user: Option<&LaunchUser>,
    ) -> Result<u32, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchUser {
    pub uid: u32,
    pub gid: u32,
    pub name: String,
    pub home: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ProxyEndpoints {
    pub socks_port: u16,
    pub http_port: u16,
}

impl ProxyEndpoints {
    pub fn normalized(self) -> Self {
        let socks = if self.socks_port == 0 {
            1080
        } else {
            self.socks_port
        };
        let http = if self.http_port == 0 {
            2080
        } else {
            self.http_port
        };
        Self {
            socks_port: socks,
            http_port: http,
        }
    }

    pub fn socks_addr(self) -> String {
        let n = self.normalized();
        format!("127.0.0.1:{}", n.socks_port)
    }

    pub fn http_addr(self) -> String {
        let n = self.normalized();
        format!("127.0.0.1:{}", n.http_port)
    }
}

pub fn proxy_env(proxy: ProxyEndpoints) -> Vec<(String, String)> {
    let http_url = format!("http://{}", proxy.http_addr());
    let socks_url = format!("socks5h://{}", proxy.socks_addr());
    vec![
        ("HTTP_PROXY".to_string(), http_url.clone()),
        ("http_proxy".to_string(), http_url.clone()),
        ("HTTPS_PROXY".to_string(), http_url.clone()),
        ("https_proxy".to_string(), http_url),
        ("ALL_PROXY".to_string(), socks_url.clone()),
        ("all_proxy".to_string(), socks_url),
    ]
}

pub fn app_label(arg: &str) -> String {
    if arg.is_empty() {
        return String::new();
    }
    let base = Path::new(arg)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg)
        .to_ascii_lowercase();
    let base = base.strip_suffix(".app").unwrap_or(&base);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    base.to_string()
}

pub fn chromium_proxy_args(argv: &[String], socks_addr: &str) -> Vec<String> {
    if argv.is_empty() || socks_addr.is_empty() {
        return argv.to_vec();
    }
    const CHROMIUM_APPS: &[&str] = &[
        "cursor",
        "code",
        "vscode",
        "chrome",
        "google chrome",
        "chromium",
        "brave",
        "zen",
        "electron",
        "slack",
        "discord",
        "claude",
    ];
    let label = app_label(&argv[0]);
    if !CHROMIUM_APPS.contains(&label.as_str()) {
        return argv.to_vec();
    }
    if argv[1..]
        .iter()
        .any(|a| a == "--proxy-server" || a.starts_with("--proxy-server="))
    {
        return argv.to_vec();
    }
    let mut out = argv.to_vec();
    out.push(format!("--proxy-server=socks5://{socks_addr}"));
    out
}

pub fn electron_env(argv: &[String]) -> Vec<(String, String)> {
    if argv.is_empty() {
        return Vec::new();
    }
    const CHROMIUM_APPS: &[&str] = &[
        "cursor",
        "code",
        "vscode",
        "chrome",
        "google chrome",
        "chromium",
        "brave",
        "zen",
        "electron",
        "slack",
        "discord",
        "claude",
    ];
    if CHROMIUM_APPS.contains(&app_label(&argv[0]).as_str()) {
        vec![("NODE_USE_ENV_PROXY".to_string(), "1".to_string())]
    } else {
        Vec::new()
    }
}

pub fn strip_malloc_stack_logging(
    env: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    env.into_iter()
        .filter(|(k, _)| !k.starts_with("MallocStackLogging"))
        .collect()
}

pub type LaunchEnv = Vec<(String, String)>;

pub fn build_fallback_launch_plan(
    argv: &[String],
    proxy: ProxyEndpoints,
) -> Result<(Vec<String>, LaunchEnv), String> {
    if argv.is_empty() {
        return Err("empty command".to_string());
    }
    if argv.iter().any(|a| a.contains('\0')) {
        return Err("launch argv contains NUL byte".to_string());
    }
    let argv = chromium_proxy_args(argv, &proxy.socks_addr());
    let mut env = proxy_env(proxy);
    env.extend(electron_env(&argv));
    Ok((argv, env))
}

pub fn ports_string(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|p| format!(":{p}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn local_port_from_name(name: &str) -> Option<u16> {
    let local = name.split("->").next().unwrap_or(name);
    let local = local.split(' ').next().unwrap_or(local);
    let (_, port) = local.rsplit_once(':')?;
    port.parse::<u16>().ok().filter(|p| *p != 0)
}

pub fn dedup_sort_ports(ports: &[u16]) -> Vec<u16> {
    let set: BTreeSet<u16> = ports.iter().copied().collect();
    set.into_iter().collect()
}

pub fn parse_lsof_fields(data: &str) -> Vec<RawProcess> {
    let mut by_pid: BTreeMap<u32, RawProcess> = BTreeMap::new();
    let mut order: Vec<u32> = Vec::new();
    let mut cur: Option<u32> = None;
    for line in data.lines() {
        if line.is_empty() {
            continue;
        }
        let tag = line.as_bytes()[0] as char;
        let val = &line[1..];
        match tag {
            'p' => match val.parse::<u32>() {
                Ok(pid) => {
                    cur = Some(pid);
                    if let std::collections::btree_map::Entry::Vacant(e) = by_pid.entry(pid) {
                        e.insert(RawProcess {
                            pid,
                            name: String::new(),
                            ports: Vec::new(),
                        });
                        order.push(pid);
                    }
                }
                Err(_) => cur = None,
            },
            'c' => {
                if let Some(pid) = cur
                    && let Some(p) = by_pid.get_mut(&pid)
                {
                    p.name = val.to_string();
                }
            }
            'n' => {
                if let Some(pid) = cur
                    && let Some(p) = by_pid.get_mut(&pid)
                    && let Some(port) = local_port_from_name(val)
                {
                    p.ports.push(port);
                }
            }
            _ => {}
        }
    }
    let mut out: Vec<RawProcess> = order
        .into_iter()
        .filter_map(|pid| by_pid.remove(&pid))
        .map(|mut p| {
            p.ports = dedup_sort_ports(&p.ports);
            p
        })
        .collect();
    out.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.pid.cmp(&b.pid))
    });
    out
}

fn base_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

pub fn parse_ps_ppid(data: &str) -> (BTreeMap<u32, u32>, BTreeMap<u32, String>) {
    let mut ppid = BTreeMap::new();
    let mut name = BTreeMap::new();
    for line in data.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((pid_s, rest)) = line.split_once(' ') else {
            continue;
        };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((parent_s, comm)) = rest.split_once(' ') else {
            continue;
        };
        let Ok(parent) = parent_s.parse::<u32>() else {
            continue;
        };
        ppid.insert(pid, parent);
        name.insert(pid, base_name(comm.trim()));
    }
    (ppid, name)
}

fn launcher_name(name: &str) -> bool {
    matches!(
        name.trim(),
        "launchd"
            | "systemd"
            | "init"
            | "login"
            | "bash"
            | "zsh"
            | "sh"
            | "fish"
            | "dash"
            | "tmux"
            | "tmux: server"
            | "screen"
            | "sshd"
            | "(sd-pam)"
            | "containerd-shim"
            | "runc"
    )
}

pub fn app_base(name: &str) -> String {
    let mut n = name.trim().to_string();
    loop {
        if let Some(i) = n.rfind(" (")
            && n.ends_with(')')
        {
            n = n[..i].trim().to_string();
            continue;
        }
        break;
    }
    let stripped = n.strip_suffix(" Helper").unwrap_or(&n).trim();
    stripped.to_ascii_lowercase()
}

fn same_app(a: &str, b: &str) -> bool {
    let ba = app_base(a);
    !ba.is_empty() && ba == app_base(b)
}

pub fn app_root(pid: u32, ppid: &BTreeMap<u32, u32>, name: &BTreeMap<u32, String>) -> u32 {
    let mut root = pid;
    let mut seen = BTreeSet::new();
    seen.insert(pid);
    loop {
        let Some(&parent) = ppid.get(&root) else {
            return root;
        };
        if parent == 0 || parent == 1 || seen.contains(&parent) {
            return root;
        }
        let Some(root_name) = name.get(&root) else {
            return root;
        };
        let Some(parent_name) = name.get(&parent) else {
            return root;
        };
        if launcher_name(parent_name) || !same_app(root_name, parent_name) {
            return root;
        }
        seen.insert(parent);
        root = parent;
    }
}

pub fn group_apps(
    procs: &[RawProcess],
    ppid: &BTreeMap<u32, u32>,
    mut name: BTreeMap<u32, String>,
) -> Vec<ProcInfo> {
    struct Acc {
        ports: Vec<u16>,
        kids: BTreeSet<u32>,
    }
    let mut by_root: BTreeMap<u32, Acc> = BTreeMap::new();
    let mut order: Vec<u32> = Vec::new();
    for p in procs {
        let root = app_root(p.pid, ppid, &name);
        let entry = by_root.entry(root).or_insert_with(|| {
            order.push(root);
            Acc {
                ports: Vec::new(),
                kids: BTreeSet::new(),
            }
        });
        entry.ports.extend(p.ports.iter().copied());
        if p.pid != root {
            entry.kids.insert(p.pid);
        } else {
            name.entry(root).or_insert_with(|| p.name.clone());
        }
    }
    let mut out: Vec<ProcInfo> = order
        .into_iter()
        .map(|root| {
            let a = &by_root[&root];
            let disp = name
                .get(&root)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("PID {root}"));
            let ports = dedup_sort_ports(&a.ports);
            ProcInfo {
                pid: root,
                name: disp,
                ports: ports_string(&ports),
                children: a.kids.len(),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.pid.cmp(&b.pid))
    });
    out
}

pub struct MacProcessProvider {
    runner: Arc<dyn CommandRunner>,
}

impl MacProcessProvider {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<crate::osrun::CommandOutput, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.runner.run(program, &args, None)
    }
}

impl ProcessProvider for MacProcessProvider {
    fn list_processes(&self) -> Result<Vec<ProcInfo>, String> {
        let out = self.run("/usr/sbin/lsof", &["-nP", "-FpcPn", "-iTCP"])?;
        if !out.success() && out.stdout.is_empty() {
            return Err(format!(
                "proclist: lsof failed (exit {}): {}",
                out.status,
                out.stderr.trim()
            ));
        }
        let procs = parse_lsof_fields(&out.stdout);
        let ps_out = self.run("/bin/ps", &["-axww", "-o", "pid=,ppid=,comm="]);
        let (ppid, name) = match ps_out {
            Ok(o) if o.success() => parse_ps_ppid(&o.stdout),
            _ => (BTreeMap::new(), BTreeMap::new()),
        };
        Ok(group_apps(&procs, &ppid, name))
    }

    fn bundle_id_for_pid(&self, pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let pid_s = pid.to_string();
        let out = self.run("/bin/ps", &["-o", "comm=", "-p", &pid_s]).ok()?;
        if !out.success() {
            return None;
        }
        let path = out.stdout.trim();
        if path.is_empty() {
            return None;
        }
        bundle_id_for_path(Path::new(path))
    }

    fn process_argv(&self, pid: u32) -> Result<Vec<String>, String> {
        if pid == 0 {
            return Err("pid 0 not found".to_string());
        }
        let pid_s = pid.to_string();
        let out = self.run("/bin/ps", &["-p", &pid_s, "-o", "args="])?;
        if !out.success() {
            return Err(format!(
                "read argv of pid {pid}: ps exit {}: {}",
                out.status,
                out.stderr.trim()
            ));
        }
        let line = out.stdout.trim();
        if line.is_empty() {
            return Err(format!("read argv of pid {pid}: pid {pid} not found"));
        }
        Ok(line.split_whitespace().map(|s| s.to_string()).collect())
    }
}

pub fn parse_proc_net_ports(data: &str) -> BTreeMap<u64, u16> {
    let mut out = BTreeMap::new();
    for (i, line) in data.lines().enumerate() {
        if i == 0 {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let Some((_, port_hex)) = f[1].rsplit_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port_hex, 16) else {
            continue;
        };
        let Ok(inode) = f[9].parse::<u64>() else {
            continue;
        };
        if inode != 0 {
            out.insert(inode, port);
        }
    }
    out
}

/// Native Linux process enumeration from a /proc-like root. Only TCP sockets
/// with visible inodes are included; the root is injectable so tests use a
/// synthetic tree and never inspect the host.
pub struct LinuxProcProcessProvider {
    proc_root: PathBuf,
}

impl LinuxProcProcessProvider {
    pub fn new(proc_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
        }
    }
}

impl ProcessProvider for LinuxProcProcessProvider {
    fn list_processes(&self) -> Result<Vec<ProcInfo>, String> {
        let mut port_map: BTreeMap<u64, u16> = BTreeMap::new();
        for name in ["tcp", "tcp6"] {
            if let Ok(data) = std::fs::read_to_string(self.proc_root.join("net").join(name)) {
                port_map.extend(parse_proc_net_ports(&data));
            }
        }
        let entries = std::fs::read_dir(&self.proc_root)
            .map_err(|e| format!("proclist: read {}: {e}", self.proc_root.display()))?;
        let mut ppid = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut procs: Vec<RawProcess> = Vec::new();
        for entry in entries.flatten() {
            let Some(fname) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            let Ok(pid) = fname.parse::<u32>() else {
                continue;
            };
            let pdir = entry.path();
            let comm = std::fs::read_to_string(pdir.join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| format!("PID {pid}"));
            names.insert(pid, comm.clone());
            if let Ok(stat) = std::fs::read_to_string(pdir.join("stat"))
                && let Some(close) = stat.rfind(')')
            {
                let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
                if rest.len() >= 2
                    && let Ok(parent) = rest[1].parse::<u32>()
                {
                    ppid.insert(pid, parent);
                }
            }
            let mut ports = Vec::new();
            if let Ok(fds) = std::fs::read_dir(pdir.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(target) = std::fs::read_link(fd.path()) {
                        let s = target.to_string_lossy();
                        if let Some(inode_s) =
                            s.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']'))
                            && let Ok(inode) = inode_s.parse::<u64>()
                            && let Some(port) = port_map.get(&inode)
                        {
                            ports.push(*port);
                        }
                    }
                }
            }
            if !ports.is_empty() {
                procs.push(RawProcess {
                    pid,
                    name: comm,
                    ports,
                });
            }
        }
        procs.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.pid.cmp(&b.pid))
        });
        Ok(group_apps(&procs, &ppid, names))
    }

    fn bundle_id_for_pid(&self, _pid: u32) -> Option<String> {
        None
    }

    fn process_argv(&self, pid: u32) -> Result<Vec<String>, String> {
        if pid == 0 {
            return Err("pid 0 not found".to_string());
        }
        let p = self.proc_root.join(pid.to_string()).join("cmdline");
        let data = std::fs::read(&p)
            .map_err(|e| format!("read argv of pid {pid}: {}: {e}", p.display()))?;
        let argv: Vec<String> = data
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if argv.is_empty() {
            return Err(format!("read argv of pid {pid}: empty command line"));
        }
        Ok(argv)
    }
}

pub struct SystemSignals;

impl ProcessSignals for SystemSignals {
    fn terminate(&self, pid: u32) -> Result<(), String> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Err(format!("refusing to signal invalid pid {pid}"));
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if rc != 0 {
            return Err(format!(
                "terminate pid {pid}: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

pub struct SystemLauncher;

fn resolve_executable(name: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    if name.contains('/') {
        let p = PathBuf::from(name);
        let meta = std::fs::metadata(&p).map_err(|e| format!("launch {name}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("launch {name}: not a regular file"));
        }
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!("launch {name}: permission denied (not executable)"));
        }
        return Ok(p);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(name);
            if let Ok(meta) = std::fs::metadata(&cand)
                && meta.is_file()
                && meta.permissions().mode() & 0o111 != 0
            {
                return Ok(cand);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut dirs = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Applications"));
        }
        let want = if name.to_ascii_lowercase().ends_with(".app") {
            name.to_ascii_lowercase()
        } else {
            format!("{}.app", name.to_ascii_lowercase())
        };
        for d in dirs {
            if let Ok(entries) = std::fs::read_dir(&d) {
                for e in entries.flatten() {
                    if e.file_name().to_string_lossy().to_ascii_lowercase() == want
                        && let Some(exe) = crate::neetext::mac_bundle_exe(&e.path())
                    {
                        return Ok(exe);
                    }
                }
            }
        }
    }
    Err(format!("{name:?}: executable file not found in PATH"))
}

impl ProcessLauncher for SystemLauncher {
    fn launch(
        &self,
        argv: &[String],
        env: &[(String, String)],
        cwd: Option<&Path>,
        user: Option<&LaunchUser>,
    ) -> Result<u32, String> {
        if argv.is_empty() {
            return Err("empty command".to_string());
        }
        if argv.iter().any(|a| a.contains('\0')) {
            return Err("launch argv contains NUL byte".to_string());
        }
        let program = resolve_executable(&argv[0])?;
        let mut cmd = Command::new(&program);
        cmd.args(&argv[1..]);
        let parent_env: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let mut merged = strip_malloc_stack_logging(parent_env);
        if let Some(u) = user {
            let overrides = [
                ("HOME", u.home.clone()),
                ("USER", u.name.clone()),
                ("LOGNAME", u.name.clone()),
            ];
            merged
                .retain(|(k, _)| !k.starts_with("SUDO_") && !overrides.iter().any(|(o, _)| o == k));
            for (k, v) in overrides {
                if !v.is_empty() {
                    merged.push((k.to_string(), v));
                }
            }
        }
        for (k, v) in env {
            merged.retain(|(ek, _)| ek != k);
            merged.push((k.clone(), v.clone()));
        }
        cmd.env_clear();
        for (k, v) in &merged {
            cmd.env(k, v);
        }
        if let Some(u) = user {
            if !u.home.is_empty() {
                cmd.current_dir(&u.home);
            }
            let euid = unsafe { libc::geteuid() };
            if euid == 0 && u.uid > 0 {
                use std::os::unix::process::CommandExt;
                cmd.uid(u.uid);
                cmd.gid(u.gid);
            }
        }
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        cmd.stdin(Stdio::inherit());
        cmd.stdout(Stdio::inherit());
        cmd.stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("launch {}: {e}", argv[0]))?;
        let pid = child.id();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredApp {
    #[serde(rename = "bundleID")]
    bundle_id: String,
    name: String,
    enabled: bool,
    #[serde(default)]
    running: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxiedApp {
    #[serde(rename = "bundleID")]
    pub bundle_id: String,
    pub name: String,
    pub enabled: bool,
    pub running: bool,
}

pub struct AppStore {
    path: PathBuf,
    entries: Mutex<BTreeMap<String, ProxiedApp>>,
}

impl AppStore {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join("proxied-apps.json"),
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<(), String> {
        let Some(bytes) = read_limited(&self.path, MAX_STATE_BYTES)? else {
            self.entries.lock().unwrap().clear();
            return Ok(());
        };
        let list: Vec<StoredApp> = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "appstore: corrupt {}: {e}; refusing to overwrite it silently",
                self.path.display()
            )
        })?;
        let mut entries = BTreeMap::new();
        for e in list {
            if e.bundle_id.is_empty() {
                continue;
            }
            entries.insert(
                e.bundle_id.clone(),
                ProxiedApp {
                    bundle_id: e.bundle_id,
                    name: e.name,
                    enabled: e.enabled,
                    running: false,
                },
            );
        }
        *self.entries.lock().unwrap() = entries;
        Ok(())
    }

    fn save_locked(&self, entries: &BTreeMap<String, ProxiedApp>) -> Result<(), String> {
        let list: Vec<StoredApp> = entries
            .values()
            .map(|e| StoredApp {
                bundle_id: e.bundle_id.clone(),
                name: e.name.clone(),
                enabled: e.enabled,
                running: false,
            })
            .collect();
        let data =
            serde_json::to_vec_pretty(&list).map_err(|e| format!("appstore: marshal: {e}"))?;
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        atomic_write(&self.path, &data, FILE_MODE)
    }

    pub fn list(&self) -> Vec<ProxiedApp> {
        let mut out: Vec<ProxiedApp> = self.entries.lock().unwrap().values().cloned().collect();
        out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.bundle_id.cmp(&b.bundle_id))
        });
        out
    }

    pub fn enabled_bundle_ids(&self) -> Vec<String> {
        let entries = self.entries.lock().unwrap();
        let mut out: Vec<String> = entries
            .values()
            .filter(|e| e.enabled)
            .map(|e| e.bundle_id.clone())
            .collect();
        out.sort();
        out
    }

    pub fn upsert(&self, bundle_id: &str, name: &str, enabled: bool) -> Result<(), String> {
        let bundle_id = bundle_id.trim();
        if bundle_id.is_empty() {
            return Err("appstore: empty bundle id".to_string());
        }
        let mut entries = self.entries.lock().unwrap();
        let mut e = entries.get(bundle_id).cloned().unwrap_or(ProxiedApp {
            bundle_id: bundle_id.to_string(),
            name: String::new(),
            enabled: false,
            running: false,
        });
        e.bundle_id = bundle_id.to_string();
        if !name.is_empty() {
            e.name = name.to_string();
        }
        e.enabled = enabled;
        e.running = false;
        entries.insert(bundle_id.to_string(), e);
        self.save_locked(&entries)
    }

    pub fn set_enabled(&self, bundle_id: &str, enabled: bool) -> Result<(), String> {
        let bundle_id = bundle_id.trim();
        let mut entries = self.entries.lock().unwrap();
        let Some(e) = entries.get_mut(bundle_id) else {
            return Err(format!("appstore: app {bundle_id} not found"));
        };
        e.enabled = enabled;
        e.running = false;
        self.save_locked(&entries)
    }

    pub fn remove(&self, bundle_id: &str) -> Result<(), String> {
        let bundle_id = bundle_id.trim();
        let mut entries = self.entries.lock().unwrap();
        entries.remove(bundle_id);
        self.save_locked(&entries)
    }
}

#[derive(Default)]
struct RouterState {
    by_pid: BTreeMap<u32, String>,
    refs: BTreeMap<String, usize>,
    env_routed: Vec<u32>,
}

pub struct ProcRouter {
    os: TargetOs,
    extension: Arc<dyn ExtensionControl>,
    provider: Arc<dyn ProcessProvider>,
    launcher: Arc<dyn ProcessLauncher>,
    signals: Arc<dyn ProcessSignals>,
    proxy: ProxyEndpoints,
    launch_user: Option<LaunchUser>,
    state: Mutex<RouterState>,
}

impl ProcRouter {
    pub fn new(
        os: TargetOs,
        extension: Arc<dyn ExtensionControl>,
        provider: Arc<dyn ProcessProvider>,
        launcher: Arc<dyn ProcessLauncher>,
        signals: Arc<dyn ProcessSignals>,
        proxy: ProxyEndpoints,
        launch_user: Option<LaunchUser>,
    ) -> Self {
        Self {
            os,
            extension,
            provider,
            launcher,
            signals,
            proxy: proxy.normalized(),
            launch_user,
            state: Mutex::new(RouterState::default()),
        }
    }

    pub fn check_extension_ready(&self) -> Result<(), String> {
        self.extension_ready()
    }

    pub fn check_per_app_supported(&self) -> Result<(), String> {
        if self.os != TargetOs::MacOs {
            return Err(
                "per-app routing is not supported on this platform (macOS system extension required)"
                    .to_string(),
            );
        }
        self.extension_ready()
    }

    fn extension_ready(&self) -> Result<(), String> {
        let status = self.extension.status();
        if status.state == ExtensionState::Enabled {
            return Ok(());
        }
        Err(match status.state {
            ExtensionState::WaitingApproval => format!(
                "netext: system extension is installed but waiting for user approval — {}",
                status.detail
            ),
            ExtensionState::Unsupported => format!(
                "per-app routing is not supported on this platform — {}",
                status.detail
            ),
            _ => format!(
                "system extension is not installed or not approved — {}",
                status.detail
            ),
        })
    }

    fn register(&self, pid: u32, bundle: &str) {
        let mut st = self.state.lock().unwrap();
        if st.by_pid.contains_key(&pid) {
            return;
        }
        st.by_pid.insert(pid, bundle.to_string());
        *st.refs.entry(bundle.to_string()).or_insert(0) += 1;
    }

    fn deregister(&self, pid: u32) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        let id = st.by_pid.remove(&pid)?;
        if let Some(n) = st.refs.get_mut(&id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.refs.remove(&id);
            }
        }
        Some(id)
    }

    pub fn recompute_targets(&self, store: &AppStore) -> Result<(), String> {
        if self.os != TargetOs::MacOs {
            return Err(
                "per-app routing is not supported on this platform (macOS system extension required)"
                    .to_string(),
            );
        }
        self.extension_ready()?;
        let mut set: BTreeSet<String> = BTreeSet::new();
        for id in store.enabled_bundle_ids() {
            set.insert(id);
        }
        {
            let st = self.state.lock().unwrap();
            for id in st.refs.keys() {
                set.insert(id.clone());
            }
        }
        let targets: Vec<String> = set.into_iter().collect();
        self.extension
            .set_targets(&targets, "127.0.0.1", self.proxy.socks_port)
    }

    fn launch_fallback(&self, argv: &[String]) -> Result<u32, String> {
        let (argv, env) = build_fallback_launch_plan(argv, self.proxy)?;
        let pid = self.launcher.launch(
            &argv,
            &env,
            self.launch_user.as_ref().map(|u| Path::new(&u.home)),
            self.launch_user.as_ref(),
        )?;
        let mut st = self.state.lock().unwrap();
        if !st.env_routed.contains(&pid) {
            st.env_routed.push(pid);
        }
        Ok(pid)
    }

    fn restart_fallback(&self, pid: u32) -> Result<u32, String> {
        if pid == 0 {
            return Err("invalid pid 0".to_string());
        }
        let argv = self
            .provider
            .process_argv(pid)
            .map_err(|e| format!("read argv of pid {pid}: {e}"))?;
        if argv.is_empty() {
            return Err(format!("pid {pid} has no command line"));
        }
        let _ = self.signals.terminate(pid);
        self.launch_fallback(&argv)
    }

    pub fn add_pid(&self, pid: u32, store: &AppStore) -> Result<(), String> {
        if pid == 0 {
            return Err("invalid pid 0".to_string());
        }
        if self.os == TargetOs::MacOs {
            self.extension_ready()?;
            let id = self.provider.bundle_id_for_pid(pid).ok_or_else(|| {
                format!(
                    "could not determine the app's bundle ID for PID {pid} (not an .app bundle?)"
                )
            })?;
            self.register(pid, &id);
            self.recompute_targets(store)?;
            Ok(())
        } else {
            self.restart_fallback(pid)?;
            Ok(())
        }
    }

    pub fn unroute(&self, pid: u32, store: &AppStore) -> Result<(), String> {
        if self.os == TargetOs::MacOs {
            self.deregister(pid);
            self.recompute_targets(store)?;
            Ok(())
        } else {
            {
                let mut st = self.state.lock().unwrap();
                st.env_routed.retain(|p| *p != pid);
            }
            self.signals.terminate(pid)
        }
    }

    pub fn kill(&self, pid: u32, store: &AppStore) -> Result<(), String> {
        if self.os == TargetOs::MacOs {
            self.deregister(pid);
            let recompute = self.recompute_targets(store);
            let term = self.signals.terminate(pid);
            term?;
            match recompute {
                Ok(()) => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            {
                let mut st = self.state.lock().unwrap();
                st.env_routed.retain(|p| *p != pid);
            }
            self.signals.terminate(pid)
        }
    }

    pub fn launch(&self, argv: &[String], store: &AppStore) -> Result<u32, String> {
        if argv.is_empty() {
            return Err("empty command".to_string());
        }
        if self.os == TargetOs::MacOs {
            self.extension_ready()?;
            let pid = self
                .launcher
                .launch(argv, &[], None, self.launch_user.as_ref())?;
            let id = bundle_id_for_path(Path::new(&argv[0]))
                .or_else(|| self.provider.bundle_id_for_pid(pid));
            let Some(id) = id else {
                return Err(format!(
                    "app launched (PID {pid}) but bundle ID could not be determined — extension capture not enabled"
                ));
            };
            self.register(pid, &id);
            if let Err(e) = self.recompute_targets(store) {
                return Err(format!(
                    "app launched (PID {pid}) and bundle ID {id} registered, but extension config update failed: {e}"
                ));
            }
            Ok(pid)
        } else {
            self.launch_fallback(argv)
        }
    }

    pub fn restart(&self, pid: u32, store: &AppStore) -> Result<u32, String> {
        if self.os == TargetOs::MacOs {
            self.add_pid(pid, store)?;
            Ok(pid)
        } else {
            self.restart_fallback(pid)
        }
    }

    pub fn list_routed(&self) -> Vec<u32> {
        let st = self.state.lock().unwrap();
        let mut set: BTreeSet<u32> = st.by_pid.keys().copied().collect();
        set.extend(st.env_routed.iter().copied());
        set.into_iter().collect()
    }

    pub fn list_routed_apps(&self) -> Vec<String> {
        if self.os != TargetOs::MacOs {
            return Vec::new();
        }
        let st = self.state.lock().unwrap();
        st.refs.keys().cloned().collect()
    }

    pub fn pids_for_bundle(&self, bundle_id: &str) -> Vec<u32> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<u32> = st
            .by_pid
            .iter()
            .filter(|(_, id)| id.as_str() == bundle_id)
            .map(|(pid, _)| *pid)
            .collect();
        out.sort_unstable();
        out
    }

    pub fn cleanup(&self) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap();
            st.by_pid.clear();
            st.refs.clear();
            st.env_routed.clear();
        }
        if self.os == TargetOs::MacOs {
            let status = self.extension.status();
            if status.state == ExtensionState::Enabled {
                self.extension
                    .set_targets(&[], "127.0.0.1", self.proxy.socks_port)?;
            }
        }
        Ok(())
    }

    /// Route a whole app by bundle ID: add all currently running PIDs,
    /// persist in the app store as enabled, and write extension targets.
    pub fn route_app(
        &self,
        bundle_id: &str,
        store: &AppStore,
        provider: &dyn ProcessProvider,
    ) -> Result<(), String> {
        let bundle_id = bundle_id.trim();
        if bundle_id.is_empty() {
            return Err("empty bundle id".to_string());
        }
        if self.os != TargetOs::MacOs {
            return Err(
                "per-app routing is not supported on this platform (macOS system extension required)"
                    .to_string(),
            );
        }
        self.extension_ready()?;
        let pids = provider.running_pids_for_bundle(bundle_id)?;
        if pids.is_empty() {
            return Err(format!("app {bundle_id} is not currently running"));
        }
        let name = provider
            .list_processes()
            .ok()
            .and_then(|rows| {
                rows.into_iter()
                    .find(|r| pids.contains(&r.pid))
                    .map(|r| r.name)
            })
            .unwrap_or_else(|| bundle_id.to_string());
        for pid in pids {
            self.register(pid, bundle_id);
        }
        store.upsert(bundle_id, &name, true)?;
        self.recompute_targets(store)
    }

    pub fn unroute_app(&self, bundle_id: &str, store: &AppStore) -> Result<(), String> {
        let bundle_id = bundle_id.trim();
        if self.os != TargetOs::MacOs {
            return Err("per-app routing is not supported on this platform".to_string());
        }
        self.extension_ready()?;
        let pids = self.pids_for_bundle(bundle_id);
        for pid in pids {
            self.deregister(pid);
        }
        if store.list().iter().any(|e| e.bundle_id == bundle_id) {
            store.set_enabled(bundle_id, false)?;
        }
        self.recompute_targets(store)
    }

    pub fn unroute_live_bundle(&self, bundle_id: &str) {
        for pid in self.pids_for_bundle(bundle_id) {
            self.deregister(pid);
        }
    }
}
