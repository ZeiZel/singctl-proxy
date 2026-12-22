use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::network;
use bytes::Bytes;
use h2::client;
use http::Request;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};

use super::pipe::{SharedError, pipe_pair};
use crate::parse::TransportParams;
use crate::stream::Stream;

fn host_header(transport: &TransportParams, server_host: &str, server_port: u16) -> String {
    transport
        .host
        .first()
        .cloned()
        .unwrap_or_else(|| crate::parse::format_host_port(server_host, server_port))
}

fn request_path(transport: &TransportParams) -> String {
    if transport.path.is_empty() {
        "/".to_string()
    } else if transport.path.starts_with('/') {
        transport.path.clone()
    } else {
        format!("/{}", transport.path)
    }
}

/// V2Ray HTTP/1.1 transport (plaintext): request headers followed by raw
/// bidirectional stream bytes after a 200 response.
pub async fn connect_http1(
    inner: Box<dyn Stream>,
    transport: &TransportParams,
    server_host: &str,
    server_port: u16,
) -> io::Result<Box<dyn Stream>> {
    let (mut read_half, mut write_half) = tokio::io::split(inner);
    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(256 * 1024);

    let path = request_path(transport);
    let host = host_header(transport, server_host, server_port);
    let method = if transport.mode.is_empty() {
        "PUT"
    } else {
        transport.mode.as_str()
    };
    let request_head =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: singctl\r\n\r\n");

    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        let mut sent_head = false;
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = write_half.shutdown().await;
                    break;
                }
                Ok(n) => {
                    let res = async {
                        if !sent_head {
                            write_half.write_all(request_head.as_bytes()).await?;
                            sent_head = true;
                        }
                        write_half.write_all(&buf[..n]).await
                    }
                    .await;
                    match res {
                        Ok(()) => {}
                        Err(e) => {
                            upload_err.set(&e);
                            break;
                        }
                    }
                }
                Err(e) => {
                    upload_err.set(&e);
                    break;
                }
            }
        }
    });

    let download_err = err.clone();
    tokio::spawn(async move {
        let res = async {
            let mut buffered = Vec::new();
            let mut tmp = [0u8; 16 * 1024];
            let head_end = loop {
                if let Some(pos) = find_header_end(&buffered) {
                    break pos;
                }
                let n = read_half.read(&mut tmp).await?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "v2ray-http: connection closed before response headers",
                    ));
                }
                buffered.extend_from_slice(&tmp[..n]);
                if buffered.len() > 64 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "v2ray-http: response headers too large",
                    ));
                }
            };
            let head = String::from_utf8_lossy(&buffered[..head_end]).into_owned();
            let status_line = head.lines().next().unwrap_or("");
            let mut parts = status_line.split_whitespace();
            let _version = parts.next();
            let status = parts
                .next()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            if status != 200 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("v2ray-http: unexpected status {status_line}"),
                ));
            }
            let leftover = buffered[head_end + 4..].to_vec();
            if !leftover.is_empty() {
                download_tx.write_all(&leftover).await?;
            }
            loop {
                let n = read_half.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                download_tx.write_all(&tmp[..n]).await?;
            }
            Ok::<(), io::Error>(())
        }
        .await;
        if let Err(e) = res {
            download_err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });

    Ok(Box::new(io_pipe))
}

pub(crate) async fn h2_send_all(
    send: &mut h2::SendStream<Bytes>,
    data: Bytes,
    end_of_stream: bool,
) -> io::Result<()> {
    let mut off = 0usize;
    while off < data.len() {
        let remaining = data.len() - off;
        let cap = send.capacity();
        if cap == 0 {
            send.reserve_capacity(remaining.min(64 * 1024));
            match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("h2 send capacity: {e}"),
                    ));
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "h2 stream closed while sending",
                    ));
                }
            }
        }
        let n = cap.min(remaining);
        send.send_data(data.slice(off..off + n), false)
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("h2 send: {e}")))?;
        off += n;
    }
    if end_of_stream {
        send.send_data(Bytes::new(), true)
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("h2 end: {e}")))?;
    }
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// A tiny read/write duplex wrapper over a split stream used by HTTP/1 paths.
pub type SplitRead = ReadHalf<Box<dyn Stream>>;
pub type SplitWrite = WriteHalf<Box<dyn Stream>>;

