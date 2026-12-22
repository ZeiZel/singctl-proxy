//! XHTTP transport (Xray SplitHTTP), compatible with singctl 1.17.0's
//! reference client behavior for packet-up, stream-up and stream-one over
//! HTTP/1.1 and HTTP/2, including default padding, session/sequence metadata
//! and body uplink placement.

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use bytes::Bytes;
use h2::client;
use http::Request;
use rand::{Rng, RngCore};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::oneshot;

use super::XHttpVersion;
use super::http::h2_send_all;
use super::pipe::pipe_pair;
use crate::network;
use crate::parse::{RealityParams, Security, TlsParams, TransportParams};
use crate::stream::Stream;
use crate::tls::{connect_reality, connect_tls};

#[derive(Clone)]
pub(crate) struct XhttpTls {
    pub security: Security,
    pub tls: TlsParams,
    pub reality: RealityParams,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    from: i32,
    to: i32,
}

impl Range {
    fn parse(v: Option<&Value>, default_from: i32, default_to: i32) -> io::Result<Range> {
        let Some(v) = v else {
            return Ok(Range {
                from: default_from,
                to: default_to,
            });
        };
        if let Some(n) = v.as_i64() {
            return Ok(Range {
                from: n as i32,
                to: n as i32,
            });
        }
        if let Some(s) = v.as_str() {
            let s = s.trim();
            if let Some((a, b)) = s.split_once('-') {
                let from = a.trim().parse::<i32>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("xhttp: invalid range {s:?}"),
                    )
                })?;
                let to = b.trim().parse::<i32>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("xhttp: invalid range {s:?}"),
                    )
                })?;
                return Ok(Range { from, to });
            }
            let n = s.parse::<i32>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("xhttp: invalid range {s:?}"),
                )
            })?;
            return Ok(Range { from: n, to: n });
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "xhttp: range must be a number or string",
        ))
    }

    fn rand(&self) -> i32 {
        if self.to <= self.from {
            return self.from;
        }
        rand::thread_rng().gen_range(self.from..=self.to)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawSettings {
    host: String,
    path: String,
    mode: String,
    headers: HashMap<String, String>,
    x_padding_bytes: Option<Value>,
    x_padding_obfs_mode: bool,
    x_padding_key: String,
    x_padding_header: String,
    x_padding_placement: String,
    x_padding_method: String,
    uplink_http_method: String,
    session_placement: String,
    session_key: String,
    seq_placement: String,
    seq_key: String,
    uplink_data_placement: String,
    uplink_data_key: String,
    uplink_chunk_size: Option<Value>,
    no_grpc_header: bool,
    sc_max_each_post_bytes: Option<Value>,
    sc_min_posts_interval_ms: Option<Value>,
}

#[derive(Clone)]
struct Settings {
    host: String,
    path: String,
    mode: String,
    headers: HashMap<String, String>,
    padding_bytes: Range,
    padding_obfs: bool,
    padding_key: String,
    padding_header: String,
    padding_placement: String,
    uplink_method: String,
    no_grpc_header: bool,
    max_post_bytes: usize,
    min_post_interval_ms: u64,
}

fn parse_settings(params: &TransportParams, reality: bool) -> io::Result<Settings> {
    let raw: RawSettings = if params.extra.trim().is_empty() {
        RawSettings::default()
    } else {
        serde_json::from_str(&params.extra).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("xhttp: invalid extra settings: {e}"),
            )
        })?
    };
    if !raw.session_placement.is_empty() && raw.session_placement != "path" {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "xhttp: sessionPlacement={:?} is not supported by this build",
                raw.session_placement
            ),
        ));
    }
    if !raw.seq_placement.is_empty() && raw.seq_placement != "path" {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "xhttp: seqPlacement={:?} is not supported by this build",
                raw.seq_placement
            ),
        ));
    }
    if !raw.uplink_data_placement.is_empty()
        && raw.uplink_data_placement != "body"
        && raw.uplink_data_placement != "auto"
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "xhttp: uplinkDataPlacement={:?} is not supported by this build",
                raw.uplink_data_placement
            ),
        ));
    }
    let padding_method = if raw.x_padding_method.is_empty() {
        "repeat-x".to_string()
    } else {
        raw.x_padding_method.clone()
    };
    if padding_method == "tokenish" {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "xhttp: xPaddingMethod=tokenish is not supported by this build",
        ));
    }
    let mut mode = if params.mode.is_empty() {
        raw.mode.clone()
    } else {
        params.mode.clone()
    };
    if mode.is_empty() || mode == "auto" {
        mode = if reality {
            "stream-one".into()
        } else {
            "packet-up".into()
        };
    }
    let padding_bytes = Range::parse(raw.x_padding_bytes.as_ref(), 100, 1000)?;
    let max_post_bytes = Range::parse(raw.sc_max_each_post_bytes.as_ref(), 1_000_000, 1_000_000)?;
    let min_posts = Range::parse(raw.sc_min_posts_interval_ms.as_ref(), 30, 30)?;
    Ok(Settings {
        host: raw.host,
        path: raw.path,
        mode,
        headers: raw.headers,
        padding_bytes,
        padding_obfs: raw.x_padding_obfs_mode,
        padding_key: if raw.x_padding_key.is_empty() {
            "x_padding".into()
        } else {
            raw.x_padding_key
        },
        padding_header: if raw.x_padding_header.is_empty() {
            "X-Padding".into()
        } else {
            raw.x_padding_header
        },
        padding_placement: if raw.x_padding_placement.is_empty() {
            "queryInHeader".into()
        } else {
            raw.x_padding_placement
        },
        uplink_method: if raw.uplink_http_method.is_empty() {
            "POST".into()
        } else {
            raw.uplink_http_method
        },
        no_grpc_header: raw.no_grpc_header,
        max_post_bytes: max_post_bytes.from.max(1) as usize,
        min_post_interval_ms: min_posts.from.max(0) as u64,
    })
}

