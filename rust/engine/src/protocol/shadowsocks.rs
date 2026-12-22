use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;

use shadowsocks::config::{ServerAddr, ServerConfig, ServerType};
use shadowsocks::context::{Context, SharedContext};
use shadowsocks::crypto::CipherKind;
use shadowsocks::net::ConnectOpts;
use shadowsocks::relay::socks5::Address;
use shadowsocks::{ProxyClientStream, ProxySocket};
use tokio::io::AsyncWriteExt;

use crate::network;
use crate::parse::{Params, Profile, ShadowsocksParams};
use crate::stream::{Datagram, Stream};
use crate::transport::connect_tcp_transport;

fn make_address(host: &str, port: u16) -> Address {
    match host.parse::<IpAddr>() {
        Ok(ip) => Address::SocketAddress(std::net::SocketAddr::new(ip, port)),
        Err(_) => Address::DomainNameAddress(host.to_string(), port),
    }
}

fn build_config(params: &ShadowsocksParams) -> io::Result<(ServerConfig, CipherKind)> {
    if !params.plugin.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "shadowsocks: SIP003 plugin {:?} is not supported by the native engine; use a plain Shadowsocks key",
                params.plugin
            ),
        ));
    }
    let method: CipherKind = params.method.parse().map_err(|e| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("shadowsocks: unsupported cipher {}: {}", params.method, e),
        )
    })?;
    let addr = match params.host.parse::<IpAddr>() {
        Ok(ip) => ServerAddr::SocketAddr(std::net::SocketAddr::new(ip, params.port)),
        Err(_) => ServerAddr::DomainName(params.host.clone(), params.port),
    };
    let cfg = ServerConfig::new(addr, params.password.clone(), method).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("shadowsocks: invalid configuration: {e}"),
        )
    })?;
    Ok((cfg, method))
}

pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    let Params::Shadowsocks(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shadowsocks: profile is not Shadowsocks",
        ));
    };
    let generation = network::network_generation();
    let (cfg, _method) = build_config(params)?;
    let tcp = connect_tcp_transport(&params.host, params.port, None, None).await?;
    let context: SharedContext = Context::new_shared(ServerType::Local);
    let address = make_address(host, port);
    let mut stream = ProxyClientStream::from_stream(context, tcp, &cfg, address);
    // Empty write flushes the first encrypted packet containing the target
    // address header even before application bytes arrive.
    let _ = stream.write(&[]).await?;
    stream.flush().await?;
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    Ok(Box::new(stream))
}

struct SsDatagram {
    sock: ProxySocket<shadowsocks::net::UdpSocket>,
    dest: Address,
    generation: u64,
}

impl Datagram for SsDatagram {
    fn send<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if network::network_generation() != self.generation {
                return Err(network::stale_connection_error());
            }
            self.sock
                .send(&self.dest, data)
                .await
                .map_err(io::Error::from)?;
            Ok(())
        })
    }

    fn recv<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            if network::network_generation() != self.generation {
                return Err(network::stale_connection_error());
            }
            let mut buf = vec![0u8; 65536];
            // recv returns the payload length, packed length, and source addr;
            // the unpacked payload starts at buffer start.
            let (n, _addr, _packet_len) =
                self.sock.recv(&mut buf).await.map_err(io::Error::from)?;
            buf.truncate(n);
            Ok(buf)
        })
    }
}

pub async fn connect_udp(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    let Params::Shadowsocks(params) = &profile.params else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shadowsocks: profile is not Shadowsocks",
        ));
    };
    let generation = network::network_generation();
    let (cfg, _method) = build_config(params)?;
    let context: SharedContext = Context::new_shared(ServerType::Local);
    let opts = ConnectOpts::default();
    let sock = ProxySocket::connect_with_opts(context, &cfg, &opts)
        .await
        .map_err(io::Error::from)?;
    Ok(Box::new(SsDatagram {
        sock,
        dest: make_address(host, port),
        generation,
    }))
}
