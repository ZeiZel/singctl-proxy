use std::future::Future;
use std::io;
use std::pin::Pin;

use tokio::io::{AsyncRead, AsyncWrite};

/// Common stream bound required by the shared engine contract:
/// AsyncRead + AsyncWrite + Unpin + Send.
pub trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TunnelStream for T {}

pub type BoxStream = Box<dyn TunnelStream>;
pub type ConnectFuture = Pin<Box<dyn Future<Output = io::Result<BoxStream>> + Send>>;

/// Injectable tunnel dialer. Production implementations call
/// `singctl_engine::connect(link, host, port)`; tests substitute loopback
/// mocks. A failed/absent connector must never fall back to direct egress.
pub trait Connector: Send + Sync {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture;
}

/// Whether a real protocol engine is linked into this build.
///
/// This QA checkpoint manifest intentionally has no path dependency on the
/// unfinished `engine` directory. The wired adapter is preserved in
/// `rust/compat/engine_bridge_wired.rs` with reintegration instructions in
/// `rust/compat/engine-reintegration.toml`; until that supplemental manifest
/// and adapter are applied, this returns false and every tunnel dial and proxy
/// mode fails closed.
pub fn engine_available() -> bool {
    false
}

pub const ENGINE_UNAVAILABLE_MESSAGE: &str = "protocol engine unavailable: this QA checkpoint build does not link singctl-engine; proxy/VPN modes and tunnel connections are disabled (fail closed, no direct fallback and no protection claimed)";

#[derive(Debug, Default)]
pub struct SystemConnector;

impl Connector for SystemConnector {
    fn connect(&self, _link: String, _host: String, _port: u16) -> ConnectFuture {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                ENGINE_UNAVAILABLE_MESSAGE,
            ))
        })
    }
}