struct Dialer {
    host: String,
    port: u16,
    tls: Option<XhttpTls>,
    version_is_h2: bool,
    authority: String,
    scheme: String,
    transport: TransportParams,
    settings: Settings,
    base_path: String,
    base_query: String,
}

impl Dialer {
    async fn dial(&self) -> io::Result<Box<dyn Stream>> {
        let tcp = network::tcp_connect(&self.host, self.port, super::CONNECT_TIMEOUT).await?;
        let Some(tls) = &self.tls else {
            return Ok(Box::new(tcp));
        };
        if tls.security == Security::None {
            return Ok(Box::new(tcp));
        }
        let mut alpn = tls.tls.alpn.clone();
        if alpn.is_empty() {
            alpn = vec![if self.version_is_h2 {
                "h2".to_string()
            } else {
                "http/1.1".to_string()
            }];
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
            if self.version_is_h2
                && stream.alpn_protocol().map(|p| p.to_vec()).as_deref() != Some(b"h2".as_slice())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "xhttp: REALITY server did not negotiate h2 ALPN",
                ));
            }
            Ok(Box::new(stream))
        } else {
            let stream = connect_tls(
                inner,
                &crate::tls::TlsOptions {
                    server_name: sni,
                    alpn,
                    insecure: tls.tls.insecure,
                },
            )
            .await?;
            if self.version_is_h2
                && stream.alpn_protocol().map(|p| p.to_vec()).as_deref() != Some(b"h2".as_slice())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "xhttp: server did not negotiate h2 ALPN",
                ));
            }
            Ok(Box::new(stream))
        }
    }

    fn new_padding(&self) -> String {
        let n = self.settings.padding_bytes.rand().max(0) as usize;
        "X".repeat(n)
    }

    fn request_meta(
        &self,
        method: &str,
        session: &str,
        seq: Option<u64>,
        upload_body: bool,
    ) -> (String, Vec<(String, String)>) {
        let mut path = self.base_path.clone();
        if !session.is_empty() {
            if path.ends_with('/') {
                path.push_str(session);
            } else {
                path.push('/');
                path.push_str(session);
            }
        }
        if let Some(seq) = seq {
            if path.ends_with('/') {
                path.push_str(&seq.to_string());
            } else {
                path.push('/');
                path.push_str(&seq.to_string());
            }
        }
        let mut query = self.base_query.clone();
        if upload_body {
            // body is the default uplink data placement
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        let padding = self.new_padding();
        if !padding.is_empty() {
            if !self.settings.padding_obfs {
                let referer = format!(
                    "{}://{}{}?{}={}",
                    self.scheme, self.authority, path, self.settings.padding_key, padding
                );
                headers.push(("Referer".into(), referer));
            } else {
                match self.settings.padding_placement.as_str() {
                    "header" => {
                        headers.push((self.settings.padding_header.clone(), padding.clone()))
                    }
                    "queryInHeader" => {
                        let referer = format!(
                            "{}://{}{}?{}={}",
                            self.scheme, self.authority, path, self.settings.padding_key, padding
                        );
                        headers.push((self.settings.padding_header.clone(), referer));
                    }
                    "query" => {
                        if query.is_empty() {
                            query = format!("{}={}", self.settings.padding_key, padding);
                        } else {
                            query.push_str(&format!("&{}={}", self.settings.padding_key, padding));
                        }
                    }
                    "cookie" => headers.push((
                        "Cookie".into(),
                        format!("{}={}", self.settings.padding_key, padding),
                    )),
                    _ => {
                        headers.push((
                            "Referer".into(),
                            format!(
                                "{}://{}{}?{}={}",
                                self.scheme,
                                self.authority,
                                path,
                                self.settings.padding_key,
                                padding
                            ),
                        ));
                    }
                }
            }
        }
        for (k, v) in &self.settings.headers {
            headers.push((k.clone(), v.clone()));
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        {
            headers.push((
                "User-Agent".into(),
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
            ));
        }
        if upload_body && !self.settings.no_grpc_header {
            headers.push(("Content-Type".into(), "application/grpc".into()));
        }
        let uri = if query.is_empty() {
            path
        } else {
            format!("{path}?{query}")
        };
        let _ = method;
        (uri, headers)
    }
}

fn random_session_id() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

async fn open_h2(stream: Box<dyn Stream>) -> io::Result<client::SendRequest<Bytes>> {
    let (send_req, connection) = client::handshake(stream).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("xhttp h2 handshake: {e}"),
        )
    })?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(send_req)
}

