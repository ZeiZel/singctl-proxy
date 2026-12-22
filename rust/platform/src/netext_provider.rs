//! Optional native Rust macOS Network Extension provider target
//! (`singctl-netext`, packaged inside
//! `Singctl.app/Contents/Library/SystemExtensions/com.singctl.proxy.netext.systemextension`).
//!
//! All policy, framing, IPC and config validation live in `netext_core` and are
//! unit-tested on any host. The Objective-C/NetworkExtension adapter below is
//! compile-only on macOS: this project does not sign, install, activate or run
//! the extension in tests. No per-app traffic coverage is claimed without an
//! approved signed bundle on a test Mac/VM.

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
    use crate::netext_core::{socks5, validate_bundle_id};
    use block2::{DynBlock, RcBlock};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{AnyThread, ClassType, Message, define_class};
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSError, NSNumber, NSString};
    use objc2_network_extension::{
        NEAppProxyFlow, NEAppProxyTCPFlow, NEAppProxyUDPFlow, NENetworkRule, NENetworkRuleProtocol,
        NEProvider, NEProviderStopReason, NETrafficDirection, NETransparentProxyNetworkSettings,
        NETransparentProxyProvider, NETunnelProviderProtocol, NWHostEndpoint,
    };
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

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

    fn default_config_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| default_app_group_config_path(Path::new(&h)))
    }

    fn nsstring_to_string(value: &NSString) -> String {
        unsafe { objc2::rc::autoreleasepool(|pool| value.to_str(pool).to_string()) }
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
        let rt = ProviderRuntime::new(cfg.clone())?;
        let _ = rt;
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

    fn relay_tcp(flow: Retained<NEAppProxyTCPFlow>, host: String, port: u16, cfg: ExtensionConfig) {
        let bridge = Arc::new(TcpBridge {
            flow: SendFlow(flow),
        });
        let target = format!("{}:{}", cfg.socks_host, cfg.socks_port);
        let worker = {
            let bridge = bridge.clone();
            move || {
                if let Err(e) = bridge.open() {
                    let _ = e;
                    bridge.close();
                    return;
                }
                let mut stream = match TcpStream::connect(&target) {
                    Ok(s) => s,
                    Err(_) => {
                        bridge.close();
                        return;
                    }
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                let handshake = (|| -> Result<(), String> {
                    stream
                        .write_all(&socks5::GREETING)
                        .map_err(|e| e.to_string())?;
                    let mut choice = [0u8; 2];
                    stream.read_exact(&mut choice).map_err(|e| e.to_string())?;
                    if !socks5::parse_method_choice(&choice) {
                        return Err("socks method rejected".into());
                    }
                    let req = socks5::connect_request(&host, port)
                        .ok_or_else(|| "hostname too long".to_string())?;
                    stream.write_all(&req).map_err(|e| e.to_string())?;
                    let mut head = [0u8; 4];
                    stream.read_exact(&mut head).map_err(|e| e.to_string())?;
                    match socks5::connect_reply_extra_length(&head) {
                        socks5::ConnectReplyNext::Failed => Err("socks connect failed".into()),
                        socks5::ConnectReplyNext::Fixed(n) => {
                            let mut rest = vec![0u8; n];
                            stream.read_exact(&mut rest).map_err(|e| e.to_string())?;
                            Ok(())
                        }
                        socks5::ConnectReplyNext::DomainLengthByte => {
                            let mut len = [0u8; 1];
                            stream.read_exact(&mut len).map_err(|e| e.to_string())?;
                            let mut rest = vec![0u8; len[0] as usize + 2];
                            stream.read_exact(&mut rest).map_err(|e| e.to_string())?;
                            Ok(())
                        }
                    }
                })();
                if handshake.is_err() {
                    bridge.close();
                    return;
                }
                let _ = stream.set_read_timeout(None);
                let _ = stream.set_write_timeout(None);
                let mut writer = match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => {
                        bridge.close();
                        return;
                    }
                };
                let done = Arc::new(AtomicBool::new(false));
                let reader_bridge = bridge.clone();
                let reader_done = done.clone();
                let reader = std::thread::spawn(move || {
                    loop {
                        match reader_bridge.read() {
                            Ok(data) if data.is_empty() => {
                                let _ = writer.shutdown(std::net::Shutdown::Write);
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
                    reader_done.store(true, Ordering::SeqCst);
                    reader_bridge.close();
                });
                let mut buf = [0u8; 64 * 1024];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if bridge.write(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                bridge.close();
                let _ = reader.join();
            }
        };
        if std::thread::Builder::new()
            .name("singctl-netext-tcp".to_string())
            .spawn(worker)
            .is_err()
        {
            bridge.close();
        }
    }

    fn relay_udp_fail_closed(flow: Retained<NEAppProxyUDPFlow>) {
        // UDP Internet relay is not yet enabled in this native target. The
        // flow is still captured (never leaked direct): open then close with
        // an explicit failure outcome so UDP/QUIC fails closed instead of
        // bypassing the proxy. This is reported as an acceptance gap.
        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |err: *mut NSError| {
            let _ = tx.send(unsafe { flow_error(err) });
        });
        unsafe {
            flow.openWithLocalEndpoint_completionHandler(None, &block);
        }
        let opened = rx.recv_timeout(Duration::from_secs(5));
        if opened.is_ok() {
            unsafe {
                flow.closeReadWithError(None);
                flow.closeWriteWithError(None);
            }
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
                let Some(expected_port) = remote_host_port(flow) else {
                    // Captured target flow without a determinable endpoint:
                    // still capture and close rather than leaking it direct.
                    unsafe {
                        flow.closeReadWithError(None);
                        flow.closeWriteWithError(None);
                    }
                    return Bool::YES;
                };
                let _ = cfg;
                if let Some(tcp) = flow.downcast_ref::<NEAppProxyTCPFlow>() {
                    let flow: Retained<NEAppProxyTCPFlow> = tcp.retain();
                    relay_tcp(flow, expected_port.0, expected_port.1, cfg);
                    Bool::YES
                } else if let Some(udp) = flow.downcast_ref::<NEAppProxyUDPFlow>() {
                    let flow: Retained<NEAppProxyUDPFlow> = udp.retain();
                    relay_udp_fail_closed(flow);
                    Bool::YES
                } else {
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
        objc2::rc::autoreleasepool(|_pool| unsafe {
            NEProvider::startSystemExtensionMode();
        });
        // Touch helpers so dead-code stripping keeps the required symbols.
        let _ = state();
        unsafe { dispatch_main() };
        Ok(())
    }
}
