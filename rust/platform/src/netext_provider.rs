//! Optional native Rust macOS Network Extension provider target
//! (`singctl-netext`, packaged inside
//! `Singctl.app/Contents/Library/SystemExtensions/com.singctl.proxy.netext.systemextension`).
//!
//! Policy, framing, IPC, bounded-flow tracking, SOCKS5 TCP/UDP clients and the
//! activation state machine live in `netext_core` and are unit-tested on any
//! host. The Objective-C/NetworkExtension adapter below is compile-only on
//! macOS: this project does not sign, install, activate or run the extension in
//! tests. No per-app traffic coverage is claimed without an approved signed
//! bundle on a test Mac/VM.
//!
//! TCP flows are relayed over a SOCKS5 CONNECT; UDP flows use a real SOCKS5 UDP
//! ASSOCIATE with RFC 1928 framing, IPv4/IPv6 endpoints and bounded batches.
//! Both relay paths are bounded by `FlowTracker` and cancelled on `stopProxy`.

use crate::neetext::ExtensionConfig;
use crate::netext_core::{ProviderRuntime, handle_provider_ipc};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
pub use imp::run_system_extension;

#[cfg(not(target_os = "macos"))]
pub fn run_system_extension() -> Result<(), String> {
    Err("singctl-netext is a macOS Network Extension target and cannot run on this OS".to_string())
}