async fn h2_open_request(
    send: &mut client::SendRequest<Bytes>,
    method: &str,
    uri: String,
    headers: &[(String, String)],
    end_stream: bool,
) -> io::Result<(h2::SendStream<Bytes>, h2::client::ResponseFuture)> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    let req = builder.body(()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("xhttp h2 request: {e}"),
        )
    })?;
    send.send_request(req, end_stream)
        .map(|(resp, send)| (send, resp))
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("xhttp h2 send request: {e}"),
            )
        })
}

async fn h2_copy_body(mut body: h2::RecvStream, mut download_tx: DuplexStream) {
    while let Some(item) = body.data().await {
        match item {
            Ok(data) => {
                let len = data.len();
                if download_tx.write_all(&data).await.is_err() {
                    let _ = body.flow_control().release_capacity(len);
                    break;
                }
                let _ = body.flow_control().release_capacity(len);
            }
            Err(_) => break,
        }
    }
    let _ = download_tx.shutdown().await;
}

async fn connect_h2_stream_one(d: &Dialer) -> io::Result<Box<dyn Stream>> {
    let stream = d.dial().await?;
    let mut send_req = open_h2(stream).await?;
    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(512 * 1024);
    let (uri, headers) = d.request_meta(&d.settings.uplink_method, "", None, true);
    let full_uri = format!("{}://{}{}", d.scheme, d.authority, uri);
    let (mut send_stream, response_fut) = h2_open_request(
        &mut send_req,
        &d.settings.uplink_method,
        full_uri,
        &headers,
        false,
    )
    .await?;

    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    if let Err(e) = h2_send_all(&mut send_stream, Bytes::new(), true).await {
                        upload_err.set(&e);
                    }
                    break;
                }
                Ok(n) => {
                    if let Err(e) =
                        h2_send_all(&mut send_stream, Bytes::copy_from_slice(&buf[..n]), false)
                            .await
                    {
                        upload_err.set(&e);
                        break;
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });

    let response_err = err.clone();
    let uplink_method = d.settings.uplink_method.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
    tokio::spawn(async move {
        let response = match response_fut.await {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("xhttp: stream-one response: {e}");
                response_err.set_message(io::ErrorKind::ConnectionAborted, msg.clone());
                let _ = ready_tx.send(Err(msg));
                return;
            }
        };
        if response.status() != http::StatusCode::OK {
            let msg = format!(
                "xhttp: {} unexpected status {}",
                uplink_method,
                response.status()
            );
            response_err.set_message(io::ErrorKind::PermissionDenied, msg.clone());
            let _ = ready_tx.send(Err(msg));
            return;
        }
        let _ = ready_tx.send(Ok(()));
        h2_copy_body(response.into_body(), download_tx).await;
    });
    match tokio::time::timeout(Duration::from_secs(3), ready_rx).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(msg))) => return Err(io::Error::new(io::ErrorKind::InvalidData, msg)),
        _ => {}
    }
    Ok(Box::new(io_pipe))
}

