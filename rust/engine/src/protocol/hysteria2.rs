use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rsteria2::{Config as Hy2Config, HysteriaClient, UdpSession};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::network;
use crate::parse::{Hysteria2Params, Params, Profile};
use crate::stream::{Datagram, Stream};

fn build_config(params: &Hysteria2Params) -> io::Result<Hy2Config> {
    let server_addr = crate::parse::format_host_port(&params.host, params.port);
    let server_name = if params.tls.server_name.is_empty() {
        params.host.clone()
    } else {
        params.tls.server_name.clone()
    };
    let obfs_password = if params.obfs_type == "salamander" {
        params.obfs_password.clone()
    } else {
        String::new()
    };
    Ok(Hy2Config {
        server_addr,
        server_name,
        auth: params.password.clone(),
        insecure: params.tls.insecure,
        rx_bps: params.down_mbps.max(0) as u64 * 125_000,
        tx_bps: params.up_mbps.max(0) as u64 * 125_000,
        obfs_password,
        ..Default::default()
    })
}

struct Hy2Stream {
    _client: Arc<HysteriaClient>,
    stream: rsteria2::DuplexStream,
}

impl AsyncRead for Hy2Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Hy2Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub async fn connect_tcp(
    params: &Hysteria2Params,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let generation = network::network_generation();
    let cfg = build_config(params)?;
    let client = tokio::time::timeout(crate::transport::CONNECT_TIMEOUT, rsteria2::connect(&cfg))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hysteria2: connect timeout"))?
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, format!("hysteria2: {e}")))?;
    let address = crate::parse::format_host_port(host, port);
    let stream = client
        .tcp_connect(&address)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, format!("hysteria2: {e}")))?;
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    Ok(Box::new(Hy2Stream {
        _client: Arc::new(client),
        stream,
    }))
}

struct Hy2DatagramFull {
    _client: Arc<HysteriaClient>,
    session: UdpSession,
    addr: String,
    generation: u64,
}

impl Datagram for Hy2DatagramFull {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if network::network_generation() != self.generation {
                return Err(network::stale_connection_error());
            }
            self.session
                .send(data, &self.addr)
                .map_err(|e| io::Error::other(format!("hysteria2 udp: {e}")))
        })
    }
    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                let (data, addr) = self
                    .session
                    .recv()
                    .await
                    .map_err(|e| io::Error::other(format!("hysteria2 udp: {e}")))?;
                if addr == self.addr {
                    return Ok(data);
                }
            }
        })
    }
}

pub async fn connect_udp(
    params: &Hysteria2Params,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let generation = network::network_generation();
    let cfg = build_config(params)?;
    let client = tokio::time::timeout(crate::transport::CONNECT_TIMEOUT, rsteria2::connect(&cfg))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hysteria2: connect timeout"))?
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, format!("hysteria2: {e}")))?;
    let session = client.udp().map_err(|e| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("hysteria2: UDP relay not enabled: {e}"),
        )
    })?;
    let addr = crate::parse::format_host_port(host, port);
    Ok(Box::new(Hy2DatagramFull {
        _client: Arc::new(client),
        session,
        addr,
        generation,
    }))
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    match &profile.params {
        Params::Hysteria2(params) => connect_tcp(params, host, port).await,
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hysteria2: profile is not Hysteria2",
        )),
    }
}
