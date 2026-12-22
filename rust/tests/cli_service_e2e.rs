use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use singctl::util::random_hex;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_singctl")
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        // Short canonical base needed for Unix-domain control.sock SUN_LEN
        // limits; canonicalizing avoids the /tmp -> /private/tmp symlink which
        // the platform ownership checks reject for production-like paths.
        let base = std::fs::canonicalize("/tmp")
            .ok()
            .filter(|b| b.join("").exists())
            .unwrap_or_else(|| {
                std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir())
            });
        let p = base.join(format!(
            "sg-{}-{}-{}",
            label,
            std::process::id(),
            random_hex(3)
        ));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static RESERVED_PORTS: Mutex<Option<HashSet<u16>>> = Mutex::new(None);

fn reserve_port(p: u16) -> bool {
    let mut guard = RESERVED_PORTS.lock().unwrap();
    let set = guard.get_or_insert_with(HashSet::new);
    set.insert(p)
}

fn free_port() -> u16 {
    for _ in 0..500 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        if reserve_port(p) {
            return p;
        }
    }
    panic!("no unique free port");
}

struct DaemonGuard {
    dir: PathBuf,
    pid: i32,
}
impl DaemonGuard {
    fn from_status(dir: &Path, st: &Value) -> Self {
        DaemonGuard {
            dir: dir.to_path_buf(),
            pid: st["pid"].as_i64().unwrap() as i32,
        }
    }
    fn stop(self) {
        let _ = run_cmd(&self.dir, &["--stop", "--yes"]);
        let _ = wait_pid_dead_or_zombie(self.pid, Duration::from_secs(5));
        std::mem::forget(self);
    }
}
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = run_cmd(&self.dir, &["--stop", "--yes"]);
        if !wait_pid_dead_or_zombie(self.pid, Duration::from_secs(3)) {
            unsafe {
                libc::kill(self.pid, libc::SIGTERM);
            }
        }
        let _ = wait_pid_dead_or_zombie(self.pid, Duration::from_secs(2));
    }
}

fn free_clash_port(socks: u16) -> u16 {
    for _ in 0..200 {
        let p = free_port();
        if p != socks && p != socks + 1 {
            return p;
        }
    }
    panic!("no free clash port");
}

fn free_socks_port() -> u16 {
    for _ in 0..100 {
        let p = free_port();
        if p >= 65534 {
            continue;
        }
        if let Ok(l) = TcpListener::bind(("127.0.0.1", p + 1)) {
            drop(l);
            if reserve_port(p + 1) {
                return p;
            }
        }
    }
    panic!("no consecutive free ports");
}

fn clean_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(bin());
    c.args(args);
    c.current_dir(dir);
    // Isolated temp HOME/config for every child process: never touch the
    // developer's real home, config, cache or preferences.
    c.env("HOME", dir);
    c.env("XDG_CONFIG_HOME", dir.join(".config"));
    c.env("XDG_CACHE_HOME", dir.join(".cache"));
    c.env("SINGCTL_CONFIG_DIR", dir);
    // Hermetic tests never perform external update checks or invoke the OS
    // network-change watcher (real ifconfig/route queries).
    c.env("SINGCTL_DISABLE_UPDATE_CHECK", "1");
    c.env("SINGCTL_DISABLE_NETWORK_WATCH", "1");
    // Safety: CLI child tests must never create real TUN devices/OS routes,
    // even when the test runner has root privileges.
    c.env("SINGCTL_DISABLE_TUN", "1");
    for k in [
        "SINGCTL_KEY",
        "SINGCTL_KEYS",
        "SINGCTL_SUB",
        "SINGCTL_PORT",
        "SINGCTL_CLASH_API",
        "SINGCTL_CLASH_SECRET",
        "SINGCTL_DAEMON_CHILD",
        "SINGCTL_DAEMON_LOCK_FD",
        "SINGCTL_DAEMON_CLASH_SECRET",
        "SINGCTL_DAEMON_OFF",
        "SINGCTL_GUI_SAFE_OFF",
        "SINGCTL_GUI_LAUNCH",
        "SINGCTL_UI_PREVIEW",
        "SINGCTL_UI_SOLID",
    ] {
        c.env_remove(k);
    }
    c
}

fn run_cmd(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = clean_cmd(dir, args)
        .stdin(Stdio::null())
        .output()
        .expect("run singctl");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn ctl(dir: &Path, verb: &str, arg: Option<&str>) -> (i32, String, String) {
    let mut args = vec!["ctl", verb];
    if let Some(a) = arg {
        args.push(a);
    }
    run_cmd(dir, &args)
}

fn ctl_ok(dir: &Path, verb: &str, arg: Option<&str>) -> String {
    let (code, out, err) = ctl(dir, verb, arg);
    assert_eq!(code, 0, "ctl {verb} failed: {err}");
    out.trim_end_matches('\n').to_string()
}

fn ctl_err(dir: &Path, verb: &str, arg: Option<&str>) -> String {
    let (code, out, err) = ctl(dir, verb, arg);
    assert_ne!(code, 0, "ctl {verb} unexpectedly succeeded: {out}");
    err.trim().to_string()
}

struct FgProcess {
    child: Child,
    out_path: PathBuf,
    err_path: PathBuf,
    dir: PathBuf,
}
impl FgProcess {
    fn start(dir: &Path, extra_args: &[&str]) -> Self {
        let out_path = dir.join("test-out.log");
        let err_path = dir.join("test-err.log");
        let out = fs::File::create(&out_path).unwrap();
        let err = fs::File::create(&err_path).unwrap();
        let child = clean_cmd(dir, extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("spawn foreground");
        let mut guard = FgProcess {
            child,
            out_path,
            err_path,
            dir: dir.to_path_buf(),
        };
        guard.wait_ready();
        guard
    }
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "foreground exited early ({status}); out={} err={}",
                    self.out(),
                    self.err()
                );
            }
            if self.dir.join("instance.json").exists() && ctl(&self.dir, "STATUS", None).0 == 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "foreground did not become ready; out={} err={}",
            self.out(),
            self.err()
        );
    }
    fn out(&self) -> String {
        fs::read_to_string(&self.out_path).unwrap_or_default()
    }
    fn err(&self) -> String {
        fs::read_to_string(&self.err_path).unwrap_or_default()
    }
    fn stop(mut self) {
        let (code, out, err) = run_cmd(&self.dir, &["--stop", "--yes"]);
        assert_eq!(code, 0, "stop failed: {out} {err}");
        wait_child_exit(&mut self.child, Duration::from_secs(5));
    }
}
impl Drop for FgProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_child_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn wait_pid_gone(pid: i32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("pid {pid} still alive");
}