async fn connect_h2_stream_up(d: &Dialer) -> io::Result<Box<dyn Stream>> {
    let stream = d.dial().await?;
    let mut send_req = open_h2(stream).await?;
    let session = random_session_id();
    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(512 * 1024);

    // Downlink GET
    let (uri, headers) = d.request_meta("GET", &session, None, false);
    let full_uri = format!("{}://{}{}", d.scheme, d.authority, uri);
    let (_send_get, response_fut) =
        h2_open_request(&mut send_req, "GET", full_uri, &headers, true).await?;
    let response = tokio::time::timeout(Duration::from_secs(10), response_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "xhttp: download header timeout"))?
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("xhttp: download response: {e}"),
            )
        })?;
    if response.status() != http::StatusCode::OK {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "xhttp: GET {} unexpected status {}",
                session,
                response.status()
            ),
        ));
    }
    let down_err = err.clone();
    let body = response.into_body();
    tokio::spawn(async move {
        h2_copy_body(body, download_tx).await;
        let _ = down_err;
    });

    // Uplink POST streaming body
    let (uri, headers) = d.request_meta(&d.settings.uplink_method, &session, None, true);
    let full_uri = format!("{}://{}{}", d.scheme, d.authority, uri);
    let (mut send_stream, upload_response) = h2_open_request(
        &mut send_req,
        &d.settings.uplink_method,
        full_uri,
        &headers,
        false,
    )
    .await?;
    // Check upload response headers concurrently with writing.
    let upload_err = err.clone();
    let upload_err_resp = upload_err.clone();
    tokio::spawn(async move {
        match upload_response.await {
            Ok(resp) if resp.status() == http::StatusCode::OK => {
                let mut body = resp.into_body();
                while let Some(Ok(data)) = body.data().await {
                    let len = data.len();
                    let _ = body.flow_control().release_capacity(len);
                }
            }
            Ok(resp) => {
                upload_err_resp.set_message(
                    io::ErrorKind::PermissionDenied,
                    format!("xhttp: upload unexpected status {}", resp.status()),
                );
            }
            Err(e) => {
                upload_err_resp.set_message(
                    io::ErrorKind::ConnectionAborted,
                    format!("xhttp: upload response: {e}"),
                );
            }
        }
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    if let Err(e) = h2_send_all(&mut send_stream, Bytes::new(), true).await {
                        upload_err.set(&e);
                    }
                    break;
                }
                Ok(n) => {
                    if let Err(e) =
                        h2_send_all(&mut send_stream, Bytes::copy_from_slice(&buf[..n]), false)
                            .await
                    {
                        upload_err.set(&e);
                        break;
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });
    Ok(Box::new(io_pipe))
}