#[cfg(target_os = "macos")]
mod imp {
    #![allow(deprecated)]
    use super::*;
    use crate::neetext::default_app_group_config_path;
    use crate::netext_core::{
        FlowTracker, MAX_UDP_DATAGRAM_SIZE, MAX_UDP_DATAGRAMS_PER_BATCH, SocksUdpAssociation,
        UDP_IDLE_TIMEOUT, socks5, validate_bundle_id,
    };
    use block2::{DynBlock, RcBlock};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{AnyThread, ClassType, Message, define_class};
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSError, NSNumber, NSString};
    use objc2_network_extension::{
        NEAppProxyFlow, NEAppProxyTCPFlow, NEAppProxyUDPFlow, NENetworkRule, NENetworkRuleProtocol,
        NEProvider, NEProviderStopReason, NETrafficDirection, NETransparentProxyNetworkSettings,
        NETransparentProxyProvider, NETunnelProviderProtocol, NWEndpoint, NWHostEndpoint,
    };
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream, ToSocketAddrs};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct NativeState {
        runtime: Arc<Mutex<ProviderRuntime>>,
        config_path: Option<PathBuf>,
    }

    fn state() -> &'static Mutex<NativeState> {
        static STATE: OnceLock<Mutex<NativeState>> = OnceLock::new();
        STATE.get_or_init(|| {
            let cfg = ExtensionConfig {
                targets: Vec::new(),
                socks_host: "127.0.0.1".to_string(),
                socks_port: 1080,
            };
            let runtime = ProviderRuntime::new(cfg).expect("default provider config is valid");
            Mutex::new(NativeState {
                runtime: Arc::new(Mutex::new(runtime)),
                config_path: default_config_path(),
            })
        })
    }

    fn flow_tracker() -> &'static Mutex<FlowTracker> {
        static TRACKER: OnceLock<Mutex<FlowTracker>> = OnceLock::new();
        TRACKER.get_or_init(|| Mutex::new(FlowTracker::default_limits()))
    }

    fn default_config_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| default_app_group_config_path(Path::new(&h)))
    }

    fn nsstring_to_string(value: &NSString) -> String {
        unsafe { objc2::rc::autoreleasepool(|pool| value.to_str(pool).to_string()) }
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn dictionary_config(
        dict: &NSDictionary<NSString, AnyObject>,
        base: &mut ExtensionConfig,
        config_path: &mut Option<PathBuf>,
    ) -> Result<(), String> {
        let key = |s: &str| NSString::from_str(s);
        if let Some(obj) = dict.objectForKey(&key("targets")) {
            if let Some(arr) = obj.downcast_ref::<NSArray>() {
                let mut targets = Vec::new();
                for item in arr.iter() {
                    let Some(s) = item.downcast_ref::<NSString>() else {
                        return Err(
                            "provider configuration targets contains a non-string item".to_string()
                        );
                    };
                    let s = nsstring_to_string(s);
                    validate_bundle_id(&s)?;
                    targets.push(s);
                }
                base.targets = targets;
            } else {
                return Err("provider configuration key targets is not an array".to_string());
            }
        }
        if let Some(obj) = dict.objectForKey(&key("socksHost")) {
            if let Some(s) = obj.downcast_ref::<NSString>() {
                base.socks_host = nsstring_to_string(s);
            } else {
                return Err("provider configuration key socksHost is not a string".to_string());
            }
        }
        if let Some(obj) = dict.objectForKey(&key("socksPort")) {
            if let Some(n) = obj.downcast_ref::<NSNumber>() {
                let v = n.intValue();
                if v <= 0 || v > 65535 {
                    return Err("provider configuration socksPort out of range".to_string());
                }
                base.socks_port = v as u16;
            } else {
                return Err("provider configuration key socksPort is not a number".to_string());
            }
        }
        if let Some(obj) = dict.objectForKey(&key("configPath")) {
            if let Some(s) = obj.downcast_ref::<NSString>() {
                let path = nsstring_to_string(s);
                if !path.is_empty() {
                    *config_path = Some(PathBuf::from(path));
                }
            } else {
                return Err("provider configuration key configPath is not a string".to_string());
            }
        }
        Ok(())
    }

    fn load_config_file(path: &Path) -> Result<ExtensionConfig, String> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| format!("provider config {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "provider config {} must be a regular non-symlink file",
                path.display()
            ));
        }
        if meta.len() > 64 * 1024 {
            return Err("provider config exceeds 64 KiB".to_string());
        }
        let data = std::fs::read(path)
            .map_err(|e| format!("read provider config {}: {e}", path.display()))?;
        let cfg: ExtensionConfig = serde_json::from_slice(&data)
            .map_err(|e| format!("invalid provider config JSON: {e}"))?;
        let _ = ProviderRuntime::new(cfg.clone())?;
        Ok(cfg)
    }

    fn apply_loaded_config(
        st: &mut NativeState,
        mut cfg: ExtensionConfig,
        config_path: Option<PathBuf>,
    ) -> Result<(), String> {
        if let Some(p) = config_path {
            if st.config_path.as_deref() != Some(p.as_path())
                && p.exists()
                && let Ok(file_cfg) = load_config_file(&p)
            {
                cfg = file_cfg;
            }
            st.config_path = Some(p);
        } else if let Some(p) = &st.config_path
            && p.exists()
            && let Ok(file_cfg) = load_config_file(p)
        {
            cfg = file_cfg;
        }
        let rt = ProviderRuntime::new(cfg)?;
        let mut locked = st.runtime.lock().unwrap();
        *locked = rt;
        locked.active = true;
        Ok(())
    }

    fn make_error(message: &str) -> Retained<NSError> {
        let _ = message;
        let domain = NSString::from_str("com.singctl.proxy.netext");
        unsafe { NSError::errorWithDomain_code_userInfo(&domain, 1, None) }
    }

    fn current_config() -> ExtensionConfig {
        state()
            .lock()
            .unwrap()
            .runtime
            .lock()
            .unwrap()
            .config
            .clone()
    }

    fn provider_reload() -> Result<ExtensionConfig, String> {
        let st = state().lock().unwrap();
        let path = st
            .config_path
            .clone()
            .ok_or_else(|| "provider config path is unavailable".to_string())?;
        load_config_file(&path)
    }

    fn record_error(message: &str) {
        if let Ok(st) = state().lock()
            && let Ok(mut rt) = st.runtime.lock()
        {
            rt.last_error = Some(message.to_string());
        }
    }

    unsafe fn flow_error(ptr: *mut NSError) -> Option<String> {
        if ptr.is_null() {
            None
        } else {
            let err: &NSError = unsafe { &*ptr };
            Some(format!(
                "{} [{} {}]",
                err.localizedDescription(),
                err.domain(),
                err.code()
            ))
        }
    }

    struct SendFlow<T>(Retained<T>);
    unsafe impl<T> Send for SendFlow<T> {}
    unsafe impl<T> Sync for SendFlow<T> {}
    impl<T> SendFlow<T> {
        fn into_inner(self) -> Retained<T> {
            self.0
        }
    }

    enum CancelHandle {
        Tcp(SendFlow<NEAppProxyTCPFlow>),
        Udp(SendFlow<NEAppProxyUDPFlow>),
    }

    impl CancelHandle {
        fn close(&self) {
            match self {
                CancelHandle::Tcp(flow) => unsafe {
                    flow.0.closeReadWithError(None);
                    flow.0.closeWriteWithError(None);
                },
                CancelHandle::Udp(flow) => unsafe {
                    flow.0.closeReadWithError(None);
                    flow.0.closeWriteWithError(None);
                },
            }
        }
    }

    fn active_handles() -> &'static Mutex<HashMap<u64, CancelHandle>> {
        static HANDLES: OnceLock<Mutex<HashMap<u64, CancelHandle>>> = OnceLock::new();
        HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn register_handle(id: u64, handle: CancelHandle) {
        active_handles().lock().unwrap().insert(id, handle);
    }

    fn finish_flow(id: u64) {
        active_handles().lock().unwrap().remove(&id);
        flow_tracker().lock().unwrap().release(id);
    }

    fn shutdown_flows() -> usize {
        let cancelled = flow_tracker().lock().unwrap().begin_shutdown();
        let handles: Vec<CancelHandle> = {
            let mut map = active_handles().lock().unwrap();
            map.drain().map(|(_, h)| h).collect()
        };
        for handle in &handles {
            handle.close();
        }
        cancelled.len().max(handles.len())
    }

    fn connect_socks_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve SOCKS proxy {host}:{port}: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!(
                "SOCKS proxy {host}:{port} resolved to no addresses"
            ));
        }
        let mut last = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(s) => return Ok(s),
                Err(e) => last = Some(format!("{addr}: {e}")),
            }
        }
        Err(format!(
            "connect SOCKS proxy {host}:{port}: {}",
            last.unwrap_or_else(|| "failed".to_string())
        ))
    }

    struct TcpBridge {
        flow: SendFlow<NEAppProxyTCPFlow>,
    }

    impl TcpBridge {
        fn open(&self) -> Result<(), String> {
            let (tx, rx) = mpsc::channel();
            let block = RcBlock::new(move |err: *mut NSError| {
                let res = match unsafe { flow_error(err) } {
                    None => Ok(()),
                    Some(e) => Err(format!("flow.open failed: {e}")),
                };
                let _ = tx.send(res);
            });
            unsafe {
                self.flow
                    .0
                    .openWithLocalEndpoint_completionHandler(None, &block);
            }
            rx.recv_timeout(Duration::from_secs(10))
                .map_err(|_| "flow.open timed out".to_string())?
        }

        fn read(&self) -> Result<Vec<u8>, String> {
            let (tx, rx) = mpsc::channel();
            let block = RcBlock::new(move |data: *mut NSData, err: *mut NSError| {
                let res = match unsafe { flow_error(err) } {
                    Some(e) => Err(format!("flow read error: {e}")),
                    None if data.is_null() => Ok(Vec::new()),
                    None => {
                        let d: &NSData = unsafe { &*data };
                        Ok(d.iter().collect::<Vec<u8>>())
                    }
                };
                let _ = tx.send(res);
            });
            unsafe {
                self.flow.0.readDataWithCompletionHandler(&block);
            }
            rx.recv()
                .map_err(|_| "flow read callback channel closed".to_string())?
        }

        fn write(&self, bytes: Vec<u8>) -> Result<(), String> {
            let (tx, rx) = mpsc::channel();
            let data = NSData::from_vec(bytes);
            let keep = data.clone();
            let block = RcBlock::new(move |err: *mut NSError| {
                let _keep = &keep;
                let res = match unsafe { flow_error(err) } {
                    None => Ok(()),
                    Some(e) => Err(format!("flow write error: {e}")),
                };
                let _ = tx.send(res);
            });
            unsafe {
                self.flow.0.writeData_withCompletionHandler(&data, &block);
            }
            rx.recv()
                .map_err(|_| "flow write callback channel closed".to_string())?
        }

        fn close(&self) {
            unsafe {
                self.flow.0.closeReadWithError(None);
                self.flow.0.closeWriteWithError(None);
            }
        }
    }

    impl Drop for TcpBridge {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn run_tcp_relay(
        flow: Retained<NEAppProxyTCPFlow>,
        host: String,
        port: u16,
        cfg: ExtensionConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let bridge = Arc::new(TcpBridge {
            flow: SendFlow(flow),
        });
        let stop = Arc::new(AtomicBool::new(false));
        if cancel.load(Ordering::SeqCst) {
            bridge.close();
            return Ok(());
        }
        bridge.open()?;
        if cancel.load(Ordering::SeqCst) {
            bridge.close();
            return Ok(());
        }
        let mut stream =
            connect_socks_tcp(&cfg.socks_host, cfg.socks_port, Duration::from_secs(10))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let handshake = (|| -> Result<(), String> {
            stream
                .write_all(&socks5::GREETING)
                .map_err(|e| format!("SOCKS greeting write: {e}"))?;
            let mut choice = [0u8; 2];
            stream
                .read_exact(&mut choice)
                .map_err(|e| format!("SOCKS method reply: {e}"))?;
            if !socks5::parse_method_choice(&choice) {
                return Err("SOCKS server rejected no-auth method".to_string());
            }
            let req = socks5::connect_request(&host, port)
                .ok_or_else(|| "destination hostname exceeds 255 bytes".to_string())?;
            stream
                .write_all(&req)
                .map_err(|e| format!("SOCKS CONNECT write: {e}"))?;
            let mut head = [0u8; 4];
            stream
                .read_exact(&mut head)
                .map_err(|e| format!("SOCKS CONNECT reply header: {e}"))?;
            match socks5::connect_reply_extra_length(&head) {
                socks5::ConnectReplyNext::Failed => {
                    Err("SOCKS CONNECT rejected or bad ATYP".to_string())
                }
                socks5::ConnectReplyNext::Fixed(n) => {
                    let mut rest = vec![0u8; n];
                    stream
                        .read_exact(&mut rest)
                        .map_err(|e| format!("SOCKS CONNECT reply body: {e}"))?;
                    Ok(())
                }
                socks5::ConnectReplyNext::DomainLengthByte => {
                    let mut len = [0u8; 1];
                    stream
                        .read_exact(&mut len)
                        .map_err(|e| format!("SOCKS CONNECT domain length: {e}"))?;
                    let mut rest = vec![0u8; len[0] as usize + 2];
                    stream
                        .read_exact(&mut rest)
                        .map_err(|e| format!("SOCKS CONNECT domain body: {e}"))?;
                    Ok(())
                }
            }
        })();
        if let Err(e) = handshake {
            bridge.close();
            if cancel.load(Ordering::SeqCst) {
                return Ok(());
            }
            return Err(e);
        }
        let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
        let _ = stream.set_write_timeout(None);
        let mut writer = stream
            .try_clone()
            .map_err(|e| format!("clone SOCKS stream: {e}"))?;
        let reader_bridge = bridge.clone();
        let reader_stop = stop.clone();
        let reader_cancel = cancel.clone();
        let reader = std::thread::spawn(move || {
            loop {
                if reader_stop.load(Ordering::SeqCst) || reader_cancel.load(Ordering::SeqCst) {
                    break;
                }
                match reader_bridge.read() {
                    Ok(data) if data.is_empty() => {
                        let _ = writer.shutdown(Shutdown::Write);
                        break;
                    }
                    Ok(data) => {
                        if writer.write_all(&data).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let mut buf = [0u8; 64 * 1024];
        let mut outcome: Result<(), String> = Ok(());
        loop {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if bridge.write(buf[..n].to_vec()).is_err() {
                        if !cancel.load(Ordering::SeqCst) {
                            outcome = Err("proxy-to-flow write failed".to_string());
                        }
                        break;
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => {
                    if !cancel.load(Ordering::SeqCst) {
                        outcome = Err(format!("SOCKS upstream read: {e}"));
                    }
                    break;
                }
            }
        }
        stop.store(true, Ordering::SeqCst);
        bridge.close();
        let _ = reader.join();
        if cancel.load(Ordering::SeqCst) {
            Ok(())
        } else {
            outcome
        }
    }

    struct UdpBridge {
        flow: SendFlow<NEAppProxyUDPFlow>,
    }

    impl UdpBridge {
        fn open(&self) -> Result<(), String> {
            let (tx, rx) = mpsc::channel();
            let block = RcBlock::new(move |err: *mut NSError| {
                let res = match unsafe { flow_error(err) } {
                    None => Ok(()),
                    Some(e) => Err(format!("UDP flow.open failed: {e}")),
                };
                let _ = tx.send(res);
            });
            unsafe {
                self.flow
                    .0
                    .openWithLocalEndpoint_completionHandler(None, &block);
            }
            rx.recv_timeout(Duration::from_secs(10))
                .map_err(|_| "UDP flow.open timed out".to_string())?
        }

        fn read_batch(&self) -> Result<Vec<(Vec<u8>, String, u16)>, String> {
            let (tx, rx) = mpsc::channel();
            let block = RcBlock::new(
                move |datagrams: *mut NSArray<NSData>,
                      endpoints: *mut NSArray<NWEndpoint>,
                      err: *mut NSError| {
                    let res = (|| -> Result<Vec<(Vec<u8>, String, u16)>, String> {
                        if let Some(e) = unsafe { flow_error(err) } {
                            return Err(format!("UDP flow read error: {e}"));
                        }
                        if datagrams.is_null() || endpoints.is_null() {
                            return Ok(Vec::new());
                        }
                        let datas: &NSArray<NSData> = unsafe { &*datagrams };
                        let eps: &NSArray<NWEndpoint> = unsafe { &*endpoints };
                        let count = datas.count();
                        if count != eps.count() {
                            return Err("UDP flow read returned mismatched arrays".to_string());
                        }
                        if count > MAX_UDP_DATAGRAMS_PER_BATCH {
                            return Err(format!(
                                "UDP flow read batch {count} exceeds limit {MAX_UDP_DATAGRAMS_PER_BATCH}"
                            ));
                        }
                        let mut out = Vec::with_capacity(count);
                        for i in 0..count {
                            let data = datas.objectAtIndex(i);
                            let endpoint = eps.objectAtIndex(i);
                            let Some(host_ep) = endpoint.downcast_ref::<NWHostEndpoint>() else {
                                // Unframeable (e.g. Bonjour) endpoint: drop that
                                // datagram and keep the association alive.
                                continue;
                            };
                            let host_ns = unsafe { host_ep.hostname() };
                            let port_ns = unsafe { host_ep.port() };
                            let host = nsstring_to_string(&host_ns);
                            let Ok(port) = nsstring_to_string(&port_ns).parse::<u16>() else {
                                continue;
                            };
                            if host.is_empty() || port == 0 {
                                continue;
                            }
                            let payload: Vec<u8> = data.iter().collect();
                            if payload.len() > MAX_UDP_DATAGRAM_SIZE {
                                return Err(format!(
                                    "UDP flow datagram of {} bytes exceeds limit",
                                    payload.len()
                                ));
                            }
                            out.push((payload, host, port));
                        }
                        Ok(out)
                    })();
                    let _ = tx.send(res);
                },
            );
            unsafe {
                self.flow.0.readDatagramsWithCompletionHandler(&block);
            }
            rx.recv()
                .map_err(|_| "UDP read callback channel closed".to_string())?
        }

        fn write_batch(&self, items: &[(Vec<u8>, String, u16)]) -> Result<(), String> {
            if items.is_empty() {
                return Ok(());
            }
            if items.len() > MAX_UDP_DATAGRAMS_PER_BATCH {
                return Err(format!(
                    "UDP write batch of {} exceeds limit {MAX_UDP_DATAGRAMS_PER_BATCH}",
                    items.len()
                ));
            }
            let mut datas: Vec<Retained<NSData>> = Vec::with_capacity(items.len());
            let mut eps: Vec<Retained<NWEndpoint>> = Vec::with_capacity(items.len());
            for (payload, host, port) in items {
                if payload.len() > MAX_UDP_DATAGRAM_SIZE {
                    return Err("UDP payload exceeds datagram limit".to_string());
                }
                datas.push(NSData::from_vec(payload.clone()));
                let host_ns = NSString::from_str(host);
                let port_ns = NSString::from_str(&port.to_string());
                let ep = unsafe { NWHostEndpoint::endpointWithHostname_port(&host_ns, &port_ns) };
                eps.push(unsafe { Retained::cast_unchecked(ep) });
            }
            let datagrams: Retained<NSArray<NSData>> = NSArray::from_retained_slice(&datas);
            let endpoints: Retained<NSArray<NWEndpoint>> = NSArray::from_retained_slice(&eps);
            let (tx, rx) = mpsc::channel();
            let block = RcBlock::new(move |err: *mut NSError| {
                let res = match unsafe { flow_error(err) } {
                    None => Ok(()),
                    Some(e) => Err(format!("UDP flow write error: {e}")),
                };
                let _ = tx.send(res);
            });
            unsafe {
                self.flow
                    .0
                    .writeDatagrams_sentByEndpoints_completionHandler(
                        &datagrams, &endpoints, &block,
                    );
            }
            rx.recv()
                .map_err(|_| "UDP write callback channel closed".to_string())?
        }

        fn close(&self) {
            unsafe {
                self.flow.0.closeReadWithError(None);
                self.flow.0.closeWriteWithError(None);
            }
        }
    }

    impl Drop for UdpBridge {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn run_udp_relay(
        flow: Retained<NEAppProxyUDPFlow>,
        cfg: ExtensionConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let bridge = Arc::new(UdpBridge {
            flow: SendFlow(flow),
        });
        let stop = Arc::new(AtomicBool::new(false));
        if cancel.load(Ordering::SeqCst) {
            bridge.close();
            return Ok(());
        }
        bridge.open()?;
        if cancel.load(Ordering::SeqCst) {
            bridge.close();
            return Ok(());
        }
        let assoc = Arc::new(SocksUdpAssociation::connect(
            &cfg.socks_host,
            cfg.socks_port,
        )?);
        let last_activity = Arc::new(AtomicU64::new(now_secs()));
        let up_bridge = bridge.clone();
        let up_assoc = assoc.clone();
        let up_stop = stop.clone();
        let up_cancel = cancel.clone();
        let up_last = last_activity.clone();
        let upstream = std::thread::spawn(move || -> Result<(), String> {
            let outcome = (|| -> Result<(), String> {
                loop {
                    if up_stop.load(Ordering::SeqCst) || up_cancel.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                    if up_assoc.control_closed() {
                        return Err("SOCKS5 UDP control connection closed".to_string());
                    }
                    let now = now_secs();
                    let last = up_last.load(Ordering::SeqCst);
                    if now.saturating_sub(last) >= UDP_IDLE_TIMEOUT.as_secs() {
                        return Err("SOCKS5 UDP association idle timeout".to_string());
                    }
                    if let Some(d) = up_assoc.recv_datagram_timeout(Duration::from_millis(200))? {
                        up_last.store(now, Ordering::SeqCst);
                        up_bridge.write_batch(&[(d.payload, d.host, d.port)])?;
                    }
                }
            })();
            if outcome.is_err() {
                up_stop.store(true, Ordering::SeqCst);
                up_bridge.close();
            }
            outcome
        });

        let outcome = (|| -> Result<(), String> {
            loop {
                if cancel.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let batch = bridge.read_batch()?;
                if batch.is_empty() {
                    // Empty batch: app side is done with this flow.
                    return Ok(());
                }
                last_activity.store(now_secs(), Ordering::SeqCst);
                for (payload, host, port) in batch {
                    if cancel.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                    assoc.send_datagram(&host, port, &payload)?;
                }
            }
        })();
        stop.store(true, Ordering::SeqCst);
        bridge.close();
        let upstream_result = upstream.join();
        if cancel.load(Ordering::SeqCst) {
            return Ok(());
        }
        outcome?;
        match upstream_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("UDP relay upstream thread panicked".to_string()),
        }
    }

    define_class!(
        #[unsafe(super(NETransparentProxyProvider))]
        #[name = "SingctlTransparentProxyProvider"]
        #[ivars = ()]
        struct TransparentProxyProvider;

        impl TransparentProxyProvider {
            #[unsafe(method(startProxyWithOptions:completionHandler:))]
            fn start_proxy(
                &self,
                options: Option<&NSDictionary<NSString, AnyObject>>,
                completion_handler: &DynBlock<dyn Fn(*mut NSError)>,
            ) {
                let mut cfg = current_config();
                let mut config_path = state().lock().unwrap().config_path.clone();
                let mut result = apply_dict(options, &mut cfg, &mut config_path);
                if result.is_ok() {
                    let proto_cfg = unsafe {
                        self.protocolConfiguration()
                            .downcast::<NETunnelProviderProtocol>()
                            .ok()
                            .and_then(|p| p.providerConfiguration())
                    };
                    if let Some(dict) = proto_cfg.as_ref()
                        && let Err(e) = apply_dict(Some(dict), &mut cfg, &mut config_path)
                    {
                        result = Err(e);
                    }
                }
                if result.is_ok() {
                    let mut st = state().lock().unwrap();
                    if let Err(e) = apply_loaded_config(&mut st, cfg, config_path) {
                        st.runtime.lock().unwrap().last_error = Some(e.clone());
                        result = Err(e);
                    }
                }
                if let Err(e) = result {
                    if let Ok(st) = state().lock() {
                        st.runtime.lock().unwrap().active = false;
                    }
                    let err = make_error(&e);
                    let ptr: *mut NSError = Retained::as_ptr(&err) as *mut NSError;
                    completion_handler.call((ptr,));
                    return;
                }
                flow_tracker().lock().unwrap().begin_accepting();
                let settings = unsafe {
                    NETransparentProxyNetworkSettings::initWithTunnelRemoteAddress(
                        NETransparentProxyNetworkSettings::alloc(),
                        &NSString::from_str("127.0.0.1"),
                    )
                };
                let rule_tcp = unsafe {
                    NENetworkRule::initWithRemoteNetwork_remotePrefix_localNetwork_localPrefix_protocol_direction(
                        NENetworkRule::alloc(),
                        None,
                        0,
                        None,
                        0,
                        NENetworkRuleProtocol::TCP,
                        NETrafficDirection::Outbound,
                    )
                };
                let rule_udp = unsafe {
                    NENetworkRule::initWithRemoteNetwork_remotePrefix_localNetwork_localPrefix_protocol_direction(
                        NENetworkRule::alloc(),
                        None,
                        0,
                        None,
                        0,
                        NENetworkRuleProtocol::UDP,
                        NETrafficDirection::Outbound,
                    )
                };
                let rules = NSArray::from_retained_slice(&[rule_tcp, rule_udp]);
                unsafe {
                    settings.setIncludedNetworkRules(Some(&rules));
                    self.setTunnelNetworkSettings_completionHandler(
                        Some(&settings),
                        Some(completion_handler),
                    );
                }
            }

            #[unsafe(method(stopProxyWithReason:completionHandler:))]
            fn stop_proxy(
                &self,
                _reason: NEProviderStopReason,
                completion_handler: &DynBlock<dyn Fn()>,
            ) {
                if let Ok(st) = state().lock() {
                    st.runtime.lock().unwrap().active = false;
                }
                let cancelled = shutdown_flows();
                if cancelled > 0 {
                    record_error("provider stopped; active flows were cancelled");
                }
                completion_handler.call(());
            }

            #[unsafe(method(handleNewFlow:))]
            fn handle_new_flow(&self, flow: &NEAppProxyFlow) -> Bool {
                let signing_ns = unsafe { flow.metaData().sourceAppSigningIdentifier() };
                let signing = nsstring_to_string(&signing_ns);
                let capture = {
                    let st = state().lock().unwrap();
                    let mut rt = st.runtime.lock().unwrap();
                    rt.observe_flow(&signing)
                };
                if !capture {
                    return Bool::NO;
                }
                let cfg = current_config();
                let (id, cancel) = match flow_tracker().lock().unwrap().acquire() {
                    Ok(v) => v,
                    Err(e) => {
                        // Fail closed: capture target flow and close it instead
                        // of leaking it direct when bounded capacity is full or
                        // provider is shutting down.
                        record_error(&e);
                        unsafe {
                            flow.closeReadWithError(None);
                            flow.closeWriteWithError(None);
                        }
                        return Bool::YES;
                    }
                };
                if let Some(tcp) = flow.downcast_ref::<NEAppProxyTCPFlow>() {
                    let Some((host, port)) = remote_host_port(flow) else {
                        flow_tracker().lock().unwrap().release(id);
                        unsafe {
                            flow.closeReadWithError(None);
                            flow.closeWriteWithError(None);
                        }
                        return Bool::YES;
                    };
                    let owned: Retained<NEAppProxyTCPFlow> = tcp.retain();
                    register_handle(
                        id,
                        CancelHandle::Tcp(SendFlow(Retained::clone(&owned))),
                    );
                    let owned = SendFlow(owned);
                    let spawn = std::thread::Builder::new()
                        .name("singctl-netext-tcp".to_string())
                        .spawn(move || {
                            let result = run_tcp_relay(owned.into_inner(), host, port, cfg, cancel);
                            if let Err(e) = &result {
                                record_error(e);
                            }
                            finish_flow(id);
                        });
                    if spawn.is_err() {
                        let handle = active_handles().lock().unwrap().remove(&id);
                        if let Some(h) = handle {
                            h.close();
                        }
                        unsafe {
                            flow.closeReadWithError(None);
                            flow.closeWriteWithError(None);
                        }
                        flow_tracker().lock().unwrap().release(id);
                        record_error("failed to spawn TCP relay thread");
                    }
                    Bool::YES
                } else if let Some(udp) = flow.downcast_ref::<NEAppProxyUDPFlow>() {
                    let owned: Retained<NEAppProxyUDPFlow> = udp.retain();
                    register_handle(
                        id,
                        CancelHandle::Udp(SendFlow(Retained::clone(&owned))),
                    );
                    let owned = SendFlow(owned);
                    let spawn = std::thread::Builder::new()
                        .name("singctl-netext-udp".to_string())
                        .spawn(move || {
                            let result = run_udp_relay(owned.into_inner(), cfg, cancel);
                            if let Err(e) = &result {
                                record_error(e);
                            }
                            finish_flow(id);
                        });
                    if spawn.is_err() {
                        let handle = active_handles().lock().unwrap().remove(&id);
                        if let Some(h) = handle {
                            h.close();
                        }
                        unsafe {
                            flow.closeReadWithError(None);
                            flow.closeWriteWithError(None);
                        }
                        flow_tracker().lock().unwrap().release(id);
                        record_error("failed to spawn UDP relay thread");
                    }
                    Bool::YES
                } else {
                    flow_tracker().lock().unwrap().release(id);
                    unsafe {
                        flow.closeReadWithError(None);
                        flow.closeWriteWithError(None);
                    }
                    Bool::YES
                }
            }

            #[unsafe(method(handleAppMessage:completionHandler:))]
            fn handle_app_message(
                &self,
                message_data: &NSData,
                completion_handler: Option<&DynBlock<dyn Fn(*mut NSData)>>,
            ) {
                let bytes: Vec<u8> = message_data.iter().collect();
                let runtime = state().lock().unwrap().runtime.clone();
                let response = handle_provider_ipc(&bytes, &runtime, Some(&provider_reload));
                if let Some(cb) = completion_handler {
                    let data = NSData::from_vec(response);
                    let ptr: *mut NSData = Retained::as_ptr(&data) as *mut NSData;
                    cb.call((ptr,));
                }
            }
        }
    );

    fn apply_dict(
        options: Option<&NSDictionary<NSString, AnyObject>>,
        cfg: &mut ExtensionConfig,
        config_path: &mut Option<PathBuf>,
    ) -> Result<(), String> {
        if let Some(dict) = options {
            dictionary_config(dict, cfg, config_path)?;
        }
        Ok(())
    }

    fn remote_host_port(flow: &NEAppProxyFlow) -> Option<(String, u16)> {
        let host = unsafe { flow.remoteHostname() }.map(|s| nsstring_to_string(&s));
        let endpoint = flow.downcast_ref::<NEAppProxyTCPFlow>().and_then(|tcp| {
            let ep = unsafe { tcp.remoteEndpoint() };
            ep.downcast::<NWHostEndpoint>().ok()
        });
        let (ep_host, ep_port) = match endpoint {
            Some(ep) => {
                let h_ns = unsafe { ep.hostname() };
                let p_ns = unsafe { ep.port() };
                let h = nsstring_to_string(&h_ns);
                let p = nsstring_to_string(&p_ns).parse::<u16>().ok()?;
                (Some(h), Some(p))
            }
            None => (None, None),
        };
        let host = host.or(ep_host)?;
        let port = ep_port?;
        Some((host, port))
    }

    unsafe extern "C" {
        fn dispatch_main();
    }

    pub fn run_system_extension() -> Result<(), String> {
        // Force class registration before NetworkExtension looks it up from
        // NEProviderClasses in Info.plist.
        let _ = TransparentProxyProvider::class();
        let _ = state();
        let _ = flow_tracker();
        let _ = active_handles();
        objc2::rc::autoreleasepool(|_pool| unsafe {
            NEProvider::startSystemExtensionMode();
        });
        unsafe { dispatch_main() };
        Ok(())
    }
}
