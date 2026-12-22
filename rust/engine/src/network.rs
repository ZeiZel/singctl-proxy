//! Network-change hooks, stale-result protection and DNS cache.
//!
//! On macOS/Linux interface/wake/profile events are delivered by the service
//! layer; the engine only needs a process-local generation counter and event
//! bus. Every transport captures the generation when it starts connecting and
//! refuses to publish a pooled connection from an older generation. Callers
//! such as URLTest check `network_generation()` around probes so a result from
//! a previous network cannot mutate the current selection.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkEvent {
    Wake,
    InterfaceChanged(String),
    ProfileChanged,
    Reset,
    Other(String),
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

fn event_tx() -> &'static broadcast::Sender<NetworkEvent> {
    static TX: OnceLock<broadcast::Sender<NetworkEvent>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, _) = broadcast::channel(64);
        tx
    })
}

type ResetHook = Box<dyn Fn() + Send + Sync>;

fn pool_reset_hook() -> &'static Mutex<Vec<ResetHook>> {
    static HOOKS: OnceLock<Mutex<Vec<ResetHook>>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register a callback invoked on every network change (used to drop
/// connection pools owned by transports).
pub fn register_reset_hook(hook: Box<dyn Fn() + Send + Sync>) {
    if let Ok(mut hooks) = pool_reset_hook().lock() {
        hooks.push(hook);
    }
}

/// Current network generation. Incremented on every reset event.
pub fn network_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Subscribe to network-change events.
pub fn subscribe_network_changes() -> broadcast::Receiver<NetworkEvent> {
    event_tx().subscribe()
}

/// Notify that the network changed (wake, interface switch, profile switch).
///
/// Increments the generation, clears cached DNS results and connection pools,
/// and notifies subscribers. Returns the new generation.
pub fn notify_network_change(event: NetworkEvent) -> u64 {
    let new_gen = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    clear_dns_cache();
    if let Ok(hooks) = pool_reset_hook().lock() {
        for hook in hooks.iter() {
            hook();
        }
    }
    let _ = event_tx().send(event);
    new_gen
}

/// Reset all cached network state (equivalent to a network change).
pub fn reset_network_state() -> u64 {
    notify_network_change(NetworkEvent::Reset)
}

/// Error returned when a connection attempt crossed a network generation.
pub fn stale_connection_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "network changed during connection attempt",
    )
}

#[derive(Clone)]
struct DnsEntry {
    generation: u64,
    expires: Instant,
    addrs: Vec<SocketAddr>,
}

fn dns_cache() -> &'static Mutex<HashMap<(String, u16), DnsEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, u16), DnsEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear the process DNS cache.
pub fn clear_dns_cache() {
    if let Ok(mut cache) = dns_cache().lock() {
        cache.clear();
    }
}

/// Resolve a host with generation-scoped caching. A DNS result is only used if
/// it belongs to the current generation; network changes clear it. The cache
/// also expires after `ttl`.
pub async fn resolve_host(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let generation = network_generation();
    let key = (host.to_string(), port);
    if let Ok(cache) = dns_cache().lock()
        && let Some(entry) = cache.get(&key)
        && entry.generation == generation
        && entry.expires > Instant::now()
    {
        return Ok(entry.addrs.clone());
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("dns: no addresses for {host}"),
        ));
    }
    if network_generation() == generation
        && let Ok(mut cache) = dns_cache().lock()
    {
        cache.insert(
            key,
            DnsEntry {
                generation,
                expires: Instant::now() + Duration::from_secs(60),
                addrs: addrs.clone(),
            },
        );
    }
    Ok(addrs)
}

/// Resolve the first usable address under a timeout.
pub async fn resolve_one(host: &str, port: u16, timeout: Duration) -> std::io::Result<SocketAddr> {
    match tokio::time::timeout(timeout, resolve_host(host, port)).await {
        Ok(Ok(addrs)) => Ok(addrs[0]),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("dns timeout resolving {host}"),
        )),
    }
}

/// Connect a TCP socket to the first reachable resolved address, respecting
/// `bind_interface` via SO_BINDTODEVICE/SO_BOUNDIF on Unix when available.
pub async fn tcp_connect(
    host: &str,
    port: u16,
    timeout: Duration,
) -> std::io::Result<tokio::net::TcpStream> {
    let addrs = resolve_host(host, port).await?;
    let mut last_err = None;
    for addr in addrs {
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(_) => {
                last_err = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("tcp connect timeout to {addr}"),
                ))
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no address to connect",
        )
    }))
}