async fn connect_h2_packet_up(d: &Dialer) -> io::Result<Box<dyn Stream>> {
    let stream = d.dial().await?;
    let send_req = open_h2(stream).await?;
    let session = random_session_id();
    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(512 * 1024);

    let mut down_send = send_req.clone();
    let (uri, headers) = d.request_meta("GET", &session, None, false);
    let full_uri = format!("{}://{}{}", d.scheme, d.authority, uri);
    let (_send_get, response_fut) =
        h2_open_request(&mut down_send, "GET", full_uri, &headers, true).await?;
    let response = tokio::time::timeout(Duration::from_secs(10), response_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "xhttp: download header timeout"))?
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("xhttp: download response: {e}"),
            )
        })?;
    if response.status() != http::StatusCode::OK {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "xhttp: GET {} unexpected status {}",
                session,
                response.status()
            ),
        ));
    }
    let body = response.into_body();
    tokio::spawn(async move {
        h2_copy_body(body, download_tx).await;
    });

    let upload_err = err.clone();
    let method = d.settings.uplink_method.clone();
    let scheme = d.scheme.clone();
    let authority = d.authority.clone();
    let max_chunk = d.settings.max_post_bytes;
    let min_interval = d.settings.min_post_interval_ms;
    // Build request metadata per packet on this clone's configuration.
    let settings = d.settings.clone();
    let base_path = d.base_path.clone();
    let base_query = d.base_query.clone();
    tokio::spawn(async move {
        let mut seq = 0u64;
        let mut buf = vec![0u8; max_chunk.min(256 * 1024)];
        loop {
            let n = match upload_rx.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            };
            let mut path = base_path.clone();
            if path.ends_with('/') {
                path.push_str(&session);
            } else {
                path.push('/');
                path.push_str(&session);
            }
            path.push('/');
            path.push_str(&seq.to_string());
            let mut query = base_query.clone();
            let mut headers: Vec<(String, String)> = Vec::new();
            let pad_len = settings.padding_bytes.rand().max(0) as usize;
            let padding = "X".repeat(pad_len);
            if !padding.is_empty() {
                if !settings.padding_obfs {
                    headers.push((
                        "Referer".into(),
                        format!(
                            "{}://{}{}?{}={}",
                            scheme, authority, path, settings.padding_key, padding
                        ),
                    ));
                } else {
                    match settings.padding_placement.as_str() {
                        "header" => {
                            headers.push((settings.padding_header.clone(), padding.clone()))
                        }
                        "queryInHeader" => headers.push((
                            settings.padding_header.clone(),
                            format!(
                                "{}://{}{}?{}={}",
                                scheme, authority, path, settings.padding_key, padding
                            ),
                        )),
                        "query" => {
                            if query.is_empty() {
                                query = format!("{}={}", settings.padding_key, padding);
                            } else {
                                query.push_str(&format!("&{}={}", settings.padding_key, padding));
                            }
                        }
                        "cookie" => headers.push((
                            "Cookie".into(),
                            format!("{}={}", settings.padding_key, padding),
                        )),
                        _ => headers.push((
                            "Referer".into(),
                            format!(
                                "{}://{}{}?{}={}",
                                scheme, authority, path, settings.padding_key, padding
                            ),
                        )),
                    }
                }
            }
            for (k, v) in &settings.headers {
                headers.push((k.clone(), v.clone()));
            }
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            {
                headers.push((
                    "User-Agent".into(),
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
                ));
            }
            let uri = if query.is_empty() {
                path
            } else {
                format!("{path}?{query}")
            };
            let full_uri = format!("{scheme}://{authority}{uri}");
            let mut send_clone = send_req.clone();
            let req =
                match h2_open_request(&mut send_clone, &method, full_uri, &headers, false).await {
                    Ok(v) => v,
                    Err(e) => {
                        upload_err.set(&e);
                        break;
                    }
                };
            let (mut post_stream, post_resp) = req;
            if let Err(e) =
                h2_send_all(&mut post_stream, Bytes::copy_from_slice(&buf[..n]), true).await
            {
                upload_err.set(&e);
                break;
            }
            match post_resp.await {
                Ok(resp) if resp.status() == http::StatusCode::OK => {
                    let mut body = resp.into_body();
                    while let Some(Ok(data)) = body.data().await {
                        let len = data.len();
                        let _ = body.flow_control().release_capacity(len);
                    }
                }
                Ok(resp) => {
                    upload_err.set_message(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "xhttp: upload seq {seq}: unexpected status {}",
                            resp.status()
                        ),
                    );
                    break;
                }
                Err(e) => {
                    upload_err.set_message(
                        io::ErrorKind::ConnectionAborted,
                        format!("xhttp: upload seq {seq}: {e}"),
                    );
                    break;
                }
            }
            seq += 1;
            if min_interval > 0 {
                tokio::time::sleep(Duration::from_millis(min_interval.min(1000))).await;
            }
        }
    });
    Ok(Box::new(io_pipe))
}

async fn read_http1_head<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> io::Result<(u16, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = reader.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "xhttp: connection closed before http response headers",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "xhttp: response headers too large",
            ));
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let leftover = buf[head_end + 4..].to_vec();
    Ok((status, headers, leftover))
}

async fn copy_http1_body<R: AsyncReadExt + Unpin>(
    mut reader: R,
    initial: Vec<u8>,
    chunked: bool,
    mut download_tx: DuplexStream,
) {
    if !chunked {
        if !initial.is_empty() && download_tx.write_all(&initial).await.is_err() {
            let _ = download_tx.shutdown().await;
            return;
        }
        let mut buf = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if download_tx.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = download_tx.shutdown().await;
        return;
    }
    // Decode chunked transfer encoding from initial + reader.
    let mut pending = initial;
    let mut tmp = [0u8; 8192];
    let mut read_more = async |pending: &mut Vec<u8>| -> io::Result<bool> {
        let n = reader.read(&mut tmp).await?;
        if n == 0 {
            return Ok(false);
        }
        pending.extend_from_slice(&tmp[..n]);
        Ok(true)
    };
    loop {
        let size_end = loop {
            if let Some(pos) = pending.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            match read_more(&mut pending).await {
                Ok(true) => {}
                _ => {
                    let _ = download_tx.shutdown().await;
                    return;
                }
            }
        };
        let line = String::from_utf8_lossy(&pending[..size_end]).into_owned();
        pending.drain(..size_end + 2);
        let size_str = line.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_str, 16) {
            Ok(s) => s,
            Err(_) => break,
        };
        if size == 0 {
            break;
        }
        while pending.len() < size + 2 {
            match read_more(&mut pending).await {
                Ok(true) => {}
                _ => break,
            }
        }
        let n = size.min(pending.len());
        if download_tx.write_all(&pending[..n]).await.is_err() {
            break;
        }
        pending.drain(..(size + 2).min(pending.len()));
    }
    let _ = download_tx.shutdown().await;
}