fn wait_pid_dead_or_zombie(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

// Synthetic links point at an unused loopback port: hermetic tests never
// dial external hosts or trigger external DNS, even when the real engine is
// linked (probes/connect attempts fail on loopback immediately).
const L1: &str = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@127.0.0.1:9?security=tls#A";
const L2: &str = "trojan://pw@127.0.0.1:9?sni=127.0.0.1#B";
const L3: &str = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@127.0.0.1:9?security=tls#C";
const L4: &str = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@127.0.0.1:9?security=tls#D";
const WG: &str = "[Interface]\nPrivateKey = cHJpdmF0ZQ==\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = cHVibGlj\nEndpoint = 192.0.2.9:51820\nAllowedIPs = 0.0.0.0/0\n";

type MockSubResponse = (u16, String, Vec<(String, String)>);

struct MockSub {
    url: String,
    state: Arc<Mutex<MockSubResponse>>,
    stop: Arc<AtomicBool>,
}
impl MockSub {
    fn start(links: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = STANDARD.encode(links.join("\n"));
        let state = Arc::new(Mutex::new((
            200u16,
            body,
            vec![
                ("profile-title".to_string(), "Test Panel".to_string()),
                ("profile-update-interval".to_string(), "6".to_string()),
                (
                    "subscription-userinfo".to_string(),
                    "upload=100; download=200; total=1000; expire=4102444800".to_string(),
                ),
            ],
        )));
        let stop = Arc::new(AtomicBool::new(false));
        let state2 = state.clone();
        let stop2 = stop.clone();
        std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let mut buf = [0u8; 2048];
                        let _ = s.read(&mut buf);
                        let (status, body, headers) = state2.lock().unwrap().clone();
                        let reason = if status == 200 {
                            "OK"
                        } else {
                            "Internal Server Error"
                        };
                        let mut resp = format!(
                            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            status,
                            reason,
                            body.len()
                        );
                        for (k, v) in headers {
                            resp.push_str(&format!("{}: {}\r\n", k, v));
                        }
                        resp.push_str("\r\n");
                        resp.push_str(&body);
                        let _ = s.write_all(resp.as_bytes());
                        let _ = s.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{}/sub/token", port),
            state,
            stop,
        }
    }
    fn set_links(&self, links: &[&str]) {
        let mut st = self.state.lock().unwrap();
        st.0 = 200;
        st.1 = STANDARD.encode(links.join("\n"));
        st.2 = vec![("profile-title".into(), "Updated Panel".into())];
    }
    fn set_error(&self, status: u16) {
        let mut st = self.state.lock().unwrap();
        st.0 = status;
        st.1 = "panel failure".into();
    }
}
impl Drop for MockSub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[test]
fn cli_flags_help_version_errors_and_bare_status() {
    let tmp = TempDir::new("cli");
    let dir = tmp.path();
    let (code, out, err) = run_cmd(dir, &["--version"]);
    assert_eq!(code, 0);
    assert_eq!(out.trim(), format!("singctl {}", env!("CARGO_PKG_VERSION")));
    assert!(err.is_empty());

    let (code, out, _) = run_cmd(dir, &["--man"]);
    assert_eq!(code, 0);
    assert!(out.starts_with(".TH SINGCTL"));
    assert!(out.replace("\\-", "-").contains("--vpn-fail-closed"));

    let (code, out, err) = run_cmd(dir, &["--help"]);
    assert_eq!(code, 0);
    assert!(out.is_empty(), "help goes to stderr like Go flag: {out}");
    for needle in [
        "sudo singctl [flags]",
        "-k, --key",
        "--clash-api",
        "--route-pid",
        "--attach",
        "Environment:",
        "SINGCTL_KEY",
        "SINGCTL_CLASH_API",
        "singctl gui",
        "singctl update",
        "singctl ctl",
    ] {
        assert!(err.contains(needle), "help missing {needle}: {err}");
    }
    let (code, _, err) = run_cmd(dir, &["-h"]);
    assert_eq!(code, 0);
    assert!(err.contains("Usage:"));

    let errors: Vec<(&[&str], &str)> = vec![
        (
            &["--vpn", "--proxy"],
            "--vpn and --proxy are mutually exclusive",
        ),
        (&["--port", "65535"], "--port must be in range 1..65534"),
        (&["--port", "0", "extra"], "unexpected argument \"extra\""),
        (&["stray"], "unexpected argument \"stray\""),
        (&["--launch"], "--launch needs a command"),
        (&["--definitely-unknown"], "flag provided but not defined"),
        (&["--route-pid", "abc"], "--route-pid: invalid pid"),
        (&["--restart-pid", "0"], "--restart-pid: invalid pid"),
        (&["--daemon", "--no-save"], "--daemon needs a saved key"),
        (
            &["--daemon", "--status"],
            "--daemon cannot be combined with",
        ),
        (
            &["--env-file", "/nonexistent-singctl-env"],
            "error: load env file:",
        ),
        (&["--port"], "flag needs an argument"),
    ];
    for (args, needle) in errors {
        let (code, _, err) = run_cmd(dir, args);
        assert_eq!(code, 1, "{args:?} should exit 1, stderr={err}");
        assert!(
            err.contains(needle),
            "{args:?}: expected {needle:?} in {err:?}"
        );
    }
    if !cfg!(target_os = "macos") {
        let (code, _, err) = run_cmd(dir, &["--vpn-fail-closed"]);
        assert_eq!(code, 1);
        assert!(err.contains("supported only on macOS"));
    }

    // Bare invocation with nothing running prints status + help.
    let (code, out, err) = run_cmd(dir, &[]);
    assert_eq!(code, 0);
    assert!(out.contains("singctl: no running instance."));
    assert!(out.contains("Usage:"));
    assert!(err.is_empty());

    let (code, _, err) = run_cmd(dir, &["--status"]);
    assert_eq!(code, 1);
    assert!(err.contains("error: no running singctl instance found."));
    let (code, _, err) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 1);
    assert!(err.contains("no running singctl instance found"));

    // ./.env is loaded best-effort; existing process environment wins.
    fs::write(dir.join(".env"), "SINGCTL_PORT=not-a-number\n").unwrap();
    let (code, _, err) = run_cmd(dir, &[]);
    assert_eq!(code, 1);
    assert!(err.contains("SINGCTL_PORT: invalid port"), "{err}");
    fs::write(dir.join(".env"), "SINGCTL_PORT=65535\n").unwrap();
    let (code, _, err) = run_cmd(dir, &[]);
    assert_eq!(code, 1);
    assert!(err.contains("--port must be in range 1..65534"), "{err}");
    // Explicit flag wins over env.
    let (code, _, err) = run_cmd(dir, &["--port", "7890", "--help"]);
    assert_eq!(code, 0, "{err}");
    // --version/--man bypass .env loading entirely.
    let (code, _, _) = run_cmd(dir, &["--version"]);
    assert_eq!(code, 0);
    fs::remove_file(dir.join(".env")).unwrap();

    // Explicit env file missing and malformed.
    fs::write(dir.join("bad.env"), "NOT_A_VALID_LINE\n").unwrap();
    let (code, _, err) = run_cmd(dir, &["--env-file", "bad.env"]);
    assert_eq!(code, 1);
    assert!(err.contains("load env file:"));
}

