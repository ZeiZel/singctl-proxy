pub mod http;
pub mod pipe;
pub mod ws;
pub mod xhttp;

use std::io;
use std::time::Duration;

use crate::network;
use crate::parse::{RealityParams, Security, TlsParams, TransportParams, TransportType};
use crate::stream::Stream;
use crate::tls::{TlsOptions, connect_reality, connect_tls};

pub struct DialTls<'a> {
    pub security: Security,
    pub tls: &'a TlsParams,
    pub reality: &'a RealityParams,
}

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct GrpcDialer {
    pub host: String,
    pub port: u16,
    pub tls: Option<xhttp::XhttpTls>,
}

impl GrpcDialer {
    pub(crate) fn key(&self) -> String {
        format!(
            "{}:{}|{:?}",
            self.host,
            self.port,
            self.tls.as_ref().map(|t| (&t.security, &t.tls, &t.reality))
        )
    }

    pub(crate) async fn dial(&self) -> io::Result<Box<dyn Stream>> {
        let tcp = network::tcp_connect(&self.host, self.port, CONNECT_TIMEOUT).await?;
        let Some(tls) = &self.tls else {
            return Ok(Box::new(tcp));
        };
        if tls.security == Security::None {
            return Ok(Box::new(tcp));
        }
        let mut alpn = tls.tls.alpn.clone();
        if alpn.is_empty() {
            alpn = vec!["h2".to_string()];
        }
        let sni = if tls.tls.server_name.is_empty() {
            self.host.clone()
        } else {
            tls.tls.server_name.clone()
        };
        let inner: Box<dyn Stream> = Box::new(tcp);
        if tls.security == Security::Reality {
            let stream = connect_reality(
                inner,
                &sni,
                &tls.reality.public_key,
                &tls.reality.short_id,
                &tls.reality.client_version,
                tls.tls.insecure,
                alpn,
            )
            .await?;
            if let Some(proto) = stream.alpn_protocol()
                && proto != b"h2"
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "tls: server negotiated non-h2 ALPN for gRPC",
                ));
            }
            Ok(Box::new(stream))
        } else {
            let stream = connect_tls(
                inner,
                &TlsOptions {
                    server_name: sni,
                    alpn,
                    insecure: tls.tls.insecure,
                },
            )
            .await?;
            if let Some(proto) = stream.alpn_protocol()
                && proto != b"h2"
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "tls: server negotiated non-h2 ALPN for gRPC",
                ));
            }
            Ok(Box::new(stream))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TlsAlpnRequirement {
    Any,
    H2,
    Http11OrAny,
}

pub enum XHttpVersion {
    Http1,
    Http2,
}

/// Decide the HTTP version used by XHTTP exactly like singctl 1.17.0.
pub fn decide_xhttp_version(
    tls_enabled: bool,
    reality: bool,
    alpn: &[String],
) -> io::Result<XHttpVersion> {
    if !tls_enabled {
        return Ok(XHttpVersion::Http1);
    }
    if reality {
        return Ok(XHttpVersion::Http2);
    }
    if alpn.len() != 1 {
        return Ok(XHttpVersion::Http2);
    }
    match alpn[0].as_str() {
        "http/1.1" => Ok(XHttpVersion::Http1),
        "h3" => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "xhttp: HTTP/3 (alpn=h3) is not supported; drop h3 from the key's alpn",
        )),
        _ => Ok(XHttpVersion::Http2),
    }
}