fn http1_request_head(
    method: &str,
    authority: &str,
    uri: &str,
    headers: &[(String, String)],
    body: BodyKind,
) -> Vec<u8> {
    let mut out = format!("{method} {uri} HTTP/1.1\r\nHost: {authority}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    match body {
        BodyKind::None => {}
        BodyKind::Length(n) => out.push_str(&format!("Content-Length: {n}\r\n")),
        BodyKind::Chunked => out.push_str("Transfer-Encoding: chunked\r\n"),
    }
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}

#[derive(Clone, Copy)]
enum BodyKind {
    None,
    Length(usize),
    Chunked,
}

async fn connect_http1_stream_one(d: &Dialer) -> io::Result<Box<dyn Stream>> {
    let stream = d.dial().await?;
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let (uri, headers) = d.request_meta(&d.settings.uplink_method, "", None, true);
    let head = http1_request_head(
        &d.settings.uplink_method,
        &d.authority,
        &uri,
        &headers,
        BodyKind::Chunked,
    );
    write_half.write_all(&head).await?;
    write_half.flush().await?;

    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(512 * 1024);
    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = write_half.write_all(b"0\r\n\r\n").await;
                    let _ = write_half.flush().await;
                    break;
                }
                Ok(n) => {
                    let chunk_head = format!("{:x}\r\n", n);
                    if write_half.write_all(chunk_head.as_bytes()).await.is_err()
                        || write_half.write_all(&buf[..n]).await.is_err()
                        || write_half.write_all(b"\r\n").await.is_err()
                    {
                        upload_err.set(&io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "xhttp upload write failed",
                        ));
                        break;
                    }
                    let _ = write_half.flush().await;
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });

    let (status, resp_headers, leftover) =
        tokio::time::timeout(Duration::from_secs(3), read_http1_head(&mut read_half))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "xhttp: stream-one header timeout")
            })??;
    if status != 200 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("xhttp: stream-one unexpected status {status}"),
        ));
    }
    let chunked = resp_headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let download_err = err.clone();
    tokio::spawn(async move {
        let _ = download_err;
        copy_http1_body(&mut read_half, leftover, chunked, download_tx).await;
    });
    Ok(Box::new(io_pipe))
}

async fn connect_http1_stream_up(d: &Dialer) -> io::Result<Box<dyn Stream>> {
    let session = random_session_id();
    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(512 * 1024);

    // Downlink GET on its own connection.
    let mut down_stream = d.dial().await?;
    let (uri, headers) = d.request_meta("GET", &session, None, false);
    let head = http1_request_head("GET", &d.authority, &uri, &headers, BodyKind::None);
    down_stream.write_all(&head).await?;
    down_stream.flush().await?;
    let (status, resp_headers, leftover) =
        tokio::time::timeout(Duration::from_secs(10), read_http1_head(&mut down_stream))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "xhttp: download header timeout")
            })??;
    if status != 200 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("xhttp: GET {session} unexpected status {status}"),
        ));
    }
    let chunked = resp_headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    tokio::spawn(async move {
        copy_http1_body(&mut down_stream, leftover, chunked, download_tx).await;
    });

    // Upload POST on a second connection.
    let upload_stream = d.dial().await?;
    let (mut upload_read, mut upload_write) = tokio::io::split(upload_stream);
    let (uri, headers) = d.request_meta(&d.settings.uplink_method, &session, None, true);
    let head = http1_request_head(
        &d.settings.uplink_method,
        &d.authority,
        &uri,
        &headers,
        BodyKind::Chunked,
    );
    upload_write.write_all(&head).await?;
    upload_write.flush().await?;
    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = upload_write.write_all(b"0\r\n\r\n").await;
                    let _ = upload_write.flush().await;
                    break;
                }
                Ok(n) => {
                    let chunk_head = format!("{:x}\r\n", n);
                    if upload_write.write_all(chunk_head.as_bytes()).await.is_err()
                        || upload_write.write_all(&buf[..n]).await.is_err()
                        || upload_write.write_all(b"\r\n").await.is_err()
                    {
                        upload_err.set(&io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "xhttp upload write failed",
                        ));
                        break;
                    }
                    let _ = upload_write.flush().await;
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });
    let upload_err2 = err.clone();
    tokio::spawn(async move {
        match tokio::time::timeout(Duration::from_secs(10), read_http1_head(&mut upload_read)).await
        {
            Ok(Ok((200, _, _))) => {
                let mut sink = vec![0u8; 4096];
                let _ = upload_read.read(&mut sink).await;
            }
            Ok(Ok((status, _, _))) => {
                upload_err2.set_message(
                    io::ErrorKind::PermissionDenied,
                    format!("xhttp: upload unexpected status {status}"),
                );
            }
            Ok(Err(e)) => upload_err2.set(&e),
            Err(_) => {
                upload_err2.set_message(io::ErrorKind::TimedOut, "xhttp: upload response timeout")
            }
        }
    });
    Ok(Box::new(io_pipe))
}

