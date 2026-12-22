use std::future::Future;
use std::io;
use std::pin::Pin;

use tokio::io::{AsyncRead, AsyncWrite};

pub type PacketFromFuture<'a> =
    Pin<Box<dyn Future<Output = io::Result<(String, u16, Vec<u8>)>> + Send + 'a>>;

/// Any bidirectional byte stream returned by the engine.
///
/// This is the public stream contract shared with the local SOCKS/HTTP
/// frontends: callers can read and write it like a `TcpStream`.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> Stream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// A connected UDP relay to a fixed destination through the selected proxy.
///
/// `send` sends one payload datagram; `recv` returns one payload datagram.
pub trait Datagram: Send + Unpin {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>>;

    fn close<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// A packet-oriented datagram transport with explicit destinations.
///
/// Useful for SOCKS5 UDP ASSOCIATE and TUN forwarding where one relay session
/// serves many destinations.
pub trait PacketSession: Send + Unpin {
    fn send_to<'a>(
        &'a mut self,
        host: &'a str,
        port: u16,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

    fn recv_from<'a>(&'a mut self) -> PacketFromFuture<'a>;
}

/// Adapter turning a `PacketSession` bound to one destination into a
/// `Datagram`.
pub struct FixedDatagram<S> {
    inner: S,
    host: String,
    port: u16,
}

impl<S: PacketSession> FixedDatagram<S> {
    pub fn new(inner: S, host: impl Into<String>, port: u16) -> Self {
        Self {
            inner,
            host: host.into(),
            port,
        }
    }
}

impl<S: PacketSession> Datagram for FixedDatagram<S> {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move { self.inner.send_to(&self.host, self.port, data).await })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                let (h, p, data) = self.inner.recv_from().await?;
                if h == self.host && p == self.port {
                    return Ok(data);
                }
            }
        })
    }
}
