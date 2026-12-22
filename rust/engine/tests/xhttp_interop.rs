use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use rcgen::CertifiedKey;
use rustls_upstream::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const UUID: &str = "4ce58870-27d3-489b-87a0-3109db4fb919";

struct ChannelIo {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    buf: Vec<u8>,
    off: usize,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl AsyncRead for ChannelIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.off < self.buf.len() {
                let rest = &self.buf[self.off..];
                let n = rest.len().min(buf.remaining());
                buf.put_slice(&rest[..n]);
                self.off += n;
                if self.off >= self.buf.len() {
                    self.buf.clear();
                    self.off = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(data)) => {
                    if data.is_empty() {
                        continue;
                    }
                    self.buf = data;
                    self.off = 0;
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for ChannelIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.tx.send(buf.to_vec()).is_err() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "xhttp server session closed",
            )));
        }
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

async fn serve_vless(mut io: ChannelIo) {
    let version = match io.read_u8().await {
        Ok(v) => v,
        Err(_) => return,
    };
    if version != 0 {
        return;
    }
    let mut uuid = [0u8; 16];
    if io.read_exact(&mut uuid).await.is_err() {
        return;
    }
    let addons = match io.read_u8().await {
        Ok(v) => v,
        Err(_) => return,
    };
    if addons > 0 {
        let mut skip = vec![0u8; addons as usize];
        if io.read_exact(&mut skip).await.is_err() {
            return;
        }
    }
    let cmd = match io.read_u8().await {
        Ok(v) => v,
        Err(_) => return,
    };
    let port = match io.read_u16().await {
        Ok(v) => v,
        Err(_) => return,
    };
    let atyp = match io.read_u8().await {
        Ok(v) => v,
        Err(_) => return,
    };
    let host = match atyp {
        1 => {
            let mut b = [0u8; 4];
            if io.read_exact(&mut b).await.is_err() {
                return;
            }
            format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
        }
        2 => {
            let len = match io.read_u8().await {
                Ok(v) => v as usize,
                Err(_) => return,
            };
            let mut d = vec![0u8; len];
            if io.read_exact(&mut d).await.is_err() {
                return;
            }
            String::from_utf8_lossy(&d).into_owned()
        }
        _ => return,
    };
    if cmd != 1 || port != 8080 || host != "example.test" {
        return;
    }
    if io.write_all(&[0, 0]).await.is_err() {
        return;
    }
    let mut buf = [0u8; 4096];
    loop {
        match io.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if io.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[derive(Clone)]
struct XSession {
    from_client: mpsc::UnboundedSender<Vec<u8>>,
}

type SessionMap = Arc<Mutex<HashMap<String, XSession>>>;

fn check_padding(x_padding: &str) -> bool {
    (100..=1000).contains(&x_padding.len())
}

fn parse_path(path: &str) -> Option<(String, Option<String>)> {
    let rest = path.strip_prefix("/xh/")?;
    let trimmed = rest.trim_end_matches('/');
    if trimmed.is_empty() {
        return Some((String::new(), None));
    }
    let mut parts = trimmed.split('/');
    let session = parts.next()?.to_string();
    let seq = parts.next().map(|s| s.to_string());
    Some((session, seq))
}

async fn start_h2_server(alpn_h2: bool, listener: TcpListener) {
    let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
    let acceptor = if alpn_h2 {
        let CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "xhttp.test".to_string(),
        ])
        .unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .unwrap();
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        Some(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
    } else {
        None
    };
    loop {
        let (sock, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => break,
        };
        let sessions = sessions.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let stream: Box<dyn singctl_engine::Stream> = if let Some(a) = acceptor {
                match a.accept(sock).await {
                    Ok(s) => Box::new(s),
                    Err(_) => return,
                }
            } else {
                Box::new(sock)
            };
            let mut conn = match h2::server::handshake(stream).await {
                Ok(c) => c,
                Err(_) => return,
            };
            while let Some(result) = conn.accept().await {
                let (request, mut respond) = match result {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let sessions = sessions.clone();
                tokio::spawn(async move {
                    let method = request.method().as_str().to_string();
                    let path = request.uri().path().to_string();
                    let query = request.uri().query().unwrap_or("").to_string();
                    let referer = request
                        .headers()
                        .get("referer")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let pad_ok = if referer.is_empty() {
                        // allow padding in query
                        query
                            .split('&')
                            .find_map(|kv| kv.strip_prefix("x_padding="))
                            .map(check_padding)
                            .unwrap_or(false)
                    } else {
                        referer
                            .split_once("x_padding=")
                            .map(|(_, v)| check_padding(v))
                            .unwrap_or(false)
                    };
                    if !pad_ok {
                        let _ = respond.send_response(
                            http::Response::builder().status(400).body(()).unwrap(),
                            true,
                        );
                        return;
                    }
                    let Some((session_id, seq)) = parse_path(&path) else {
                        let _ = respond.send_response(
                            http::Response::builder().status(404).body(()).unwrap(),
                            true,
                        );
                        return;
                    };
                    let mut body = request.into_body();
                    if method == "GET" {
                        let (to_tx, mut to_rx) = mpsc::unbounded_channel();
                        let (from_tx, from_rx) = mpsc::unbounded_channel();
                        sessions.lock().unwrap().insert(
                            session_id.clone(),
                            XSession {
                                from_client: from_tx,
                            },
                        );
                        tokio::spawn(serve_vless(ChannelIo {
                            rx: from_rx,
                            buf: Vec::new(),
                            off: 0,
                            tx: to_tx.clone(),
                        }));
                        let mut send = match respond.send_response(
                            http::Response::builder().status(200).body(()).unwrap(),
                            false,
                        ) {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                        while let Some(data) = to_rx.recv().await {
                            if h2_send_bytes(&mut send, data).await.is_err() {
                                break;
                            }
                        }
                        let _ = send.send_data(bytes::Bytes::new(), true);
                    } else if seq.as_deref() == Some("") || seq.is_some() {
                        // packet-up upload: report 200 after feeding body
                        let mut all = Vec::new();
                        while let Some(chunk) = body.data().await {
                            let Ok(chunk) = chunk else { break };
                            let _ = body.flow_control().release_capacity(chunk.len());
                            all.extend_from_slice(&chunk);
                        }
                        if let Some(s) = sessions.lock().unwrap().get(&session_id).cloned() {
                            let _ = s.from_client.send(all);
                        }
                        let _ = respond.send_response(
                            http::Response::builder().status(200).body(()).unwrap(),
                            true,
                        );
                    } else if session_id.is_empty() {
                        // stream-one: new session, one request carries both ways
                        let (to_tx, mut to_rx) = mpsc::unbounded_channel();
                        let (from_tx, from_rx) = mpsc::unbounded_channel();
                        tokio::spawn(serve_vless(ChannelIo {
                            rx: from_rx,
                            buf: Vec::new(),
                            off: 0,
                            tx: to_tx.clone(),
                        }));
                        let mut send = match respond.send_response(
                            http::Response::builder().status(200).body(()).unwrap(),
                            false,
                        ) {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                        loop {
                            tokio::select! {
                                chunk = body.data() => {
                                    match chunk {
                                        Some(Ok(data)) => {
                                            let len = data.len();
                                            let _ = body.flow_control().release_capacity(len);
                                            let _ = from_tx.send(data.to_vec());
                                        }
                                        _ => break,
                                    }
                                }
                                out = to_rx.recv() => {
                                    match out {
                                        Some(data) => {
                                            if h2_send_bytes(&mut send, data).await.is_err() {
                                                break;
                                            }
                                        }
                                        None => break,
                                    }
                                }
                            }
                        }
                        let _ = send.send_data(bytes::Bytes::new(), true);
                    } else {
                        // stream-up upload POST: feed body into session, respond 200 stream
                        let mut send = match respond.send_response(
                            http::Response::builder().status(200).body(()).unwrap(),
                            false,
                        ) {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                        let session = sessions.lock().unwrap().get(&session_id).cloned();
                        while let Some(chunk) = body.data().await {
                            let Ok(chunk) = chunk else { break };
                            let len = chunk.len();
                            let _ = body.flow_control().release_capacity(len);
                            if let Some(s) = &session {
                                let _ = s.from_client.send(chunk.to_vec());
                            }
                        }
                        let _ = send.send_data(bytes::Bytes::new(), true);
                    }
                });
            }
        });
    }
}

// A reader that preserves bytes read past headers.
struct HeadReader {
    sock: tokio::net::TcpStream,
    pending: Vec<u8>,
    off: usize,
}

impl AsyncRead for HeadReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.off < self.pending.len() {
            let rest = &self.pending[self.off..];
            let n = rest.len().min(buf.remaining());
            buf.put_slice(&rest[..n]);
            self.off += n;
            if self.off >= self.pending.len() {
                self.pending.clear();
                self.off = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.sock).poll_read(cx, buf)
    }
}

impl AsyncWrite for HeadReader {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.sock).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.sock).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.sock).poll_shutdown(cx)
    }
}

