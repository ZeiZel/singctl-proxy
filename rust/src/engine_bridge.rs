use std::future::Future;
use std::io;
use std::pin::Pin;
#[cfg(not(feature = "engine"))]
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::{AsyncRead, AsyncWrite};

/// Common stream bound required by the shared engine contract:
/// AsyncRead + AsyncWrite + Unpin + Send.
pub trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TunnelStream for T {}

pub type BoxStream = Box<dyn TunnelStream>;
pub type ConnectFuture = Pin<Box<dyn Future<Output = io::Result<BoxStream>> + Send>>;

/// Connected datagram relay to one fixed destination through the tunnel.
pub trait UdpRelay: Send + Unpin {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>>;
}

pub type UdpConnectFuture = Pin<Box<dyn Future<Output = io::Result<Box<dyn UdpRelay>>> + Send>>;

/// Injectable tunnel dialer. Production implementations call
/// `singctl_engine::connect` / `singctl_engine::connect_udp`; tests substitute
/// loopback mocks. A failed/absent connector must never fall back to direct
/// egress.
pub trait Connector: Send + Sync {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture;

    fn connect_udp(&self, link: String, host: String, port: u16) -> UdpConnectFuture {
        let _ = (link, host, port);
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "connector does not support UDP relay through the tunnel",
            ))
        })
    }
}

pub const ENGINE_UNAVAILABLE_MESSAGE: &str = "protocol engine unavailable: this build does not link singctl-engine; proxy/VPN modes and tunnel connections are disabled (fail closed, no direct fallback and no protection claimed)";

/// Whether the real protocol engine is linked into this build.
pub fn engine_available() -> bool {
    cfg!(feature = "engine")
}

#[derive(Debug, Default)]
pub struct SystemConnector;

impl Connector for SystemConnector {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture {
        Box::pin(async move { system_connect(&link, &host, port).await })
    }

    fn connect_udp(&self, link: String, host: String, port: u16) -> UdpConnectFuture {
        Box::pin(async move { system_connect_udp(&link, &host, port).await })
    }
}

#[cfg(feature = "engine")]
struct EngineStream(Box<dyn singctl_engine::Stream>);

#[cfg(feature = "engine")]
impl AsyncRead for EngineStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

#[cfg(feature = "engine")]
impl AsyncWrite for EngineStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[cfg(feature = "engine")]
struct EngineDatagram(Box<dyn singctl_engine::Datagram>);

#[cfg(feature = "engine")]
impl UdpRelay for EngineDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        self.0.send(data)
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        self.0.recv()
    }
}

#[cfg(feature = "engine")]
async fn system_connect(link: &str, host: &str, port: u16) -> io::Result<BoxStream> {
    let stream = singctl_engine::connect(link, host, port).await?;
    Ok(Box::new(EngineStream(stream)))
}

#[cfg(not(feature = "engine"))]
async fn system_connect(_link: &str, _host: &str, _port: u16) -> io::Result<BoxStream> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        ENGINE_UNAVAILABLE_MESSAGE,
    ))
}

#[cfg(feature = "engine")]
async fn system_connect_udp(link: &str, host: &str, port: u16) -> io::Result<Box<dyn UdpRelay>> {
    let datagram = singctl_engine::connect_udp(link, host, port).await?;
    Ok(Box::new(EngineDatagram(datagram)))
}

#[cfg(not(feature = "engine"))]
async fn system_connect_udp(_link: &str, _host: &str, _port: u16) -> io::Result<Box<dyn UdpRelay>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        ENGINE_UNAVAILABLE_MESSAGE,
    ))
}

#[cfg(not(feature = "engine"))]
static FALLBACK_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Process-local network generation used to reject stale probes/pools after a
/// wake/interface change. Delegates to `singctl_engine::network` when linked.
pub fn network_generation() -> u64 {
    #[cfg(feature = "engine")]
    {
        singctl_engine::network::network_generation()
    }
    #[cfg(not(feature = "engine"))]
    {
        FALLBACK_GENERATION.load(Ordering::Acquire)
    }
}

/// Notify the engine (and subscribers) that the network changed/woke.
pub fn notify_network_reset(reason: &str) -> u64 {
    #[cfg(feature = "engine")]
    {
        use singctl_engine::network::NetworkEvent;
        let event = match reason {
            "wake" => NetworkEvent::Wake,
            "profile" => NetworkEvent::ProfileChanged,
            other if other.starts_with("interface") => {
                NetworkEvent::InterfaceChanged(other.to_string())
            }
            other => NetworkEvent::Other(other.to_string()),
        };
        singctl_engine::network::notify_network_change(event)
    }
    #[cfg(not(feature = "engine"))]
    {
        let _ = reason;
        FALLBACK_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
    }
}

/// Subscribe to reset-triggering engine network events (when linked). The
/// returned receiver yields human-readable reason labels for logging/tests.
pub fn subscribe_network_resets() -> Option<tokio::sync::mpsc::UnboundedReceiver<String>> {
    #[cfg(feature = "engine")]
    {
        let mut rx = singctl_engine::network::subscribe_network_changes();
        let (tx, out) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(event) = rx.recv().await {
                let label = format!("{event:?}");
                if tx.send(label).is_err() {
                    break;
                }
            }
        });
        Some(out)
    }
    #[cfg(not(feature = "engine"))]
    {
        None
    }
}