/// V2Ray HTTP/2 transport (TLS or prior-knowledge h2c): one long-lived
/// bidirectional request stream with the configured path and host.
pub async fn connect_http2(
    inner: Box<dyn Stream>,
    transport: &TransportParams,
    server_host: &str,
    server_port: u16,
) -> io::Result<Box<dyn Stream>> {
    let (mut send_req, connection) = client::handshake(inner).await.map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("v2ray-http h2 handshake: {e}"),
        )
    })?;
    let conn_err = SharedError::default();
    let conn_err2 = conn_err.clone();
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            conn_err2.set(&io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("v2ray-http h2 connection: {e}"),
            ));
        }
    });

    let path = request_path(transport);
    let host = host_header(transport, server_host, server_port);
    let method = if transport.mode.is_empty() {
        "PUT"
    } else {
        transport.mode.as_str()
    };
    let uri = format!("https://{host}{path}");
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("User-Agent", "singctl")
        .body(())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("v2ray-http: {e}")))?;
    let (response_fut, mut send_stream) = send_req.send_request(req, false).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("v2ray-http h2 request: {e}"),
        )
    })?;

    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(512 * 1024);

    let upload_err = err.clone();
    let conn_err_up = conn_err.clone();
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

    let download_err = err.clone();
    let conn_err_down = conn_err.clone();
    tokio::spawn(async move {
        let res = async {
            let response = response_fut.await.map_err(|e| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("v2ray-http response: {e}"),
                )
            })?;
            if response.status() != http::StatusCode::OK {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("v2ray-http: unexpected status {}", response.status()),
                ));
            }
            let mut body = response.into_body();
            while let Some(chunk) = body.data().await {
                match chunk {
                    Ok(data) => {
                        let len = data.len();
                        if let Err(e) = download_tx.write_all(&data).await {
                            let _ = body.flow_control().release_capacity(len);
                            return Err(e);
                        }
                        let _ = body.flow_control().release_capacity(len);
                    }
                    Err(e) => {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            format!("v2ray-http body: {e}"),
                        ));
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            if conn_err_down.take().is_some() {
                // Prefer the more specific body error.
            }
            download_err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });

    let _ = conn_err.take();
    let _ = conn_err_up;
    Ok(Box::new(io_pipe))
}

/// gRPC lite framing constants used by sing-box's GunService.
fn encode_grpc_hunk(data: &[u8]) -> Vec<u8> {
    // Hunk { bytes data = 1; }
    let mut varint = Vec::with_capacity(5);
    let mut v = data.len() as u64;
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        varint.push(b);
        if v == 0 {
            break;
        }
    }
    let proto_len = 1 + varint.len() + data.len();
    let mut frame = Vec::with_capacity(5 + proto_len);
    frame.push(0); // uncompressed
    frame.extend_from_slice(&(proto_len as u32).to_be_bytes());
    frame.push(0x0a); // field 1, wire type 2
    frame.extend_from_slice(&varint);
    frame.extend_from_slice(data);
    frame
}

