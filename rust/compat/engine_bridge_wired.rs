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
pub fn engine_available() -> bool {
    cfg!(feature = "engine")
}

pub trait Connector: Send + Sync {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture;
}

#[derive(Debug, Default)]
pub struct SystemConnector;

impl Connector for SystemConnector {
    fn connect(&self, link: String, host: String, port: u16) -> ConnectFuture {
        Box::pin(async move { system_connect(&link, &host, port).await })
    }
}

#[cfg(feature = "engine")]
async fn system_connect(link: &str, host: &str, port: u16) -> io::Result<BoxStream> {
    let stream = singctl_engine::connect(link, host, port).await?;
    // Adapter: the sibling engine returns `Box<dyn singctl_engine::Stream>`.
    // Wrap it in a local newtype so our proxy only depends on tokio traits.
    struct EngineStream(Box<dyn singctl_engine::Stream>);

    impl AsyncRead for EngineStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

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

    Ok(Box::new(EngineStream(stream)))
}

#[cfg(not(feature = "engine"))]
async fn system_connect(_link: &str, _host: &str, _port: u16) -> io::Result<BoxStream> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "protocol engine (singctl-engine) is not linked in this build; refusing to connect (no direct fallback)",
    ))
}