async fn start_http1_server(listener: TcpListener) {
    let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
    loop {
        let (mut sock, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => break,
        };
        let sessions = sessions.clone();
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            let end = loop {
                let n = match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            };
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let leftover = buf[end + 4..].to_vec();
            let mut lines = head.lines();
            let first = lines.next().unwrap_or("");
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            let mut referer = String::new();
            let mut content_length = 0usize;
            let mut chunked = false;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim().to_ascii_lowercase();
                    let v = v.trim();
                    if k == "referer" {
                        referer = v.to_string();
                    } else if k == "content-length" {
                        content_length = v.parse().unwrap_or(0);
                    } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked")
                    {
                        chunked = true;
                    }
                }
            }
            let pad_ok = referer
                .split_once("x_padding=")
                .map(|(_, v)| check_padding(v))
                .unwrap_or(false);
            if !pad_ok {
                let _ = sock
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return;
            }
            let Some((session_id, seq)) = parse_path(&path) else {
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return;
            };
            let mut reader = HeadReader {
                sock,
                pending: leftover,
                off: 0,
            };
            if method == "GET" {
                let (to_tx, mut to_rx) = mpsc::unbounded_channel();
                let (from_tx, from_rx) = mpsc::unbounded_channel();
                sessions.lock().unwrap().insert(
                    session_id,
                    XSession {
                        from_client: from_tx,
                    },
                );
                tokio::spawn(serve_vless(ChannelIo {
                    rx: from_rx,
                    buf: Vec::new(),
                    off: 0,
                    tx: to_tx.clone(),
                }));
                if reader.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.is_err() {
                    return;
                }
                let _ = reader.flush().await;
                while let Some(data) = to_rx.recv().await {
                    if reader.write_all(&data).await.is_err() {
                        break;
                    }
                    let _ = reader.flush().await;
                }
            } else if session_id.is_empty() {
                // stream-one
                let (to_tx, mut to_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let (from_tx, from_rx) = mpsc::unbounded_channel();
                tokio::spawn(serve_vless(ChannelIo {
                    rx: from_rx,
                    buf: Vec::new(),
                    off: 0,
                    tx: to_tx.clone(),
                }));
                let (mut r_half, mut w_half) = tokio::io::split(reader);
                if w_half
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = w_half.flush().await;
                let down = tokio::spawn(async move {
                    while let Some(data) = to_rx.recv().await {
                        let head = format!("{:x}\r\n", data.len());
                        if w_half.write_all(head.as_bytes()).await.is_err()
                            || w_half.write_all(&data).await.is_err()
                            || w_half.write_all(b"\r\n").await.is_err()
                        {
                            break;
                        }
                        let _ = w_half.flush().await;
                    }
                    let _ = w_half.write_all(b"0\r\n\r\n").await;
                    let _ = w_half.flush().await;
                });
                // decode chunked request body
                loop {
                    let mut line = Vec::new();
                    loop {
                        let mut b = [0u8; 1];
                        match r_half.read(&mut b).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                line.push(b[0]);
                                if line.ends_with(b"\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    if line.is_empty() {
                        break;
                    }
                    let s = String::from_utf8_lossy(&line);
                    let size = usize::from_str_radix(s.trim().split(';').next().unwrap_or(""), 16)
                        .unwrap_or(0);
                    if size == 0 {
                        break;
                    }
                    let mut data = vec![0u8; size];
                    if r_half.read_exact(&mut data).await.is_err() {
                        break;
                    }
                    let mut crlf = [0u8; 2];
                    let _ = r_half.read_exact(&mut crlf).await;
                    if from_tx.send(data).is_err() {
                        break;
                    }
                }
                let _ = down.await;
            } else if seq.is_some() {
                // packet-up POST with Content-Length
                let mut data = vec![0u8; content_length];
                if !data.is_empty() && reader.read_exact(&mut data).await.is_err() {
                    return;
                }
                if let Some(s) = sessions.lock().unwrap().get(&session_id).cloned() {
                    let _ = s.from_client.send(data);
                }
                let _ = reader
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
                let _ = reader.flush().await;
            } else {
                // stream-up upload POST with chunked body
                if reader
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = reader.flush().await;
                if !chunked {
                    return;
                }
                let session = sessions.lock().unwrap().get(&session_id).cloned();
                loop {
                    let mut line = Vec::new();
                    loop {
                        let mut b = [0u8; 1];
                        match reader.read(&mut b).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                line.push(b[0]);
                                if line.ends_with(b"\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    if line.is_empty() {
                        break;
                    }
                    let s = String::from_utf8_lossy(&line);
                    let size = usize::from_str_radix(s.trim().split(';').next().unwrap_or(""), 16)
                        .unwrap_or(0);
                    if size == 0 {
                        break;
                    }
                    let mut data = vec![0u8; size];
                    if reader.read_exact(&mut data).await.is_err() {
                        break;
                    }
                    let mut crlf = [0u8; 2];
                    let _ = reader.read_exact(&mut crlf).await;
                    if let Some(sess) = &session {
                        let _ = sess.from_client.send(data);
                    }
                }
            }
        });
    }
}