/// Parse one gRPC Hunk frame from a buffer; returns Ok(Some((payload, consumed)))
/// if a complete frame is present.
fn decode_grpc_frame(buf: &[u8]) -> io::Result<Option<(Vec<u8>, usize)>> {
    if buf.len() < 5 {
        return Ok(None);
    }
    if buf[0] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "v2ray-grpc: compressed responses are unsupported",
        ));
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if buf.len() < 5 + len {
        return Ok(None);
    }
    let payload = &buf[5..5 + len];
    if payload.is_empty() {
        return Ok(Some((Vec::new(), 5 + len)));
    }
    if payload[0] != 0x0a {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "v2ray-grpc: unexpected protobuf field",
        ));
    }
    let mut pos = 1;
    let mut data_len: u64 = 0;
    let mut shift = 0u32;
    loop {
        if pos >= payload.len() || shift > 63 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "v2ray-grpc: invalid protobuf varint",
            ));
        }
        let b = payload[pos];
        pos += 1;
        data_len |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    if pos + data_len as usize > payload.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "v2ray-grpc: truncated Hunk",
        ));
    }
    Ok(Some((
        payload[pos..pos + data_len as usize].to_vec(),
        5 + len,
    )))
}

/// V2Ray gRPC transport (GunService/Tun stream), compatible with both the
/// sing-box grpc-lite implementation and official grpc-go servers.
async fn open_grpc_with_send(
    mut send_req: h2::client::SendRequest<Bytes>,
    transport: &TransportParams,
    server_host: &str,
    server_port: u16,
) -> io::Result<Box<dyn Stream>> {
    let conn_err = SharedError::default();

    let service = transport.service_name.trim_start_matches('/');
    let path = format!("/{}/Tun", service);
    let host = if !transport.host.is_empty() {
        transport.host[0].clone()
    } else if !server_host.is_empty() {
        server_host.to_string()
    } else {
        crate::parse::format_host_port(server_host, server_port)
    };
    let uri = format!("https://{host}{path}");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/grpc")
        .header("user-agent", "grpc-go/1.48.0")
        .header("te", "trailers")
        .body(())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("v2ray-grpc: {e}")))?;
    let (response_fut, mut send_stream) = send_req.send_request(req, false).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("v2ray-grpc request: {e}"),
        )
    })?;

    let (io_pipe, mut upload_rx, mut download_tx, err) = pipe_pair(512 * 1024);

    let upload_err = err.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match upload_rx.read(&mut buf).await {
                Ok(0) => {
                    let _ = h2_send_all(&mut send_stream, Bytes::new(), true).await;
                    break;
                }
                Ok(n) => {
                    let frame = encode_grpc_hunk(&buf[..n]);
                    if let Err(e) = h2_send_all(&mut send_stream, Bytes::from(frame), false).await {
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

    let download_err = err.clone();
    let _ = conn_err;
    tokio::spawn(async move {
        let res = async {
            let response = tokio::time::timeout(Duration::from_secs(30), response_fut)
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "v2ray-grpc: response header timeout",
                    )
                })?
                .map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("v2ray-grpc response: {e}"),
                    )
                })?;
            if response.status() != http::StatusCode::OK {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("v2ray-grpc: unexpected status {}", response.status()),
                ));
            }
            let mut body = response.into_body();
            let mut acc = Vec::new();
            while let Some(chunk) = body.data().await {
                let data = chunk.map_err(|e| {
                    io::Error::new(io::ErrorKind::BrokenPipe, format!("v2ray-grpc body: {e}"))
                })?;
                let len = data.len();
                acc.extend_from_slice(&data);
                let _ = body.flow_control().release_capacity(len);
                while let Some((payload, consumed)) = decode_grpc_frame(&acc)? {
                    acc.drain(..consumed);
                    if !payload.is_empty() {
                        download_tx.write_all(&payload).await?;
                    }
                }
                if acc.len() > 16 * 1024 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "v2ray-grpc: frame too large",
                    ));
                }
            }
            if !acc.is_empty() && decode_grpc_frame(&acc)?.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "v2ray-grpc: truncated frame at end of stream",
                ));
            }
            Ok::<(), io::Error>(())
        }
        .await;
        if let Err(e) = res {
            download_err.set(&e);
        }
        let _ = download_tx.shutdown().await;
    });

    Ok(Box::new(io_pipe))
}

