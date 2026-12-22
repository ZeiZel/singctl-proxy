#![allow(dead_code)]
use singctl_platform::dns::{DnsBackend, DnsSetting};
use singctl_platform::neetext::{ExtensionControl, ExtensionState, ExtensionStatus};
use singctl_platform::netstate::NetworkSnapshot;
use singctl_platform::netstate::NetworkSnapshotSource;
use singctl_platform::process::{
    LaunchUser, ProcInfo, ProcessLauncher, ProcessProvider, ProcessSignals,
};
use singctl_platform::sysproxy::{
    LegacyAgentInfo, PortDiagnostics, PortHolder, ProxyState, SystemProxyBackend,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        for _ in 0..64 {
            let p = std::env::temp_dir().join(format!(
                "singctl-platform-test-{prefix}-{pid}-{}",
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&p) {
                Ok(()) => {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700));
                    let p = std::fs::canonicalize(&p).unwrap_or(p);
                    return Self { path: p };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create temp dir: {e}"),
            }
        }
        panic!("could not create temp dir");
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub struct FakeSysBackend {
    pub states: Mutex<HashMap<String, ProxyState>>,
    pub fail_auto_enable: Mutex<Option<String>>,
    pub fail_status: Mutex<bool>,
    pub set_calls: Mutex<Vec<(String, ProxyState)>>,
    pub status_calls: Mutex<usize>,
}

impl FakeSysBackend {
    pub fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            fail_auto_enable: Mutex::new(None),
            fail_status: Mutex::new(false),
            set_calls: Mutex::new(Vec::new()),
            status_calls: Mutex::new(0),
        }
    }

    pub fn set_remote(&self, service: &str, st: ProxyState) {
        self.states.lock().unwrap().insert(service.to_string(), st);
    }

    pub fn get(&self, service: &str) -> ProxyState {
        self.states
            .lock()
            .unwrap()
            .get(service)
            .cloned()
            .unwrap_or_default()
    }
}

impl SystemProxyBackend for FakeSysBackend {
    fn platform(&self) -> &'static str {
        "fake"
    }

    fn status(&self, service: &str) -> Result<ProxyState, String> {
        *self.status_calls.lock().unwrap() += 1;
        if *self.fail_status.lock().unwrap() {
            return Err("injected status failure".to_string());
        }
        Ok(self
            .states
            .lock()
            .unwrap()
            .get(service)
            .cloned()
            .unwrap_or_default())
    }

    fn set_proxy_state(&self, service: &str, state: &ProxyState) -> Result<(), String> {
        if state.auto_proxy_enabled
            && let Some(msg) = self.fail_auto_enable.lock().unwrap().clone()
        {
            return Err(msg);
        }
        self.set_calls
            .lock()
            .unwrap()
            .push((service.to_string(), state.clone()));
        self.states
            .lock()
            .unwrap()
            .insert(service.to_string(), state.clone());
        Ok(())
    }

    fn services(&self) -> Result<Vec<String>, String> {
        Ok(vec!["Wi-Fi".to_string()])
    }
}

pub struct FakeDiag {
    pub holder: Mutex<Option<PortHolder>>,
    pub holder_err: Mutex<Option<String>>,
    pub agent: Mutex<LegacyAgentInfo>,
    pub agent_err: Mutex<Option<String>>,
    pub remove_err: Mutex<Option<String>>,
    pub removed: Mutex<bool>,
}

impl FakeDiag {
    pub fn new() -> Self {
        Self {
            holder: Mutex::new(None),
            holder_err: Mutex::new(None),
            agent: Mutex::new(LegacyAgentInfo {
                present: false,
                owned: false,
                path: "/tmp/legacy.plist".to_string(),
            }),
            agent_err: Mutex::new(None),
            remove_err: Mutex::new(None),
            removed: Mutex::new(false),
        }
    }
}

impl PortDiagnostics for FakeDiag {
    fn holder_of(&self, _port: u16) -> Result<Option<PortHolder>, String> {
        if let Some(e) = self.holder_err.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.holder.lock().unwrap().clone())
    }

    fn legacy_pac_agent(&self) -> Result<LegacyAgentInfo, String> {
        if let Some(e) = self.agent_err.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.agent.lock().unwrap().clone())
    }

    fn remove_legacy_pac_agent(&self) -> Result<(), String> {
        if let Some(e) = self.remove_err.lock().unwrap().clone() {
            return Err(e);
        }
        *self.removed.lock().unwrap() = true;
        Ok(())
    }
}