async fn h2_send_bytes(send: &mut h2::SendStream<bytes::Bytes>, data: Vec<u8>) -> io::Result<()> {
    let mut data = bytes::Bytes::from(data);
    while !data.is_empty() {
        let cap = send.capacity();
        if cap == 0 {
            send.reserve_capacity(16 * 1024);
            match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()));
                }
                None => return Err(io::Error::new(io::ErrorKind::BrokenPipe, "h2 closed")),
            }
        }
        let n = cap.min(data.len());
        let chunk = data.split_to(n);
        send.send_data(chunk, false)
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
    }
    Ok(())
}

#[tokio::test]
async fn xhttp_http1_all_modes_interop() {
    for mode in ["packet-up", "stream-one", "stream-up"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(start_http1_server(listener));
        let link = format!("vless://{UUID}@127.0.0.1:{port}?type=xhttp&path=%2Fxh&mode={mode}#x");
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            singctl_engine::connect(&link, "example.test", 8080),
        )
        .await
        .unwrap_or_else(|_| panic!("http1 xhttp connect timeout mode={mode}"))
        .unwrap_or_else(|e| panic!("http1 xhttp connect failed mode={mode}: {e}"));
        stream.write_all(b"hello-xhttp").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = vec![0u8; 11];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_exact(&mut got),
        )
        .await
        .unwrap_or_else(|_| panic!("http1 xhttp read timeout mode={mode}"))
        .unwrap();
        assert_eq!(&got, b"hello-xhttp", "mode={mode}");
        drop(stream);
        handle.abort();
    }
}