#[test]
fn foreground_service_all_control_verbs_subscriptions_and_persistence() {
    let tmp = TempDir::new("svc");
    let dir = tmp.path();
    let sub = MockSub::start(&[L1, L3]);
    let socks = free_socks_port();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    let port_s = socks.to_string();
    // Without the engine, --proxy must fail closed off; with the engine,
    // start this lifecycle test off (explicit --proxy start is covered by the
    // dedicated loopback engine/CLI tests) so all control verbs below run in
    // the off state without dialing any server.
    let initial_args: &[&str] = if cfg!(feature = "engine") {
        &[
            "--headless",
            "--key",
            L1,
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ]
    } else {
        &[
            "--headless",
            "--proxy",
            "--key",
            L1,
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ]
    };
    let proc = FgProcess::start(dir, initial_args);
    let pid = proc.child.id() as i32;

    // STATUS: without the engine --proxy fails closed with unmistakable
    // unavailable status and mode off (no listeners); with the engine the
    // service is simply off here.
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["pid"], pid);
    assert_eq!(st["mode"], "off");
    assert_eq!(st["version"], env!("CARGO_PKG_VERSION"));
    assert!(st["started_at"].as_str().unwrap().contains('T'));
    if cfg!(feature = "engine") {
        assert!(
            !st["warning"]
                .as_str()
                .unwrap_or("")
                .contains("protocol engine unavailable"),
            "{st}"
        );
        assert!(!proc.err().contains("protocol engine unavailable"));
    } else {
        assert!(
            st["warning"]
                .as_str()
                .unwrap_or("")
                .contains("protocol engine unavailable"),
            "{st}"
        );
        assert!(
            proc.err().contains("protocol engine unavailable"),
            "{}",
            proc.err()
        );
    }

    // SETTINGS-GET / SET validation and persistence
    let s: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
    assert_eq!(s["SocksPort"], socks);
    assert_eq!(s["ClashEnabled"], true);
    assert_eq!(s["ClashAddr"], clash_addr);
    assert_eq!(s["AutostartMode"], "off");
    assert_eq!(s["SaveProfile"], true);
    if cfg!(target_os = "macos") {
        assert_eq!(s["VPNFailClosed"], false);
    } else {
        assert!(s.get("VPNFailClosed").is_none());
    }
    let new_settings = serde_json::json!({
        "SocksPort": socks,
        "ClashEnabled": true,
        "ClashAddr": clash_addr,
        "URLTestURL": "https://probe.example/generate_204",
        "URLTestInterval": "5m",
        "URLTestTolerance": 75,
        "SaveProfile": true,
        "AutostartMode": "proxy"
    });
    assert_eq!(
        ctl_ok(dir, "SETTINGS-SET", Some(&new_settings.to_string())),
        "OK"
    );
    let s2: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
    assert_eq!(s2["URLTestURL"], "https://probe.example/generate_204");
    assert_eq!(s2["URLTestInterval"], "5m");
    assert_eq!(s2["URLTestTolerance"], 75);
    assert_eq!(s2["AutostartMode"], "proxy");
    assert_eq!(
        fs::read_to_string(dir.join("autostart-mode.txt")).unwrap(),
        "proxy"
    );
    assert!(dir.join("settings.json").exists());
    assert_eq!(
        fs::symlink_metadata(dir.join("settings.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    // Invalid settings do not apply.
    let bad_port = serde_json::json!({"SocksPort": 65535});
    assert!(ctl_err(dir, "SETTINGS-SET", Some(&bad_port.to_string())).contains("range 1..65534"));
    let bad_interval = serde_json::json!({"URLTestInterval": "soon"});
    assert!(
        ctl_err(dir, "SETTINGS-SET", Some(&bad_interval.to_string()))
            .contains("invalid urltest interval")
    );
    let bad_json = ctl_err(dir, "SETTINGS-SET", Some("{not-json"));
    assert!(bad_json.contains("bad settings json"));
    if cfg!(target_os = "macos") {
        let mut fail_closed: Value =
            serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
        fail_closed["VPNFailClosed"] = serde_json::json!(true);
        assert_eq!(
            ctl_ok(dir, "SETTINGS-SET", Some(&fail_closed.to_string())),
            "OK"
        );
        let got: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
        assert_eq!(got["VPNFailClosed"], true);
        fail_closed["VPNFailClosed"] = serde_json::json!(false);
        assert_eq!(
            ctl_ok(dir, "SETTINGS-SET", Some(&fail_closed.to_string())),
            "OK"
        );
    }

    // KEYS
    assert_eq!(ctl_ok(dir, "KEYS-GET", None), L1);
    assert_eq!(ctl_ok(dir, "KEYS-ADD", Some(L2)), "OK");
    assert_eq!(ctl_ok(dir, "KEYS-GET", None), format!("{}\n{}", L1, L2));
    assert_eq!(
        fs::read_to_string(dir.join("profile.txt")).unwrap(),
        format!("{}\n{}", L1, L2)
    );
    assert_eq!(ctl_ok(dir, "KEYS-RENAME", Some("1 Renamed B")), "OK");
    let keys = ctl_ok(dir, "KEYS-GET", None);
    assert_eq!(keys.lines().count(), 2);
    assert!(keys.lines().nth(1).unwrap().contains("Renamed"));
    assert!(keys.lines().nth(1).unwrap().contains("127.0.0.1:9"));
    assert!(ctl_err(dir, "KEYS-REMOVE", Some("99")).contains("invalid key index: 99"));
    assert!(ctl_err(dir, "KEYS-REMOVE", Some("nope")).contains("bad index"));
    assert!(ctl_err(dir, "KEYS-RENAME", Some("x foo")).contains("bad index"));
    let bad_key_err = ctl_err(dir, "KEYS-ADD", Some("vless://secretcredential"));
    assert!(
        bad_key_err.contains("missing UUID") || bad_key_err.contains("invalid UUID"),
        "{bad_key_err}"
    );
    assert!(!bad_key_err.contains("secretcredential"));
    // WireGuard config via base64 KEYS-ADD-CONFIG
    let wg_b64 = STANDARD.encode(WG);
    assert_eq!(ctl_ok(dir, "KEYS-ADD-CONFIG", Some(&wg_b64)), "OK");
    assert!(ctl_ok(dir, "KEYS-GET", None).contains("[Interface]"));
    assert_eq!(ctl_ok(dir, "KEYS-REMOVE", Some("2")), "OK");
    assert!(!ctl_ok(dir, "KEYS-GET", None).contains("[Interface]"));
    assert!(ctl_err(dir, "KEYS-ADD-CONFIG", Some("!!!notbase64")).contains("bad base64"));

    // Subscriptions: add, metadata, dedup, refresh preserving last good.
    let e_bad_sub = ctl_err(dir, "SUB-ADD", Some(L1));
    assert!(e_bad_sub.contains("http(s)"), "{e_bad_sub}");
    assert_eq!(ctl_ok(dir, "SUB-ADD", Some(&sub.url)), "OK");
    assert!(ctl_err(dir, "SUB-ADD", Some(&sub.url)).contains("subscription already added"));
    let subs: Value = serde_json::from_str(&ctl_ok(dir, "SUB-LIST", None)).unwrap();
    assert_eq!(subs.as_array().unwrap().len(), 1);
    assert_eq!(subs[0]["url"], sub.url);
    assert_eq!(subs[0]["title"], "Test Panel");
    assert_eq!(subs[0]["links"].as_array().unwrap().len(), 2);
    assert_eq!(subs[0]["meta"]["upload"], 100);
    assert_eq!(subs[0]["meta"]["download"], 200);
    assert_eq!(subs[0]["meta"]["total"], 1000);
    assert_eq!(
        subs[0]["meta"]["update_interval"],
        6i64 * 3600 * 1_000_000_000
    );
    assert_eq!(
        fs::symlink_metadata(dir.join("subscriptions.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    // effective = manual [L1, renamed L2] + sub [L1(dup dropped), L3]
    let keys = ctl_ok(dir, "KEYS-GET", None);
    assert_eq!(keys.lines().count(), 3);
    assert_eq!(keys.lines().nth(2).unwrap(), L3);
    assert!(ctl_err(dir, "KEYS-REMOVE", Some("2")).contains("subscription"));
    assert!(ctl_err(dir, "KEYS-RENAME", Some("2 nope")).contains("subscription"));

    // Refresh change, then failure keeps the last good link set.
    sub.set_links(&[L4]);
    assert_eq!(ctl_ok(dir, "SUB-UPDATE", None), "1");
    let subs: Value = serde_json::from_str(&ctl_ok(dir, "SUB-LIST", None)).unwrap();
    assert_eq!(subs[0]["links"], serde_json::json!([L4]));
    assert_eq!(subs[0]["title"], "Updated Panel");
    assert!(ctl_ok(dir, "SUB-LIST", None).contains(L4));
    assert!(ctl_ok(dir, "KEYS-GET", None).contains(L4));
    assert!(!ctl_ok(dir, "KEYS-GET", None).contains(L3));
    sub.set_error(500);
    let e = ctl_err(dir, "SUB-UPDATE", None);
    assert!(e.contains("500"), "{e}");
    let subs: Value = serde_json::from_str(&ctl_ok(dir, "SUB-LIST", None)).unwrap();
    assert_eq!(subs[0]["links"], serde_json::json!([L4]));
    assert!(!subs[0]["last_error"].as_str().unwrap_or("").is_empty());
    assert!(ctl_ok(dir, "KEYS-GET", None).contains(L4));
    assert_eq!(ctl_ok(dir, "SUB-REMOVE", Some(&sub.url)), "OK");
    assert!(ctl_err(dir, "SUB-REMOVE", Some(&sub.url)).contains("no such subscription"));
    assert_eq!(ctl_ok(dir, "SUB-LIST", None), "[]");
    assert!(!dir.join("subscriptions.json").exists());
    assert_eq!(ctl_ok(dir, "KEYS-GET", None).lines().count(), 2);

    // Proxy group and persistent manual selection.
    let g: Value = serde_json::from_str(&ctl_ok(dir, "PROXY-GROUP", None)).unwrap();
    assert_eq!(g["available"], true);
    assert_eq!(g["auto"], true);
    assert_eq!(g["members"].as_array().unwrap().len(), 2);
    assert_eq!(g["members"][0]["name"], "A");
    assert!(
        g["members"][1]["name"]
            .as_str()
            .unwrap()
            .contains("Renamed")
    );
    assert!(ctl_err(dir, "PROXY-SELECT", Some("proxy-9")).contains("proxy-0"));
    assert_eq!(ctl_ok(dir, "PROXY-SELECT", Some("proxy-1")), "OK");
    let g: Value = serde_json::from_str(&ctl_ok(dir, "PROXY-GROUP", None)).unwrap();
    assert_eq!(g["auto"], false);
    assert_eq!(g["selected"], "proxy-1");
    let state_json: Value =
        serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state_json["selected_proxy"], "proxy-1");
    assert_eq!(ctl_ok(dir, "PROXY-SELECT", Some("auto")), "OK");

    // Firewall CRUD and validation.
    assert_eq!(ctl_ok(dir, "FIREWALL-LIST", None), "[]");
    let rule = serde_json::json!({"action":"block","domain":"ads.example.com"});
    let added: Value =
        serde_json::from_str(&ctl_ok(dir, "FIREWALL-ADD", Some(&rule.to_string()))).unwrap();
    let rid = added["id"].as_str().unwrap().to_string();
    assert!(!rid.is_empty());
    assert_eq!(added["action"], "block");
    assert!(dir.join("firewall.json").exists());
    let dup = serde_json::json!({"id": rid, "action":"block","domain":"x.com"});
    assert!(ctl_err(dir, "FIREWALL-ADD", Some(&dup.to_string())).contains("already exists"));
    let invalid = serde_json::json!({"action":"deny","domain":"x.com"});
    assert!(ctl_err(dir, "FIREWALL-ADD", Some(&invalid.to_string())).contains("unknown action"));
    let list: Value = serde_json::from_str(&ctl_ok(dir, "FIREWALL-LIST", None)).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(ctl_ok(dir, "FIREWALL-REMOVE", Some(&rid)), "OK");
    assert_eq!(ctl_ok(dir, "FIREWALL-LIST", None), "[]");
    assert!(!dir.join("firewall.json").exists());
    assert!(ctl_err(dir, "FIREWALL-REMOVE", Some(&rid)).contains("no such firewall rule"));

    // Connections / traffic / console: off mode reports no_mode; TRAFFIC with
    // Clash enabled but no running local API returns the explicit unavailable
    // error rather than fake zero/success.
    let conns: Value = serde_json::from_str(&ctl_ok(dir, "CONNECTIONS", None)).unwrap();
    assert_eq!(conns["state"], "no_mode");
    assert!(conns["rows"].is_null());
    assert!(ctl_err(dir, "CONNECTION-CLOSE", Some("nope")).contains("no such connection"));
    let traffic_err = ctl_err(dir, "TRAFFIC", None);
    assert!(traffic_err.contains("not running"), "{traffic_err}");
    assert_eq!(ctl_ok(dir, "CONSOLE-POLL", Some("0")), "[]");

    // Platform-owned verbs are registered (never "unknown command"). When the
    // sibling platform crate is linked we only invoke side-effect-free verbs
    // against the synthetic config dir so tests never touch real OS state.
    let platform_cases: &[(&str, &str)] = if cfg!(feature = "platform") {
        &[
            ("SYSPROXY-CONFIG", ""),
            ("SYSPROXY-SET", "{not-json"),
            ("SYSPROXY-IMPORT", "!!!notbase64"),
            ("PROC-LIST-ROUTED", ""),
            ("APP-LIST-ROUTED", ""),
            ("APP-LIST-PROXIED", ""),
            ("PROC-LAUNCH", "not-json"),
            ("APP-LAUNCH", ""),
        ]
    } else {
        &[
            ("SYSPROXY-STATUS", ""),
            ("SYSPROXY-SET", "{}"),
            ("SYSPROXY-CONFIG", ""),
            ("SYSPROXY-IMPORT", "aGVsbG8="),
            ("SYSPROXY-RECLAIM-PORT", ""),
            ("PROC-LIST", ""),
            ("PROC-LIST-ROUTED", ""),
            ("PROC-ROUTE", "99999999"),
            ("PROC-UNROUTE", "99999999"),
            ("PROC-KILL", "99999999"),
            ("PROC-RESTART", "99999999"),
            ("PROC-LAUNCH", "[]"),
            ("APP-LIST", ""),
            ("APP-LIST-ROUTED", ""),
            ("APP-ROUTE", "com.invalid.app"),
            ("APP-UNROUTE", "com.invalid.app"),
            ("APP-LIST-PROXIED", ""),
            ("APP-LAUNCH", "/nonexistent.app"),
            (
                "APP-SET-ENABLED",
                r#"{"bundleID":"com.invalid.app","enabled":true}"#,
            ),
            ("APP-REMOVE", "com.invalid.app"),
        ]
    };
    for (verb, arg) in platform_cases {
        let (_, _, err) = ctl(dir, verb, if arg.is_empty() { None } else { Some(arg) });
        assert!(
            !err.contains("unknown command"),
            "{verb} was not registered: {err}"
        );
    }
    if cfg!(feature = "platform") {
        let cfg_ini: String = ctl_ok(dir, "SYSPROXY-CONFIG", None);
        assert!(cfg_ini.contains("[settings]"), "{cfg_ini}");
        assert_eq!(ctl_ok(dir, "APP-LIST-PROXIED", None), "[]");
        assert_eq!(ctl_ok(dir, "PROC-LIST-ROUTED", None), "[]");
        assert_eq!(ctl_ok(dir, "APP-LIST-ROUTED", None), "[]");
    }
    // MODE transitions: VPN always fails closed (no TUN driver); proxy fails
    // closed without the engine, while the engine-linked build starts/stop
    // listeners explicitly.
    let vpn_err = ctl_err(dir, "MODE", Some("vpn"));
    assert!(
        vpn_err.contains("VPN (TUN) mode is not available"),
        "{vpn_err}"
    );
    assert!(ctl_err(dir, "MODE", Some("bogus")).contains("unknown mode"));
    if cfg!(feature = "engine") {
        // Keep one link loaded while exercising proxy listeners (no URLTest
        // probes with a single member, no outbound dials on loopback:9).
        assert_eq!(ctl_ok(dir, "MODE", Some("proxy")), "OK");
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "proxy");
        assert_eq!(ctl_ok(dir, "MODE", Some("off")), "OK");
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "off");
        assert!(ctl(dir, "TRAFFIC", None).0 != 0);
    } else {
        let proxy_err = ctl_err(dir, "MODE", Some("proxy"));
        assert!(
            proxy_err.contains("protocol engine unavailable"),
            "{proxy_err}"
        );
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "off");
        assert_eq!(ctl_ok(dir, "MODE", Some("off")), "OK");
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "off");
        assert!(ctl(dir, "TRAFFIC", None).0 != 0);
        let proxy_err = ctl_err(dir, "MODE", Some("proxy"));
        assert!(proxy_err.contains("protocol engine unavailable"));
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "off");
    }

    // --status / remote invocation while running: no second instance; remote
    // --proxy fails closed without engine and enables proxy mode with engine.
    let (code, out, err) = run_cmd(dir, &["--status"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(&format!("singctl: PID {}, mode off", pid)));
    let (code, out, err) = run_cmd(dir, &["--proxy"]);
    if cfg!(feature = "engine") {
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains(&format!("singctl: instance PID {}, mode proxy", pid)),
            "{out}"
        );
        let (code, out, err) = run_cmd(dir, &[]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains(&format!("singctl: instance PID {}, mode proxy", pid)),
            "{out}"
        );
        assert_eq!(ctl_ok(dir, "MODE", Some("off")), "OK");
    } else {
        assert_eq!(code, 1);
        assert!(err.contains("protocol engine unavailable"), "{err}");
        let (code, out, err) = run_cmd(dir, &[]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains(&format!("singctl: instance PID {}, mode off", pid)));
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["pid"], pid);
        assert_eq!(st["mode"], "off");
    }

    // --stop without --yes on non-TTY cancels; --yes stops cleanly.
    let (code, out, _err) = clean_cmd(dir, &["--stop"])
        .stdin(Stdio::null())
        .output()
        .map(|o| {
            (
                o.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&o.stdout).to_string(),
                String::from_utf8_lossy(&o.stderr).to_string(),
            )
        })
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "cancelled");
    assert_eq!(ctl(dir, "STATUS", None).0, 0);
    let out_log = proc.out();
    let err_log = proc.err();
    proc.stop();
    assert!(!dir.join("instance.json").exists());
    assert!(!dir.join("control.sock").exists());
    assert!(!out_log.contains(L1), "stdout leaked key: {out_log}");
    assert!(!err_log.contains(L1), "stderr leaked key: {err_log}");
    // Permissions of all sensitive files.
    assert_eq!(fs::symlink_metadata(dir).unwrap().mode() & 0o777, 0o700);
    for f in ["profile.txt", "singbox.log"] {
        if dir.join(f).exists() {
            let mode = fs::symlink_metadata(dir.join(f)).unwrap().mode() & 0o777;
            if f == "profile.txt" {
                assert_eq!(mode, 0o600);
            }
        }
    }
    // Lock released: a new foreground instance can start.
    let proc2 = FgProcess::start(
        dir,
        &[
            "--headless",
            "--proxy",
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ],
    );
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    if cfg!(feature = "engine") {
        assert_eq!(st["mode"], "proxy");
        assert!(!proc2.err().contains("protocol engine unavailable"));
    } else {
        assert_eq!(st["mode"], "off");
        assert!(proc2.err().contains("protocol engine unavailable"));
    }
    // Persisted manual selection state is restored (auto from last select).
    let g: Value = serde_json::from_str(&ctl_ok(dir, "PROXY-GROUP", None)).unwrap();
    assert_eq!(g["auto"], true);
    proc2.stop();
}