async fn connect_http1_packet_up(d: &Dialer) -> io::Result<Box<dyn Stream>> {
    let session = random_session_id();
    let (io_pipe, mut upload_rx, download_tx, err) = pipe_pair(512 * 1024);

    // Downlink GET.
    let mut down_stream = d.dial().await?;
    let (uri, headers) = d.request_meta("GET", &session, None, false);
    let head = http1_request_head("GET", &d.authority, &uri, &headers, BodyKind::None);
    down_stream.write_all(&head).await?;
    down_stream.flush().await?;
    let (status, resp_headers, leftover) =
        tokio::time::timeout(Duration::from_secs(10), read_http1_head(&mut down_stream))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "xhttp: download header timeout")
            })??;
    if status != 200 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("xhttp: GET {session} unexpected status {status}"),
        ));
    }
    let chunked = resp_headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    tokio::spawn(async move {
        copy_http1_body(&mut down_stream, leftover, chunked, download_tx).await;
    });

    let upload_err = err.clone();
    let max_chunk = d.settings.max_post_bytes;
    let min_interval = d.settings.min_post_interval_ms;
    let method = d.settings.uplink_method.clone();
    let base_path = d.base_path.clone();
    let base_query = d.base_query.clone();
    let scheme = d.scheme.clone();
    let authority = d.authority.clone();
    let settings_headers = d.settings.headers.clone();
    let padding_bytes = d.settings.padding_bytes;
    let padding_obfs = d.settings.padding_obfs;
    let padding_key = d.settings.padding_key.clone();
    let padding_header = d.settings.padding_header.clone();
    let padding_placement = d.settings.padding_placement.clone();
    // We need a dialer inside the task; reconstruct by cloning fields.
    let host = d.host.clone();
    let port = d.port;
    let tls = d.tls.clone();
    let version_is_h2 = d.version_is_h2;
    let authority_for_dial = d.authority.clone();
    let scheme_for_dial = d.scheme.clone();
    let transport = d.transport.clone();
    let d_settings_clone = d.settings.clone();
    tokio::spawn(async move {
        let mut seq = 0u64;
        let mut buf = vec![0u8; max_chunk.min(256 * 1024)];
        loop {
            let n = match upload_rx.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            };
            let mut path = base_path.clone();
            if path.ends_with('/') {
                path.push_str(&session);
            } else {
                path.push('/');
                path.push_str(&session);
            }
            path.push('/');
            path.push_str(&seq.to_string());
            let mut query = base_query.clone();
            let mut headers: Vec<(String, String)> = Vec::new();
            let padding = "X".repeat(padding_bytes.rand().max(0) as usize);
            if !padding.is_empty() {
                if !padding_obfs {
                    headers.push((
                        "Referer".into(),
                        format!("{scheme}://{authority}{path}?{padding_key}={padding}"),
                    ));
                } else {
                    match padding_placement.as_str() {
                        "header" => headers.push((padding_header.clone(), padding.clone())),
                        "queryInHeader" => headers.push((
                            padding_header.clone(),
                            format!("{scheme}://{authority}{path}?{padding_key}={padding}"),
                        )),
                        "query" => {
                            if query.is_empty() {
                                query = format!("{padding_key}={padding}");
                            } else {
                                query.push_str(&format!("&{padding_key}={padding}"));
                            }
                        }
                        "cookie" => {
                            headers.push(("Cookie".into(), format!("{padding_key}={padding}")))
                        }
                        _ => headers.push((
                            "Referer".into(),
                            format!("{scheme}://{authority}{path}?{padding_key}={padding}"),
                        )),
                    }
                }
            }
            for (k, v) in &settings_headers {
                headers.push((k.clone(), v.clone()));
            }
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            {
                headers.push((
                    "User-Agent".into(),
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
                ));
            }
            let uri = if query.is_empty() {
                path
            } else {
                format!("{path}?{query}")
            };
            let task_dialer = Dialer {
                host: host.clone(),
                port,
                tls: tls.clone(),
                version_is_h2,
                authority: authority_for_dial.clone(),
                scheme: scheme_for_dial.clone(),
                transport: transport.clone(),
                settings: d_settings_clone.clone(),
                base_path: base_path.clone(),
                base_query: base_query.clone(),
            };
            let res: io::Result<()> = async {
                let mut conn = task_dialer.dial().await?;
                let head =
                    http1_request_head(&method, &authority, &uri, &headers, BodyKind::Length(n));
                conn.write_all(&head).await?;
                conn.write_all(&buf[..n]).await?;
                conn.flush().await?;
                let (status, _, _) = read_http1_head(&mut conn).await?;
                if status != 200 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("xhttp: upload seq {seq}: unexpected status {status}"),
                    ));
                }
                Ok(())
            }
            .await;
            if let Err(e) = res {
                upload_err.set(&e);
                break;
            }
            seq += 1;
            if min_interval > 0 {
                tokio::time::sleep(Duration::from_millis(min_interval.min(1000))).await;
            }
        }
    });
    Ok(Box::new(io_pipe))
}