#[tokio::test]
async fn xhttp_http2_all_modes_interop() {
    for mode in ["packet-up", "stream-one", "stream-up"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(start_h2_server(true, listener));
        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?type=xhttp&path=%2Fxh&mode={mode}&security=tls&sni=localhost&alpn=h2&allowInsecure=1#x"
        );
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            singctl_engine::connect(&link, "example.test", 8080),
        )
        .await
        .unwrap_or_else(|_| panic!("h2 xhttp connect timeout mode={mode}"))
        .unwrap_or_else(|e| panic!("h2 xhttp connect failed mode={mode}: {e}"));
        stream.write_all(b"hello-xhttp").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = vec![0u8; 11];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_exact(&mut got),
        )
        .await
        .unwrap_or_else(|_| panic!("h2 xhttp read timeout mode={mode}"))
        .unwrap();
        assert_eq!(&got, b"hello-xhttp", "mode={mode}");
        drop(stream);
        handle.abort();
    }
}

#[test]
fn xhttp_settings_fail_closed_for_unsupported_placements() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let link = format!(
        "vless://{UUID}@127.0.0.1:{port}?type=xhttp&path=%2Fxh&extra=%7B%22uplinkDataPlacement%22%3A%22header%22%7D#x"
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(singctl_engine::connect(&link, "example.test", 80))
        .err()
        .expect("unsupported placement must fail");
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}