pub struct FakeExtension {
    pub status: Mutex<ExtensionStatus>,
    pub targets: Mutex<Vec<String>>,
    pub host: Mutex<String>,
    pub port: Mutex<u16>,
    pub writes: Mutex<usize>,
    pub fail_write: Mutex<Option<String>>,
}

impl FakeExtension {
    pub fn enabled() -> Self {
        Self {
            status: Mutex::new(ExtensionStatus::enabled()),
            targets: Mutex::new(Vec::new()),
            host: Mutex::new(String::new()),
            port: Mutex::new(0),
            writes: Mutex::new(0),
            fail_write: Mutex::new(None),
        }
    }

    pub fn with_status(status: ExtensionStatus) -> Self {
        let e = Self::enabled();
        *e.status.lock().unwrap() = status;
        e
    }

    pub fn set_status(&self, s: ExtensionStatus) {
        *self.status.lock().unwrap() = s;
    }
}

impl ExtensionControl for FakeExtension {
    fn supported(&self) -> bool {
        self.status.lock().unwrap().state != ExtensionState::Unsupported
    }
    fn status(&self) -> ExtensionStatus {
        self.status.lock().unwrap().clone()
    }
    fn config_path(&self) -> Result<PathBuf, String> {
        Ok(PathBuf::from("/fake/extension/config.json"))
    }
    fn set_targets(
        &self,
        targets: &[String],
        socks_host: &str,
        socks_port: u16,
    ) -> Result<(), String> {
        let status = self.status();
        if status.state != ExtensionState::Enabled {
            return Err(format!("fake extension not enabled: {}", status.detail));
        }
        if let Some(e) = self.fail_write.lock().unwrap().clone() {
            return Err(e);
        }
        let mut sorted = targets.to_vec();
        sorted.sort();
        sorted.dedup();
        *self.targets.lock().unwrap() = sorted;
        *self.host.lock().unwrap() = socks_host.to_string();
        *self.port.lock().unwrap() = socks_port;
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }
    fn targets(&self) -> Vec<String> {
        self.targets.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub struct FakeProcProvider {
    pub rows: Mutex<Vec<ProcInfo>>,
    pub bundles: Mutex<HashMap<u32, String>>,
    pub argvs: Mutex<HashMap<u32, Vec<String>>>,
    pub list_error: Mutex<Option<String>>,
}

impl FakeProcProvider {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_rows(&self, rows: Vec<ProcInfo>) {
        *self.rows.lock().unwrap() = rows;
    }
    pub fn set_bundle(&self, pid: u32, id: &str) {
        self.bundles.lock().unwrap().insert(pid, id.to_string());
    }
    pub fn set_argv(&self, pid: u32, argv: Vec<String>) {
        self.argvs.lock().unwrap().insert(pid, argv);
    }
}

impl ProcessProvider for FakeProcProvider {
    fn list_processes(&self) -> Result<Vec<ProcInfo>, String> {
        if let Some(e) = self.list_error.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.rows.lock().unwrap().clone())
    }

    fn bundle_id_for_pid(&self, pid: u32) -> Option<String> {
        self.bundles.lock().unwrap().get(&pid).cloned()
    }

    fn process_argv(&self, pid: u32) -> Result<Vec<String>, String> {
        self.argvs
            .lock()
            .unwrap()
            .get(&pid)
            .cloned()
            .ok_or_else(|| format!("pid {pid} not found"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchCall {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub user: Option<LaunchUser>,
}

pub struct FakeLauncher {
    pub calls: Mutex<Vec<LaunchCall>>,
    pub next_pid: Mutex<u32>,
    pub fail: Mutex<Option<String>>,
}

impl FakeLauncher {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            next_pid: Mutex::new(2000),
            fail: Mutex::new(None),
        }
    }
}

impl ProcessLauncher for FakeLauncher {
    fn launch(
        &self,
        argv: &[String],
        env: &[(String, String)],
        cwd: Option<&Path>,
        user: Option<&LaunchUser>,
    ) -> Result<u32, String> {
        if let Some(e) = self.fail.lock().unwrap().clone() {
            return Err(e);
        }
        self.calls.lock().unwrap().push(LaunchCall {
            argv: argv.to_vec(),
            env: env.to_vec(),
            cwd: cwd.map(|p| p.to_path_buf()),
            user: user.cloned(),
        });
        let mut p = self.next_pid.lock().unwrap();
        let pid = *p;
        *p += 1;
        Ok(pid)
    }
}

#[derive(Default)]
pub struct FakeSignals {
    pub terminated: Mutex<Vec<u32>>,
    pub fail: Mutex<Option<String>>,
}

impl ProcessSignals for FakeSignals {
    fn terminate(&self, pid: u32) -> Result<(), String> {
        if let Some(e) = self.fail.lock().unwrap().clone() {
            return Err(e);
        }
        self.terminated.lock().unwrap().push(pid);
        Ok(())
    }
}

pub struct FakeDnsBackend {
    pub states: Mutex<HashMap<String, DnsSetting>>,
    pub fail_apply: Mutex<Option<String>>,
    pub write_wrong: Mutex<bool>,
    pub restore_check: Mutex<Option<DnsSetting>>,
}

impl FakeDnsBackend {
    pub fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            fail_apply: Mutex::new(None),
            write_wrong: Mutex::new(false),
            restore_check: Mutex::new(None),
        }
    }
    pub fn set(&self, target: &str, servers: &[&str]) {
        self.states.lock().unwrap().insert(
            target.to_string(),
            DnsSetting {
                servers: servers.iter().map(|s| s.to_string()).collect(),
            },
        );
    }
    pub fn get(&self, target: &str) -> DnsSetting {
        self.states
            .lock()
            .unwrap()
            .get(target)
            .cloned()
            .unwrap_or_else(DnsSetting::empty)
    }
}

impl DnsBackend for FakeDnsBackend {
    fn platform(&self) -> &'static str {
        "fake-dns"
    }
    fn read(&self, target: &str) -> Result<DnsSetting, String> {
        Ok(self.get(target))
    }
    fn apply(&self, target: &str, setting: &DnsSetting) -> Result<(), String> {
        if let Some(e) = self.fail_apply.lock().unwrap().clone() {
            return Err(e);
        }
        let stored = if *self.write_wrong.lock().unwrap() {
            DnsSetting {
                servers: vec!["203.0.113.99".to_string()],
            }
        } else {
            setting.clone()
        };
        self.states
            .lock()
            .unwrap()
            .insert(target.to_string(), stored);
        Ok(())
    }
    fn can_restore(&self, original: &DnsSetting) -> Result<(), String> {
        if let Some(req) = self.restore_check.lock().unwrap().clone()
            && *original != req
        {
            return Err("cannot restore original".to_string());
        }
        Ok(())
    }
}

pub struct StaticNetworkSource {
    pub snapshot: Mutex<NetworkSnapshot>,
    pub fail: Mutex<bool>,
}

impl StaticNetworkSource {
    pub fn new(snapshot: NetworkSnapshot) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
            fail: Mutex::new(false),
        }
    }
    pub fn set(&self, s: NetworkSnapshot) {
        *self.snapshot.lock().unwrap() = s;
    }
}

impl NetworkSnapshotSource for StaticNetworkSource {
    fn snapshot(&self) -> Result<NetworkSnapshot, String> {
        if *self.fail.lock().unwrap() {
            return Err("snapshot failed".to_string());
        }
        Ok(self.snapshot.lock().unwrap().clone())
    }
}

pub fn sample_snapshot(
    physical: &str,
    ifaces: Vec<singctl_platform::netstate::IfaceInfo>,
) -> NetworkSnapshot {
    let defaults = vec![singctl_platform::netstate::RouteRow {
        gateway: "192.168.1.1".to_string(),
        iface: physical.to_string(),
        is_ip_gateway: true,
    }];
    singctl_platform::netstate::build_snapshot(ifaces, physical.to_string(), &defaults)
}