#[test]
fn daemon_mode_detached_single_instance_race_and_no_secret_argv() {
    let tmp = TempDir::new("daemon");
    let dir = tmp.path();
    let socks = free_socks_port();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    let port_s = socks.to_string();
    let (code, out, err) = run_cmd(
        dir,
        &[
            "--daemon",
            "--key",
            L1,
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
            "--clash-secret",
            "topsecret-clash",
        ],
    );
    assert_eq!(code, 0, "daemon parent failed: {err}");
    assert!(out.contains("daemon started in the background"), "{out}");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    let _daemon_guard = DaemonGuard::from_status(dir, &st);
    let pid = st["pid"].as_i64().unwrap() as i32;
    assert_eq!(st["mode"], "off");
    let inst: Value =
        serde_json::from_slice(&fs::read(dir.join("instance.json")).unwrap()).unwrap();
    assert_eq!(inst["pid"], pid);
    assert_eq!(inst["clash_api_addr"], clash_addr);
    assert_eq!(inst["clash_secret"], "topsecret-clash");
    assert_eq!(inst["mode"], "off");
    assert_eq!(
        fs::symlink_metadata(dir.join("instance.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(dir.join("control.sock"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(dir.join("instance.lock"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(dir.join("profile.txt")).unwrap(), L1);

    // Child argv must not contain the key or Clash secret.
    if let Ok(ps) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .output()
    {
        let args = String::from_utf8_lossy(&ps.stdout);
        assert!(args.contains("--headless"), "child argv: {args}");
        assert!(!args.contains("vless://"), "key leaked into argv: {args}");
        assert!(
            !args.contains("topsecret-clash"),
            "secret leaked into argv: {args}"
        );
    }

    // A second daemon launch does not replace or kill the running instance.
    let (code, _, err) = run_cmd(
        dir,
        &[
            "--daemon",
            "--key",
            L2,
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("already running"), "{err}");
    let st2: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st2["pid"], pid);
    assert_eq!(fs::read_to_string(dir.join("profile.txt")).unwrap(), L1);

    // Stop the daemon.
    let (code, out, err) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("asked PID"));
    assert!(wait_pid_dead_or_zombie(pid, Duration::from_secs(5)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while dir.join("control.sock").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!dir.join("control.sock").exists());
    assert!(!dir.join("instance.json").exists());

    // Daemon with a subscription: parent fetches and persists, child restores.
    let sub = MockSub::start(&[L3]);
    let socks2 = free_socks_port();
    let port2 = socks2.to_string();
    let clash2 = free_clash_port(socks2);
    let clash2_addr = format!("127.0.0.1:{}", clash2);
    let (code, out, err) = run_cmd(
        dir,
        &[
            "--daemon",
            "--sub",
            &sub.url,
            "--port",
            &port2,
            "--clash-api",
            &clash2_addr,
        ],
    );
    assert_eq!(code, 0, "daemon with sub failed: {err}");
    assert!(out.contains("daemon started"));
    let keys = ctl_ok(dir, "KEYS-GET", None);
    assert!(keys.contains(L3), "subscription server missing: {keys}");
    let subs: Value = serde_json::from_str(&ctl_ok(dir, "SUB-LIST", None)).unwrap();
    assert_eq!(subs.as_array().unwrap().len(), 1);
    assert_eq!(subs[0]["links"], serde_json::json!([L3]));
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    let guard2 = DaemonGuard::from_status(dir, &st);
    let pid2 = st["pid"].as_i64().unwrap() as i32;
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid2, Duration::from_secs(5)));
    guard2.stop();

    // Concurrent daemon launches: exactly one wins the lifetime lock.
    let socks3 = free_socks_port();
    let port3 = socks3.to_string();
    let clash3 = free_clash_port(socks3);
    let clash3_addr = format!("127.0.0.1:{}", clash3);
    let a = clean_cmd(
        dir,
        &[
            "--daemon",
            "--key",
            L1,
            "--port",
            &port3,
            "--clash-api",
            &clash3_addr,
        ],
    )
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let b = clean_cmd(
        dir,
        &[
            "--daemon",
            "--key",
            L1,
            "--port",
            &port3,
            "--clash-api",
            &clash3_addr,
        ],
    )
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let oa = a.wait_with_output().unwrap();
    let ob = b.wait_with_output().unwrap();
    let ca = oa.status.code().unwrap_or(-1);
    let cb = ob.status.code().unwrap_or(-1);
    assert!(
        (ca == 0) ^ (cb == 0),
        "expected exactly one daemon winner: a={ca} {:?} b={cb} {:?}",
        String::from_utf8_lossy(&oa.stderr),
        String::from_utf8_lossy(&ob.stderr)
    );
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    let guard3 = DaemonGuard::from_status(dir, &st);
    let pid3 = st["pid"].as_i64().unwrap() as i32;
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid3, Duration::from_secs(5)));
    guard3.stop();

    // --daemon --vpn starts the daemon but stays off with an explicit error
    // in the log (never claims VPN protection).
    let socks4 = free_socks_port();
    let port4 = socks4.to_string();
    let clash4 = free_clash_port(socks4);
    let clash4_addr = format!("127.0.0.1:{}", clash4);
    let (code, _, err) = run_cmd(
        dir,
        &[
            "--daemon",
            "--vpn",
            "--key",
            L1,
            "--port",
            &port4,
            "--clash-api",
            &clash4_addr,
        ],
    );
    assert_eq!(code, 0, "{err}");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    let log = fs::read_to_string(dir.join("singbox.log")).unwrap_or_default();
    assert!(
        log.contains("VPN (TUN) mode is not available"),
        "log: {log}"
    );
    let guard4 = DaemonGuard::from_status(dir, &st);
    let pid4 = st["pid"].as_i64().unwrap() as i32;
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid4, Duration::from_secs(5)));
    guard4.stop();
    let _ = wait_pid_gone;
}