/// Connect a TCP stream to the proxy server and apply TLS and stream transport.
///
/// `transport` type decides whether TLS ALPN needs `h2`; TLS is never
/// silently downgraded and an ALPN mismatch fails explicitly.
pub async fn connect_tcp_transport(
    host: &str,
    port: u16,
    dial_tls: Option<DialTls<'_>>,
    transport: Option<&TransportParams>,
) -> io::Result<Box<dyn Stream>> {
    if let Some(tp) = transport
        && tp.kind == TransportType::Xhttp
    {
        let tls_enabled = dial_tls
            .as_ref()
            .map(|d| d.security != Security::None)
            .unwrap_or(false);
        let reality = dial_tls
            .as_ref()
            .map(|d| d.security == Security::Reality)
            .unwrap_or(false);
        let alpn = dial_tls
            .as_ref()
            .map(|d| d.tls.alpn.clone())
            .unwrap_or_default();
        let version = decide_xhttp_version(tls_enabled, reality, &alpn)?;
        let owned = dial_tls.map(|d| xhttp::XhttpTls {
            security: d.security,
            tls: d.tls.clone(),
            reality: d.reality.clone(),
        });
        return xhttp::connect_xhttp(host, port, owned, tp, version).await;
    }
    if let Some(tp) = transport
        && tp.kind == TransportType::Grpc
    {
        let tls = dial_tls.map(|d| xhttp::XhttpTls {
            security: d.security,
            tls: d.tls.clone(),
            reality: d.reality.clone(),
        });
        let dialer = GrpcDialer {
            host: host.to_string(),
            port,
            tls,
        };
        return http::connect_grpc_pooled(&dialer, tp).await;
    }
    let generation = network::network_generation();
    let tcp = network::tcp_connect(host, port, CONNECT_TIMEOUT).await?;
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }

    let kind = transport.map(|t| t.kind).unwrap_or(TransportType::Tcp);
    let tls_enabled = dial_tls
        .as_ref()
        .map(|d| d.security != Security::None)
        .unwrap_or(false);

    let mut xhttp_version = None;
    if kind == TransportType::Xhttp {
        let reality = dial_tls
            .as_ref()
            .map(|d| d.security == Security::Reality)
            .unwrap_or(false);
        let alpn = dial_tls
            .as_ref()
            .map(|d| d.tls.alpn.clone())
            .unwrap_or_default();
        xhttp_version = Some(decide_xhttp_version(tls_enabled, reality, &alpn)?);
    }

    let mut need_h2 = false;
    let mut alpn_override: Option<Vec<String>> = None;
    match kind {
        TransportType::Grpc | TransportType::Http if tls_enabled => {
            need_h2 = true;
            let provided = dial_tls
                .as_ref()
                .map(|d| d.tls.alpn.clone())
                .unwrap_or_default();
            if provided.is_empty() {
                alpn_override = Some(vec!["h2".into()]);
            }
        }
        TransportType::Xhttp if tls_enabled => {
            let version = xhttp_version.as_ref().unwrap();
            if !matches!(version, XHttpVersion::Http2) {
                // HTTP/1.1 over TLS: offer http/1.1 if ALPN absent.
            } else {
                need_h2 = true;
            }
            let provided = dial_tls
                .as_ref()
                .map(|d| d.tls.alpn.clone())
                .unwrap_or_default();
            if provided.is_empty() {
                alpn_override = Some(vec![match version {
                    XHttpVersion::Http1 => "http/1.1".to_string(),
                    XHttpVersion::Http2 => "h2".to_string(),
                }]);
            }
        }
        _ => {}
    }

    let stream: Box<dyn Stream> = if let Some(mut dt) = dial_tls {
        if dt.security != Security::None {
            let alpn = alpn_override.unwrap_or_else(|| dt.tls.alpn.clone());
            // Keep the original owned data alive; TlsOptions accepts owned Vec.
            let sni = if dt.tls.server_name.is_empty() {
                host.to_string()
            } else {
                dt.tls.server_name.clone()
            };
            let inner: Box<dyn Stream> = Box::new(tcp);
            let _ = &mut dt;

            (if dt.security == Security::Reality {
                let stream = tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    connect_reality(
                        inner,
                        &sni,
                        &dt.reality.public_key,
                        &dt.reality.short_id,
                        &dt.reality.client_version,
                        dt.tls.insecure,
                        alpn.clone(),
                    ),
                )
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "REALITY handshake timeout")
                })??;
                let negotiated = stream.alpn_protocol().map(|p| p.to_vec());
                if need_h2 && negotiated.as_deref() != Some(b"h2".as_slice()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "tls: server did not negotiate h2 ALPN",
                    ));
                }
                Box::new(stream) as Box<dyn Stream>
            } else {
                let opts = TlsOptions {
                    server_name: sni,
                    alpn,
                    insecure: dt.tls.insecure,
                };
                let stream = tokio::time::timeout(CONNECT_TIMEOUT, connect_tls(inner, &opts))
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "tls handshake timeout")
                    })??;
                let negotiated = stream.alpn_protocol().map(|p| p.to_vec());
                if need_h2 && negotiated.as_deref() != Some(b"h2".as_slice()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "tls: server did not negotiate h2 ALPN",
                    ));
                }
                Box::new(stream) as Box<dyn Stream>
            }) as _
        } else {
            Box::new(tcp)
        }
    } else {
        Box::new(tcp)
    };

    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }

    let Some(tp) = transport else {
        return Ok(stream);
    };
    match tp.kind {
        TransportType::Tcp => Ok(stream),
        TransportType::Ws => {
            let out = ws::connect_ws(stream, tp, host, port).await?;
            if network::network_generation() != generation {
                return Err(network::stale_connection_error());
            }
            Ok(out)
        }
        TransportType::Http => {
            if need_h2 {
                let out = http::connect_http2(stream, tp, host, port).await?;
                if network::network_generation() != generation {
                    return Err(network::stale_connection_error());
                }
                Ok(out)
            } else {
                let out = http::connect_http1(stream, tp, host, port).await?;
                if network::network_generation() != generation {
                    return Err(network::stale_connection_error());
                }
                Ok(out)
            }
        }
        TransportType::Grpc => Err(io::Error::other("grpc: internal routing error")),
        TransportType::Xhttp => Err(io::Error::other("xhttp: internal routing error")),
    }
}

/// Helper for non-v2ray protocols: connect plain TCP or TLS.
pub async fn connect_plain(
    host: &str,
    port: u16,
    tls: Option<(Security, &TlsParams, &RealityParams)>,
) -> io::Result<Box<dyn Stream>> {
    let dial_tls = tls.map(|(security, tls, reality)| DialTls {
        security,
        tls,
        reality,
    });
    connect_tcp_transport(host, port, dial_tls, None).await
}