struct GrpcSlot {
    send: tokio::sync::Mutex<Option<h2::client::SendRequest<Bytes>>>,
    active: AtomicUsize,
}

struct GrpcPool {
    slots: Vec<Arc<GrpcSlot>>,
}

fn grpc_pools() -> &'static Mutex<HashMap<String, Arc<GrpcPool>>> {
    static POOLS: OnceLock<Mutex<HashMap<String, Arc<GrpcPool>>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn grpc_clear_pools() {
    if let Ok(mut pools) = grpc_pools().lock() {
        pools.clear();
    }
}

fn ensure_reset_hook() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        network::register_reset_hook(Box::new(grpc_clear_pools));
    });
}

struct GrpcSlotStream {
    inner: Box<dyn Stream>,
    slot: Arc<GrpcSlot>,
}

impl GrpcSlotStream {
    fn slot(&self) -> &GrpcSlot {
        &self.slot
    }
}

impl AsyncRead for GrpcSlotStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for GrpcSlotStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Drop for GrpcSlotStream {
    fn drop(&mut self) {
        self.slot().active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Connect a gRPC stream using the bounded connection pool (default two
/// connections for VLESS gRPC, explicit range 1..4 from the link).
pub(crate) async fn connect_grpc_pooled(
    dialer: &super::GrpcDialer,
    transport: &TransportParams,
) -> io::Result<Box<dyn Stream>> {
    ensure_reset_hook();
    let generation = network::network_generation();
    let max = transport.effective_max_transports().clamp(1, 4) as usize;
    let key = format!(
        "{}|{}|{}|{}|gen={}",
        dialer.key(),
        transport.service_name,
        transport.host.join(","),
        transport.kind as u8,
        generation
    );
    let pool = {
        let mut pools = grpc_pools().lock().unwrap();
        pools
            .entry(key)
            .or_insert_with(|| {
                let slots = (0..max)
                    .map(|_| {
                        Arc::new(GrpcSlot {
                            send: tokio::sync::Mutex::new(None),
                            active: AtomicUsize::new(0),
                        })
                    })
                    .collect();
                Arc::new(GrpcPool { slots })
            })
            .clone()
    };
    // Choose the least-loaded slot, breaking ties by index so a single
    // sequential stream reuses slot 0 while concurrent streams spread up to
    // max_transports connections.
    let mut best_idx = 0usize;
    let mut best_load = usize::MAX;
    for (i, slot) in pool.slots.iter().enumerate() {
        let load = slot.active.load(Ordering::Acquire);
        if load < best_load {
            best_load = load;
            best_idx = i;
        }
    }
    let slot = pool.slots[best_idx].clone();
    slot.active.fetch_add(1, Ordering::AcqRel);

    let result: io::Result<Box<dyn Stream>> = async {
        let mut guard = slot.send.lock().await;
        let send = if let Some(existing) = guard.as_ref() {
            existing.clone()
        } else {
            let stream = dialer.dial().await?;
            let (mut send_req, connection) = client::handshake(stream).await.map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("v2ray-grpc h2 handshake: {e}"),
                )
            })?;
            let err_state = SharedError::default();
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    err_state.set(&io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("v2ray-grpc h2 connection: {e}"),
                    ));
                }
            });
            let _ = &mut send_req;
            *guard = Some(send_req.clone());
            send_req
        };
        drop(guard);
        if network::network_generation() != generation {
            return Err(network::stale_connection_error());
        }
        let stream = open_grpc_with_send(send, transport, &dialer.host, dialer.port).await?;
        if network::network_generation() != generation {
            return Err(network::stale_connection_error());
        }
        Ok(stream)
    }
    .await;
    match result {
        Ok(stream) => Ok(Box::new(GrpcSlotStream {
            inner: stream,
            slot,
        })),
        Err(e) => {
            slot.active.fetch_sub(1, Ordering::AcqRel);
            Err(e)
        }
    }
}