#[test]
fn migration_on_startup_and_corrupt_original_recovery() {
    let tmp = TempDir::new("migstart");
    let dir = tmp.path();
    let profile = format!("{}\n{}\n{}", L1, L1, L2);
    fs::write(dir.join("profile.txt"), &profile).unwrap();
    let subs = serde_json::json!([{
        "url": "https://panel.example.com/sub/token",
        "added_at": "2026-01-02T03:04:05Z",
        "last_update": "2026-01-03T04:05:06Z",
        "links": [L3],
        "meta": {"title":"P","expire":"2026-06-01T00:00:00Z","future_meta":1},
        "unknown_sub":"keep"
    }]);
    fs::write(
        dir.join("subscriptions.json"),
        serde_json::to_vec_pretty(&subs).unwrap(),
    )
    .unwrap();
    let rules =
        serde_json::json!([{"id":"r1","action":"allow","cidr":"10.0.0.0/8","unknown_rule":7}]);
    fs::write(
        dir.join("firewall.json"),
        serde_json::to_vec_pretty(&rules).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("sysproxy.ini"),
        b"[settings]\nmode = off\nhost = 127.0.0.1\nport = 2080\nservice = Wi-Fi\npac_port = 0\n",
    )
    .unwrap();
    fs::write(dir.join("autostart-mode.txt"), b"off").unwrap();
    fs::write(dir.join("vpn-fail-closed"), b"0").unwrap();
    fs::write(dir.join("intro-shown"), b"1").unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    for f in [
        "profile.txt",
        "subscriptions.json",
        "firewall.json",
        "sysproxy.ini",
        "autostart-mode.txt",
    ] {
        fs::set_permissions(dir.join(f), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let socks = free_socks_port();
    let port_s = socks.to_string();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    let proc = FgProcess::start(
        dir,
        &["--headless", "--port", &port_s, "--clash-api", &clash_addr],
    );
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    // Imported profile is deduplicated in the effective runtime like v1.17,
    // while the on-disk profile keeps its order and duplicate lines.
    let keys = ctl_ok(dir, "KEYS-GET", None);
    assert_eq!(keys, format!("{}\n{}\n{}", L1, L2, L3));
    assert_eq!(
        fs::read_to_string(dir.join("profile.txt")).unwrap(),
        profile
    );
    let subsv: Value = serde_json::from_str(&ctl_ok(dir, "SUB-LIST", None)).unwrap();
    assert_eq!(subsv[0]["unknown_sub"], "keep");
    assert_eq!(subsv[0]["meta"]["future_meta"], 1);
    let fw: Value = serde_json::from_str(&ctl_ok(dir, "FIREWALL-LIST", None)).unwrap();
    assert_eq!(fw[0]["unknown_rule"], 7);
    let settings: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
    assert_eq!(settings["AutostartMode"], "off");
    assert_eq!(fs::symlink_metadata(dir).unwrap().mode() & 0o777, 0o700);
    for f in [
        "profile.txt",
        "subscriptions.json",
        "firewall.json",
        "sysproxy.ini",
        "autostart-mode.txt",
        "vpn-fail-closed",
        "intro-shown",
    ] {
        assert_eq!(
            fs::symlink_metadata(dir.join(f)).unwrap().mode() & 0o777,
            0o600,
            "{f}"
        );
    }
    let backups: Vec<_> = fs::read_dir(dir.join("backups"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        fs::symlink_metadata(&backups[0]).unwrap().mode() & 0o777,
        0o700
    );
    assert!(backups[0].join("manifest.json").exists());
    proc.stop();
    // Second start is idempotent (no second snapshot).
    let proc2 = FgProcess::start(
        dir,
        &["--headless", "--port", &port_s, "--clash-api", &clash_addr],
    );
    let backups: Vec<_> = fs::read_dir(dir.join("backups"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1);
    proc2.stop();

    // Corrupt legacy file: original preserved, warning names path, service
    // still starts and stays usable.
    let tmp2 = TempDir::new("corruptstart");
    let dir2 = tmp2.path();
    fs::write(dir2.join("profile.txt"), L1).unwrap();
    fs::write(dir2.join("subscriptions.json"), b"{definitely corrupt").unwrap();
    let socks2 = free_socks_port();
    let port2 = socks2.to_string();
    let clash2 = free_clash_port(socks2);
    let clash2_addr = format!("127.0.0.1:{}", clash2);
    let proc3 = FgProcess::start(
        dir2,
        &["--headless", "--port", &port2, "--clash-api", &clash2_addr],
    );
    let st: Value = serde_json::from_str(&ctl_ok(dir2, "STATUS", None)).unwrap();
    let warning = st["warning"].as_str().unwrap_or("");
    assert!(warning.contains("subscriptions.json"), "{warning}");
    assert!(warning.contains("corrupt"), "{warning}");
    assert!(warning.contains("restore"), "{warning}");
    assert_eq!(
        fs::read(dir2.join("subscriptions.json")).unwrap(),
        b"{definitely corrupt"
    );
    assert!(!dir2.join(".migration-1.18.json").exists());
    assert_eq!(ctl_ok(dir2, "KEYS-GET", None), L1);
    assert!(ctl_ok(dir2, "SUB-LIST", None) == "[]");
    proc3.stop();
    assert_eq!(
        fs::read(dir2.join("subscriptions.json")).unwrap(),
        b"{definitely corrupt"
    );

    // Corrupt profile.txt: preserved and reported, runtime has no keys.
    let tmp3 = TempDir::new("corruptprofile");
    let dir3 = tmp3.path();
    fs::write(dir3.join("profile.txt"), b"vless://not-a-key").unwrap();
    let socks3 = free_socks_port();
    let port3 = socks3.to_string();
    let clash3 = free_clash_port(socks3);
    let clash3_addr = format!("127.0.0.1:{}", clash3);
    let proc4 = FgProcess::start(
        dir3,
        &["--headless", "--port", &port3, "--clash-api", &clash3_addr],
    );
    let st: Value = serde_json::from_str(&ctl_ok(dir3, "STATUS", None)).unwrap();
    assert!(st["warning"].as_str().unwrap_or("").contains("profile.txt"));
    assert_eq!(ctl_ok(dir3, "KEYS-GET", None), "");
    assert_eq!(
        fs::read(dir3.join("profile.txt")).unwrap(),
        b"vless://not-a-key"
    );
    proc4.stop();
}

#[test]
fn update_gui_ctl_dispatch_and_env_flag_precedence() {
    let tmp = TempDir::new("dispatch");
    let dir = tmp.path();
    if !cfg!(feature = "ui") {
        let (code, _, err) = run_cmd(dir, &["gui"]);
        assert_eq!(code, 1);
        assert!(err.contains("gui is unavailable"), "{err}");
    }
    if !cfg!(feature = "update") {
        let (code, _, err) = run_cmd(dir, &["update", "check", "--json"]);
        assert_eq!(code, 1);
        assert!(err.contains("update is unavailable"), "{err}");
    } else {
        let (code, out, err) = run_cmd(dir, &["update", "--help"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("singctl update check"), "{out}");
        let (code, out, _err) = run_cmd(dir, &["update", "bogus", "--json"]);
        assert_ne!(code, 0);
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["status"], "error");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("unknown update command")
        );
    }
    let (code, _, err) = run_cmd(dir, &["ctl"]);
    assert_eq!(code, 1);
    assert!(err.contains("ctl needs a VERB"));
    let (code, _, err) = run_cmd(dir, &["ctl", "STATUS"]);
    assert_eq!(code, 1);
    assert!(err.contains("control socket connect failed"), "{err}");

    // Flags win over environment defaults (SINGCTL_PORT invalid is ignored
    // when --port is given). Also verifies --env-file loading key values.
    let socks = free_socks_port();
    let port_s = socks.to_string();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    fs::write(
        dir.join("keys.env"),
        format!("SINGCTL_PORT=not-a-number\nSINGCTL_KEY={}\n", L1),
    )
    .unwrap();
    let out_path = dir.join("env-out.log");
    let err_path = dir.join("env-err.log");
    let child = clean_cmd(
        dir,
        &[
            "--headless",
            "--proxy",
            "--env-file",
            "keys.env",
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ],
    )
    .env("SINGCTL_PORT", "also-not-a-number")
    .stdin(Stdio::null())
    .stdout(Stdio::from(fs::File::create(&out_path).unwrap()))
    .stderr(Stdio::from(fs::File::create(&err_path).unwrap()))
    .spawn()
    .unwrap();
    let mut proc = FgProcess {
        child,
        out_path,
        err_path,
        dir: dir.to_path_buf(),
    };
    proc.wait_ready();
    assert_eq!(ctl_ok(dir, "KEYS-GET", None), L1);
    let (code, out, err) = ctl(dir, "NOPE-VERB", None);
    assert_eq!(code, 1);
    assert!(err.contains("unknown command"), "{err}");
    let _ = out;
    // ctl passes an argument containing spaces intact.
    let rule = r#"{"action":"block","domain":"x.example"}"#;
    assert!(ctl_ok(dir, "FIREWALL-ADD", Some(rule)).starts_with('{'));
    proc.stop();
}

#[test]
fn logs_attach_no_save_and_clash_api_toggle() {
    let tmp = TempDir::new("flags");
    let dir = tmp.path();
    let socks = free_socks_port();
    let port_s = socks.to_string();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);

    // --headless --logs streams logs to stdout and keeps log path empty.
    let out_path = dir.join("stream-out.log");
    let err_path = dir.join("stream-err.log");
    let mut log_args: Vec<&str> = vec![
        "--headless",
        "--logs",
        "--key",
        L1,
        "--port",
        &port_s,
        "--clash-api",
        &clash_addr,
    ];
    if !cfg!(feature = "engine") {
        log_args.insert(1, "--proxy");
    }
    let child = clean_cmd(dir, &log_args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(fs::File::create(&out_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&err_path).unwrap()))
        .spawn()
        .unwrap();
    let mut proc = FgProcess {
        child,
        out_path: out_path.clone(),
        err_path: err_path.clone(),
        dir: dir.to_path_buf(),
    };
    proc.wait_ready();
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    let inst: Value =
        serde_json::from_slice(&fs::read(dir.join("instance.json")).unwrap()).unwrap();
    assert_eq!(inst["log_path"], "");
    let streamed = proc.out();
    assert!(streamed.contains("service state initialized"), "{streamed}");
    if cfg!(feature = "engine") {
        assert!(!proc.err().contains("protocol engine unavailable"));
    } else {
        assert!(proc.err().contains("protocol engine unavailable"));
    }
    proc.stop();

    // --attach tails the log and detaches on SIGINT without stopping service.
    let proc_args: &[&str] = if cfg!(feature = "engine") {
        &["--headless", "--port", &port_s, "--clash-api", &clash_addr]
    } else {
        &[
            "--headless",
            "--proxy",
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ]
    };
    let proc2 = FgProcess::start(dir, proc_args);
    let attach_out = dir.join("attach-out.log");
    let attach = clean_cmd(dir, &["--attach"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(fs::File::create(&attach_out).unwrap()))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let text = fs::read_to_string(&attach_out).unwrap_or_default();
        if text.contains("attached to PID") && text.contains("tailing") {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let text = fs::read_to_string(&attach_out).unwrap_or_default();
    assert!(text.contains("attached to PID"), "{text}");
    let mut attach = attach;
    unsafe {
        libc::kill(attach.id() as i32, libc::SIGINT);
    }
    let status = attach.wait().unwrap();
    assert!(status.success(), "attach exit: {status:?}");
    assert_eq!(ctl(dir, "STATUS", None).0, 0);
    proc2.stop();

    // --no-save loads the key in memory but leaves profile.txt untouched.
    let before = fs::read_to_string(dir.join("profile.txt")).unwrap();
    let mut proc3_args: Vec<&str> = vec![
        "--headless",
        "--no-save",
        "--key",
        L2,
        "--port",
        &port_s,
        "--clash-api",
        &clash_addr,
    ];
    if !cfg!(feature = "engine") {
        proc3_args.insert(1, "--proxy");
    }
    let proc3 = FgProcess::start(dir, &proc3_args);
    assert_eq!(ctl_ok(dir, "KEYS-GET", None), L2);
    assert_eq!(fs::read_to_string(dir.join("profile.txt")).unwrap(), before);
    proc3.stop();
    let proc4 = FgProcess::start(dir, proc_args);
    assert_eq!(ctl_ok(dir, "KEYS-GET", None), before.trim());

    // Disable Clash API live, check API-disabled connection/traffic/group
    // behavior, then re-enable on the same address (listener restart).
    assert_eq!(ctl_ok(dir, "KEYS-ADD", Some(L2)), "OK");
    let disable = serde_json::json!({"SocksPort": socks, "ClashEnabled": false, "ClashAddr": ""});
    assert_eq!(
        ctl_ok(dir, "SETTINGS-SET", Some(&disable.to_string())),
        "OK"
    );
    let s: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
    assert_eq!(s["ClashEnabled"], false);
    assert_eq!(s["ClashAddr"], "");
    let conns: Value = serde_json::from_str(&ctl_ok(dir, "CONNECTIONS", None)).unwrap();
    assert_eq!(conns["state"], "no_mode");
    assert!(conns["rows"].is_null());
    let traffic: Value = serde_json::from_str(&ctl_ok(dir, "TRAFFIC", None)).unwrap();
    assert_eq!(traffic["up"], 0);
    assert_eq!(traffic["down"], 0);
    assert!(ctl_err(dir, "PROXY-GROUP", None).contains("Clash API is disabled"));
    let enable =
        serde_json::json!({"SocksPort": socks, "ClashEnabled": true, "ClashAddr": clash_addr});
    assert_eq!(ctl_ok(dir, "SETTINGS-SET", Some(&enable.to_string())), "OK");
    let s: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
    assert_eq!(s["ClashEnabled"], true);
    assert_eq!(s["ClashAddr"], clash_addr);
    let conns: Value = serde_json::from_str(&ctl_ok(dir, "CONNECTIONS", None)).unwrap();
    assert_eq!(conns["state"], "no_mode");
    let g: Value = serde_json::from_str(&ctl_ok(dir, "PROXY-GROUP", None)).unwrap();
    assert_eq!(g["available"], true);
    proc4.stop();

    // Disabling Clash API at startup persists across restart (settings.json).
    let proc5_args: &[&str] = if cfg!(feature = "engine") {
        &["--headless", "--port", &port_s]
    } else {
        &["--headless", "--proxy", "--port", &port_s]
    };
    let proc5 = FgProcess::start(dir, proc5_args);
    let s: Value = serde_json::from_str(&ctl_ok(dir, "SETTINGS-GET", None)).unwrap();
    // Last run re-enabled Clash, so this restart is enabled again; the
    // explicit --clash-api omission still uses persisted settings.
    assert_eq!(s["ClashEnabled"], true);
    assert_eq!(s["ClashAddr"], clash_addr);
    proc5.stop();
}

#[test]
fn control_contract_lists_all_43_unique_verbs() {
    use std::collections::BTreeSet;
    let verbs: BTreeSet<&str> = singctl::service::ALL_CONTROL_VERBS
        .iter()
        .copied()
        .collect();
    assert_eq!(singctl::service::ALL_CONTROL_VERBS.len(), 43);
    assert_eq!(verbs.len(), 43);
    for expected in [
        "STATUS",
        "STOP",
        "MODE",
        "SETTINGS-GET",
        "SETTINGS-SET",
        "CONSOLE-POLL",
        "TRAFFIC",
        "KEYS-GET",
        "KEYS-ADD",
        "KEYS-ADD-CONFIG",
        "KEYS-REMOVE",
        "KEYS-RENAME",
        "SUB-LIST",
        "SUB-ADD",
        "SUB-REMOVE",
        "SUB-UPDATE",
        "PROXY-GROUP",
        "PROXY-SELECT",
        "SYSPROXY-STATUS",
        "SYSPROXY-SET",
        "SYSPROXY-CONFIG",
        "SYSPROXY-IMPORT",
        "SYSPROXY-RECLAIM-PORT",
        "PROC-LIST",
        "PROC-LIST-ROUTED",
        "PROC-ROUTE",
        "PROC-UNROUTE",
        "PROC-KILL",
        "PROC-RESTART",
        "PROC-LAUNCH",
        "APP-LIST",
        "APP-LIST-ROUTED",
        "APP-ROUTE",
        "APP-UNROUTE",
        "APP-LIST-PROXIED",
        "APP-LAUNCH",
        "APP-SET-ENABLED",
        "APP-REMOVE",
        "CONNECTIONS",
        "CONNECTION-CLOSE",
        "FIREWALL-LIST",
        "FIREWALL-ADD",
        "FIREWALL-REMOVE",
    ] {
        assert!(verbs.contains(expected), "missing verb {expected}");
    }
}

#[test]
fn ui_launch_dispatch_packaging_template_and_cli_symlink_behavior() {
    use singctl::cli::{Invocation, classify_invocation};
    let none: Vec<String> = Vec::new();
    assert_eq!(classify_invocation(&none, Some("1")), Invocation::Gui);
    assert_eq!(
        classify_invocation(&["-psn_0_12345".to_string()], Some("1")),
        Invocation::Gui
    );
    assert_eq!(classify_invocation(&none, None), Invocation::Cli);
    assert_eq!(classify_invocation(&none, Some("0")), Invocation::Cli);
    let status = vec!["--status".to_string()];
    assert_eq!(classify_invocation(&status, Some("1")), Invocation::Cli);
    let version = vec!["--version".to_string()];
    assert_eq!(classify_invocation(&version, Some("1")), Invocation::Cli);
    assert_eq!(
        classify_invocation(&["gui".to_string()], None),
        Invocation::Gui
    );
    assert_eq!(
        classify_invocation(
            &[
                "update".to_string(),
                "check".to_string(),
                "--json".to_string()
            ],
            Some("1")
        ),
        Invocation::Update(vec!["check".into(), "--json".into()])
    );
    assert_eq!(
        classify_invocation(&["ctl".to_string(), "STATUS".to_string()], None),
        Invocation::Ctl(vec!["STATUS".into()])
    );

    // The macOS .app packaging template must set the Finder marker and keep
    // the shared executable name.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let template =
        fs::read_to_string(manifest_dir.join("platform/packaging/macos/Info.plist.template"))
            .expect("macOS Info.plist template");
    assert!(template.contains("<key>CFBundleExecutable</key>"));
    assert!(template.contains("<string>singctl</string>"));
    assert!(template.contains("<key>LSEnvironment</key>"));
    assert!(template.contains("<key>SINGCTL_GUI_LAUNCH</key>"));
    assert!(template.contains("<string>1</string>"));
    let linux_desktop =
        fs::read_to_string(manifest_dir.join("platform/packaging/linux/singctl.desktop.template"))
            .expect("Linux desktop template");
    assert!(
        linux_desktop.contains("Exec=__BIN__ gui"),
        "{linux_desktop}"
    );

    // CLI symlink/invocation behavior is unchanged even when the Finder env
    // variable is present, as long as normal CLI arguments are supplied.
    let tmp = TempDir::new("uidispatch");
    let dir = tmp.path();
    let out = clean_cmd(dir, &["--version"])
        .env("SINGCTL_GUI_LAUNCH", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("singctl {}", env!("CARGO_PKG_VERSION"))
    );
    // With args, the GUI marker must not intercept --status: isolated config
    // has no service, so this returns the normal CLI control error instead of
    // opening a window.
    let out = clean_cmd(dir, &["--status"])
        .env("SINGCTL_GUI_LAUNCH", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no running singctl instance found"));
    // Explicit update subcommand still works with the Finder marker set when
    // the updater is linked, and fails closed with an explicit build error
    // when it is not.
    let out = clean_cmd(dir, &["update", "--help"])
        .env("SINGCTL_GUI_LAUNCH", "1")
        .output()
        .unwrap();
    if cfg!(feature = "update") {
        assert_eq!(out.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&out.stdout).contains("singctl update check"));
    } else {
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("update is unavailable"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn gui_finder_preview_have_no_service_file_or_setting_effects() {
    let tmp = TempDir::new("guipreview");
    let dir = tmp.path();
    let cfg = dir.join("cfg");
    // Preview launches (both explicit `gui` and Finder no-arg form) must not
    // create the config dir, a control socket/service, logs or settings.
    for (args, finder) in [(&["gui"][..], false), (&[][..], true)] {
        let mut cmd = clean_cmd(dir, args);
        cmd.env("SINGCTL_CONFIG_DIR", &cfg)
            .env("SINGCTL_UI_PREVIEW", "1")
            .env("SINGCTL_UI_SOLID", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if finder {
            cmd.env("SINGCTL_GUI_LAUNCH", "1");
        } else {
            cmd.env_remove("SINGCTL_GUI_LAUNCH");
        }
        let mut child = cmd.spawn().expect("spawn preview");
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        assert!(
            !cfg.exists(),
            "preview created config dir {}",
            cfg.display()
        );
        assert!(!dir.join("control.sock").exists());
        assert!(!dir.join("instance.json").exists());
        let leftovers: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
            .collect();
        assert!(leftovers.is_empty(), "preview left files: {leftovers:?}");
        assert!(ctl(dir, "STATUS", None).0 != 0);
    }
}

#[test]
fn on_demand_daemon_without_mode_never_applies_persisted_proxy_or_autostart() {
    let tmp = TempDir::new("daemonguard");
    let dir = tmp.path();
    // Synthetic state that would previously have restored proxy/autostart.
    fs::write(dir.join("profile.txt"), L1).unwrap();
    fs::set_permissions(dir.join("profile.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    let settings = serde_json::json!({
        "SocksPort": 0,
        "ClashEnabled": true,
        "ClashAddr": "127.0.0.1:9090",
        "URLTestURL": "",
        "URLTestInterval": "",
        "URLTestTolerance": 0,
        "SaveProfile": true,
        "AutostartMode": "proxy"
    });
    fs::write(
        dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("state.json"), br#"{"active_mode":"proxy"}"#).unwrap();
    for f in ["settings.json", "state.json"] {
        fs::set_permissions(dir.join(f), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let socks = free_socks_port();
    let port_s = socks.to_string();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    let (code, _, err) = run_cmd(
        dir,
        &["--daemon", "--clash-api", &clash_addr, "--port", &port_s],
    );
    assert_eq!(code, 0, "{err}");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off", "on-demand daemon must stay off");
    let guard = DaemonGuard::from_status(dir, &st);
    let pid = st["pid"].as_i64().unwrap() as i32;
    let log = fs::read_to_string(dir.join("singbox.log")).unwrap_or_default();
    assert!(!log.contains("proxy mode up"), "{log}");
    let state: Value = serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["active_mode"], "off");
    assert_eq!(ctl_ok(dir, "KEYS-GET", None), L1);
    // Persisted autostart setting is untouched; only explicit MODE would act.
    let saved: Value =
        serde_json::from_slice(&fs::read(dir.join("settings.json")).unwrap()).unwrap();
    assert_eq!(saved["AutostartMode"], "proxy");
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid, Duration::from_secs(5)));
    guard.stop();
}

#[test]
fn update_consent_safe_errors_never_install_or_leak() {
    let tmp = TempDir::new("updconsent");
    let dir = tmp.path();
    if !cfg!(feature = "update") {
        let (code, _out, err) = run_cmd(
            dir,
            &["update", "install", "--confirm", "deadbeef", "--json"],
        );
        assert_ne!(code, 0);
        assert!(err.contains("update is unavailable"), "{err}");
        return;
    }
    let (code, out, err) = run_cmd(
        dir,
        &["update", "install", "--confirm", "deadbeef", "--json"],
    );
    assert_ne!(code, 0, "install without an offer must fail: {out} {err}");
    let v: Value = serde_json::from_str(out.trim())
        .unwrap_or_else(|e| panic!("expected JSON action error, got out={out:?} err={err:?}: {e}"));
    assert_eq!(v["status"], "error");
    assert!(!v["message"].as_str().unwrap_or("").is_empty());
    assert!(!out.contains("installed"));
    // No confirmation token / missing argument: parse-time JSON error, no
    // staging or operation journal is created.
    let (code, out, _) = run_cmd(dir, &["update", "install", "--json"]);
    assert_eq!(code, 2);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["status"], "error");
    assert!(v["message"].as_str().unwrap().contains("--confirm"));
    for (verb, token) in [("later", "deadbeef"), ("skip", "deadbeef")] {
        let (code, out, _) = run_cmd(dir, &["update", verb, token, "--json"]);
        assert_ne!(code, 0);
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["status"], "error");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("no pending update offer"),
            "{verb}: {v}"
        );
    }
    // Only config-dir state may exist; no staging dirs, journals or installed
    // binaries were created next to the test executable/current dir.
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            assert!(!name.starts_with(".singctl-update-op-"), "{name}");
        }
    }
    assert!(!dir.join("update/operation.json").exists());
    assert!(!dir.join("update-state.json").exists() || dir.join("update").exists());
}

#[test]
fn scheduled_auto_update_check_is_silent_in_cli_and_logs() {
    let tmp = TempDir::new("updsilent");
    let dir = tmp.path();
    // Pre-seed a future auto check window so the scheduled check returns
    // deferred without any network access; it must not print its JSON reply
    // (or any offer/token) to redirected stdout/stderr or singbox.log.
    let update_dir = dir.join("update");
    fs::create_dir_all(&update_dir).unwrap();
    fs::set_permissions(&update_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let state = serde_json::json!({
        "schema": 1,
        "next_auto_check_at": now + 3600
    });
    fs::write(
        update_dir.join("update-state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    fs::set_permissions(
        update_dir.join("update-state.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let socks = free_socks_port();
    let port_s = socks.to_string();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    let out_path = dir.join("silent-out.log");
    let err_path = dir.join("silent-err.log");
    let mut auto_args: Vec<&str> = vec![
        "--headless",
        "--key",
        L1,
        "--port",
        &port_s,
        "--clash-api",
        &clash_addr,
    ];
    if !cfg!(feature = "engine") {
        auto_args.insert(1, "--proxy");
    }
    let mut cmd = clean_cmd(dir, &auto_args);
    cmd.env_remove("SINGCTL_DISABLE_UPDATE_CHECK");
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(fs::File::create(&out_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&err_path).unwrap()))
        .spawn()
        .unwrap();
    let mut proc = FgProcess {
        child,
        out_path: out_path.clone(),
        err_path: err_path.clone(),
        dir: dir.to_path_buf(),
    };
    proc.wait_ready();
    // Give the startup auto-check worker time to run and return deferred.
    std::thread::sleep(Duration::from_millis(700));
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    let stdout = proc.out();
    let stderr = proc.err();
    let log = fs::read_to_string(dir.join("singbox.log")).unwrap_or_default();
    for hay in [&stdout, &stderr, &log] {
        for needle in [
            "\"status\"",
            "\"deferred\"",
            "\"token\"",
            "\"available\"",
            "\"next automatic update check",
        ] {
            assert!(
                !hay.contains(needle),
                "scheduled update reply leaked {needle}: {hay}"
            );
        }
    }
    proc.stop();
}

#[test]
fn engine_and_update_restart_mode_contract() {
    let tmp = TempDir::new("updrestart");
    let dir = tmp.path();
    let socks = free_socks_port();
    let port_s = socks.to_string();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);

    // Explicit proxy daemon request: with the engine linked it starts proxy
    // listeners; without the engine it fails closed off with an unmistakable
    // error and never claims proxy state.
    let (code, _, err) = run_cmd(
        dir,
        &[
            "--daemon",
            "--proxy",
            "--key",
            L1,
            "--port",
            &port_s,
            "--clash-api",
            &clash_addr,
        ],
    );
    assert_eq!(code, 0, "{err}");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["version"], env!("CARGO_PKG_VERSION"));
    if cfg!(feature = "engine") {
        assert_eq!(st["mode"], "proxy");
        assert!(
            !st["warning"]
                .as_str()
                .unwrap_or("")
                .contains("protocol engine unavailable"),
            "{st}"
        );
        assert_eq!(ctl_ok(dir, "MODE", Some("off")), "OK");
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "off");
        assert_eq!(ctl_ok(dir, "MODE", Some("proxy")), "OK");
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "proxy");
        // The running proxy listener is reachable on loopback.
        let probe = std::net::TcpStream::connect(("127.0.0.1", socks));
        assert!(probe.is_ok(), "proxy SOCKS listener not reachable");
    } else {
        assert_eq!(st["mode"], "off");
        assert!(
            st["warning"]
                .as_str()
                .unwrap_or("")
                .contains("protocol engine unavailable"),
            "{st}"
        );
        assert!(ctl_err(dir, "MODE", Some("proxy")).contains("protocol engine unavailable"));
        let log = fs::read_to_string(dir.join("singbox.log")).unwrap_or_default();
        assert!(log.contains("protocol engine unavailable"), "{log}");
    }
    let guard1 = DaemonGuard::from_status(dir, &st);
    let pid1 = st["pid"].as_i64().unwrap() as i32;
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid1, Duration::from_secs(5)));
    guard1.stop();
    // Stopped service remains stopped until explicitly started.
    assert!(!dir.join("control.sock").exists());
    assert!(!dir.join("instance.json").exists());
    assert!(ctl(dir, "STATUS", None).0 != 0);

    // Simulated update restart (`--daemon` without mode flags) starts off
    // with version present and no forced connection; the updater's explicit
    // MODE request restores the previous proxy mode when the engine is linked
    // and fails closed without it. The stopped service stays stopped.
    let (code, _, err) = run_cmd(
        dir,
        &["--daemon", "--port", &port_s, "--clash-api", &clash_addr],
    );
    assert_eq!(code, 0, "{err}");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    assert_eq!(st["version"], env!("CARGO_PKG_VERSION"));
    if cfg!(feature = "engine") {
        assert_eq!(ctl_ok(dir, "MODE", Some("proxy")), "OK");
        let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
        assert_eq!(st["mode"], "proxy");
        assert!(ctl_err(dir, "MODE", Some("vpn")).contains("VPN (TUN) mode is not available"));
        assert_eq!(ctl_ok(dir, "MODE", Some("off")), "OK");
    } else {
        assert!(ctl_err(dir, "MODE", Some("proxy")).contains("protocol engine unavailable"));
    }
    let guard2 = DaemonGuard::from_status(dir, &st);
    let pid2 = st["pid"].as_i64().unwrap() as i32;
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid2, Duration::from_secs(5)));
    guard2.stop();

    // Empty-profile service (off) can be restarted by `--daemon`.
    let tmp2 = TempDir::new("updrestartempty");
    let dir2 = tmp2.path();
    let socks2 = free_socks_port();
    let port2 = socks2.to_string();
    let clash2 = free_clash_port(socks2);
    let clash2_addr = format!("127.0.0.1:{}", clash2);
    let (code, _, err) = run_cmd(
        dir2,
        &["--daemon", "--port", &port2, "--clash-api", &clash2_addr],
    );
    assert_eq!(code, 0, "{err}");
    let st: Value = serde_json::from_str(&ctl_ok(dir2, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    assert_eq!(ctl_ok(dir2, "KEYS-GET", None), "");
    assert_eq!(st["version"], env!("CARGO_PKG_VERSION"));
    let guard3 = DaemonGuard::from_status(dir2, &st);
    let pid3 = st["pid"].as_i64().unwrap() as i32;
    let (code, _, _) = run_cmd(dir2, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid3, Duration::from_secs(5)));
    guard3.stop();
}
#[cfg(feature = "engine")]
#[test]
fn normal_service_launch_applies_autostart_proxy_and_update_mode_restore() {
    let tmp = TempDir::new("normalautostart");
    let dir = tmp.path();
    fs::write(dir.join("profile.txt"), L1).unwrap();
    fs::set_permissions(dir.join("profile.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    let socks = free_socks_port();
    let clash = free_clash_port(socks);
    let clash_addr = format!("127.0.0.1:{}", clash);
    let settings = serde_json::json!({
        "SocksPort": socks,
        "ClashEnabled": true,
        "ClashAddr": clash_addr,
        "URLTestURL": "",
        "URLTestInterval": "5m",
        "URLTestTolerance": 50,
        "SaveProfile": true,
        "AutostartMode": "proxy"
    });
    fs::write(
        dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("autostart-mode.txt"), b"proxy").unwrap();
    for f in ["settings.json", "autostart-mode.txt"] {
        fs::set_permissions(dir.join(f), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let port_s = socks.to_string();

    // A normal service launch (not the GUI/update on-demand `--daemon` path)
    // applies persisted autostart=proxy with the real engine.
    let proc = FgProcess::start(
        dir,
        &["--headless", "--port", &port_s, "--clash-api", &clash_addr],
    );
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "proxy", "{st}");
    assert!(std::net::TcpStream::connect(("127.0.0.1", socks)).is_ok());
    proc.stop();

    // Update restart starts `--daemon` off (no forced connection) and the
    // updater's explicit MODE restores the previous proxy mode; version is
    // reported for the updater's verification.
    let (code, _, err) = run_cmd(
        dir,
        &["--daemon", "--port", &port_s, "--clash-api", &clash_addr],
    );
    assert_eq!(code, 0, "{err}");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "off");
    assert_eq!(st["version"], env!("CARGO_PKG_VERSION"));
    let guard = DaemonGuard::from_status(dir, &st);
    let pid = st["pid"].as_i64().unwrap() as i32;
    assert_eq!(ctl_ok(dir, "MODE", Some("proxy")), "OK");
    let st: Value = serde_json::from_str(&ctl_ok(dir, "STATUS", None)).unwrap();
    assert_eq!(st["mode"], "proxy");
    assert!(std::net::TcpStream::connect(("127.0.0.1", socks)).is_ok());
    let (code, _, _) = run_cmd(dir, &["--stop", "--yes"]);
    assert_eq!(code, 0);
    assert!(wait_pid_dead_or_zombie(pid, Duration::from_secs(5)));
    guard.stop();
}