pub(crate) async fn connect_xhttp(
    server_host: &str,
    server_port: u16,
    tls: Option<XhttpTls>,
    transport: &TransportParams,
    version: XHttpVersion,
) -> io::Result<Box<dyn Stream>> {
    let generation = network::network_generation();
    let reality = tls
        .as_ref()
        .map(|t| t.security == Security::Reality)
        .unwrap_or(false);
    let settings = parse_settings(transport, reality)?;

    let authority = if let Some(h) = transport.host.first().filter(|h| !h.is_empty()) {
        h.clone()
    } else if !settings.host.is_empty() {
        settings.host.clone()
    } else if let Some(h) = settings
        .headers
        .get("Host")
        .or_else(|| settings.headers.get("host"))
    {
        h.clone()
    } else if let Some(t) = tls.as_ref() {
        if !t.tls.server_name.is_empty() {
            t.tls.server_name.clone()
        } else {
            crate::parse::format_host_port(server_host, server_port)
        }
    } else {
        crate::parse::format_host_port(server_host, server_port)
    };
    let scheme = if tls
        .as_ref()
        .map(|t| t.security != Security::None)
        .unwrap_or(false)
    {
        "https".to_string()
    } else {
        "http".to_string()
    };
    let raw_path = if transport.path.is_empty() {
        settings.path.clone()
    } else {
        transport.path.clone()
    };
    let _ = &settings.host;
    let (mut path_part, query_part) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_path, String::new()),
    };
    if path_part.is_empty() {
        path_part = "/".into();
    }
    if !path_part.starts_with('/') {
        path_part.insert(0, '/');
    }
    if !path_part.ends_with('/') {
        path_part.push('/');
    }
    let version_is_h2 = matches!(version, XHttpVersion::Http2);
    let dialer = Dialer {
        host: server_host.to_string(),
        port: server_port,
        tls,
        version_is_h2,
        authority,
        scheme,
        transport: transport.clone(),
        settings,
        base_path: path_part,
        base_query: query_part,
    };
    let out = match dialer.settings.mode.as_str() {
        "stream-one" => {
            if version_is_h2 {
                connect_h2_stream_one(&dialer).await?
            } else {
                connect_http1_stream_one(&dialer).await?
            }
        }
        "stream-up" => {
            if version_is_h2 {
                connect_h2_stream_up(&dialer).await?
            } else {
                connect_http1_stream_up(&dialer).await?
            }
        }
        "packet-up" => {
            if version_is_h2 {
                connect_h2_packet_up(&dialer).await?
            } else {
                connect_http1_packet_up(&dialer).await?
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("xhttp: unsupported mode {other}"),
            ));
        }
    };
    if network::network_generation() != generation {
        return Err(network::stale_connection_error());
    }
    Ok(out)
}
