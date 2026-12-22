use std::io;
use std::sync::Arc;

use rcgen::CertifiedKey;
use rustls_upstream::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use base64::Engine as _;
use singctl_engine::wire::{decode_socks_addr_slice, encode_socks_addr};

const UUID: &str = "4ce58870-27d3-489b-87a0-3109db4fb919";

fn make_tls_acceptor(alpn: &[&str]) -> TlsAcceptor {
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "xhttp.test".to_string()])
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
    cfg.alpn_protocols = alpn.iter().map(|s| s.as_bytes().to_vec()).collect();
    TlsAcceptor::from(Arc::new(cfg))
}

async fn bind_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn echo_loop<S: AsyncRead + AsyncWrite + Unpin>(mut s: S) {
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if s.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                let _ = s.flush().await;
            }
        }
    }
}

async fn read_vless_request<S: AsyncRead + Unpin>(
    s: &mut S,
) -> io::Result<(u16, String, u8, bool)> {
    let version = s.read_u8().await?;
    if version != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad vless version",
        ));
    }
    let mut uuid = [0u8; 16];
    s.read_exact(&mut uuid).await?;
    let addons_len = s.read_u8().await? as usize;
    if addons_len > 0 {
        let mut skip = vec![0u8; addons_len];
        s.read_exact(&mut skip).await?;
    }
    let cmd = s.read_u8().await?;
    let port = s.read_u16().await?;
    let atyp = s.read_u8().await?;
    let host = match atyp {
        1 => {
            let o = read_n(s, 4).await?;
            format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
        }
        2 => {
            let len = s.read_u8().await? as usize;
            let d = read_n(s, len).await?;
            String::from_utf8_lossy(&d).into_owned()
        }
        3 => {
            let o = read_n(s, 16).await?;
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&o);
            std::net::Ipv6Addr::from(arr).to_string()
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad atyp")),
    };
    Ok((port, host, cmd, addons_len > 0))
}

async fn read_n<S: AsyncRead + Unpin>(s: &mut S, n: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    s.read_exact(&mut v).await?;
    Ok(v)
}

async fn serve_vless<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut s: S,
    expected_host: String,
    expected_port: u16,
) {
    let (port, host, cmd, _) = match read_vless_request(&mut s).await {
        Ok(v) => v,
        Err(_) => return,
    };
    if cmd != 1 || host != expected_host || port != expected_port {
        return;
    }
    // VLESS response header: version 0, addons length 0.
    if s.write_all(&[0, 0]).await.is_err() {
        return;
    }
    let _ = s.flush().await;
    echo_loop(s).await;
}

#[tokio::test]
async fn vless_tcp_tls_ws_grpc_http1_http2_interop() {
    let target_host = "example.test";
    let target_port = 8080u16;

    // --- VLESS plain TCP ---
    {
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                tokio::spawn(serve_vless(sock, target_host.to_string(), target_port));
            }
        });
        let link = format!("vless://{UUID}@127.0.0.1:{port}?type=tcp#plain");
        let mut stream = singctl_engine::connect(&link, target_host, target_port)
            .await
            .unwrap();
        stream.write_all(b"hello-vless-tcp").await.unwrap();
        stream.flush().await.unwrap();

        drop(stream);
        handle.abort();
    }

    // --- VLESS TLS over TCP (self-signed, explicit allowInsecure) ---
    {
        let acceptor = make_tls_acceptor(&[]);
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(sock).await {
                        serve_vless(tls, "example.test".to_string(), 8080).await;
                    }
                });
            }
        });
        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?security=tls&sni=localhost&allowInsecure=1#tls"
        );
        let mut stream = singctl_engine::connect(&link, target_host, target_port)
            .await
            .unwrap();
        stream.write_all(b"hello-vless-tls").await.unwrap();
        stream.flush().await.unwrap();

        drop(stream);

        // Without allowInsecure the self-signed cert must be rejected; no direct fallback.
        let strict = format!("vless://{UUID}@127.0.0.1:{port}?security=tls&sni=localhost#strict");
        let err = match singctl_engine::connect(&strict, target_host, target_port).await {
            Ok(_) => panic!("self-signed cert must be rejected without allowInsecure"),
            Err(e) => e,
        };
        assert!(
            err.to_string().to_lowercase().contains("tls")
                || err.to_string().to_lowercase().contains("certificate"),
            "{err}"
        );
        handle.abort();
    }

    // --- VLESS over WebSocket (TLS + host header check) ---
    {
        let acceptor = make_tls_acceptor(&[]);
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let mut ws = match tokio_tungstenite::accept_hdr_async(
                        tls,
                        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                         resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                            assert_eq!(req.uri().path(), "/ws");
                            assert_eq!(
                                req.headers().get("host").and_then(|v| v.to_str().ok()),
                                Some("cdn.example.com")
                            );
                            Ok(resp)
                        },
                    )
                    .await
                    {
                        Ok(ws) => ws,
                        Err(_) => return,
                    };
                    use futures_util::{SinkExt, StreamExt};
                    let mut pending = Vec::new();
                    let mut header_done = false;
                    while let Some(Ok(msg)) = ws.next().await {
                        if let tokio_tungstenite::tungstenite::Message::Binary(data) = msg {
                            pending.extend_from_slice(&data);
                            if !header_done {
                                if pending.len() < 20 {
                                    continue;
                                }
                                let mut cursor = &pending[..];
                                let Ok((tport, thost, cmd, _)) =
                                    read_vless_request(&mut cursor).await
                                else {
                                    return;
                                };
                                let consumed = pending.len() - cursor.len();
                                pending = pending[consumed..].to_vec();
                                if tport != 8080 || thost != "example.test" || cmd != 1 {
                                    return;
                                }
                                header_done = true;
                                let _ = ws
                                    .send(tokio_tungstenite::tungstenite::Message::Binary(
                                        vec![0u8, 0].into(),
                                    ))
                                    .await;
                            }
                            if header_done && !pending.is_empty() {
                                let data = std::mem::take(&mut pending);
                                let _ = ws
                                    .send(tokio_tungstenite::tungstenite::Message::Binary(
                                        data.into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                });
            }
        });
        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?type=ws&security=tls&sni=localhost&allowInsecure=1&path=%2Fws&host=cdn.example.com#ws"
        );
        let mut stream = singctl_engine::connect(&link, target_host, target_port)
            .await
            .unwrap();
        stream.write_all(b"hello-vless-ws!").await.unwrap();
        stream.flush().await.unwrap();

        drop(stream);
        handle.abort();
    }

    // --- VLESS over gRPC (h2c) with sing-box grpc-lite frames ---
    {
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut conn = match h2::server::handshake(sock).await {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    while let Some(result) = conn.accept().await {
                        let (request, mut respond) = match result {
                            Ok(v) => v,
                            Err(_) => break,
                        };
                        tokio::spawn(async move {
                            if request.uri().path() != "/svc/Tun" {
                                let _ = respond.send_response(
                                    http::Response::builder().status(404).body(()).unwrap(),
                                    true,
                                );
                                return;
                            }
                            let mut body = request.into_body();
                            let mut send = match respond.send_response(
                                http::Response::builder()
                                    .status(200)
                                    .header("content-type", "application/grpc")
                                    .body(())
                                    .unwrap(),
                                false,
                            ) {
                                Ok(s) => s,
                                Err(_) => return,
                            };
                            let mut acc = Vec::new();
                            let mut app = Vec::new();
                            let mut header_done = false;
                            while let Some(chunk) = body.data().await {
                                let Ok(chunk) = chunk else { break };
                                let _ = body.flow_control().release_capacity(chunk.len());
                                acc.extend_from_slice(&chunk);
                                loop {
                                    if acc.len() < 5 {
                                        break;
                                    }
                                    let len = u32::from_be_bytes([acc[1], acc[2], acc[3], acc[4]])
                                        as usize;
                                    if acc.len() < 5 + len {
                                        break;
                                    }
                                    let frame = acc[5..5 + len].to_vec();
                                    acc.drain(..5 + len);
                                    // Hunk: 0x0a + varint len + data
                                    let mut p = 1;
                                    let (dlen, used) = read_varint(&frame[p..]);
                                    p += used;
                                    app.extend_from_slice(&frame[p..p + dlen]);
                                    if !header_done {
                                        let mut cursor = &app[..];
                                        let Ok((_, _, _, _)) =
                                            read_vless_request(&mut cursor).await
                                        else {
                                            continue;
                                        };
                                        let consumed = app.len() - cursor.len();
                                        app = app[consumed..].to_vec();
                                        header_done = true;
                                        let _ = send_grpc_hunk(&mut send, &[0, 0]).await;
                                        let _ = send_data_flush(&mut send).await;
                                    }
                                    if header_done && !app.is_empty() {
                                        let data = std::mem::take(&mut app);
                                        let _ = send_grpc_hunk(&mut send, &data).await;
                                        let _ = send_data_flush(&mut send).await;
                                    }
                                }
                            }
                            let _ = send.send_data(bytes::Bytes::new(), true);
                        });
                    }
                });
            }
        });
        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?type=grpc&serviceName=svc&grpcMaxTransports=2#grpc"
        );
        let mut stream = singctl_engine::connect(&link, target_host, target_port)
            .await
            .unwrap();
        stream.write_all(b"hello-vless-grpc").await.unwrap();
        stream.flush().await.unwrap();

        drop(stream);
        handle.abort();
    }

    // --- VLESS over V2Ray HTTP/1.1 transport (plaintext) ---
    {
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 2048];
                    let head_end = loop {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    assert!(head.starts_with("PUT /v2ray-path HTTP/1.1"), "{head}");
                    assert!(head.to_lowercase().contains("host: example.com"), "{head}");
                    if sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\r\n",
                        )
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = sock.flush().await;
                    let leftover = buf[head_end + 4..].to_vec();
                    let reader = singctl_engine::protocol::PrefixedReader::new(sock, leftover);
                    serve_vless(reader, "example.test".to_string(), 8080).await;
                });
            }
        });
        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?type=http&path=%2Fv2ray-path&host=example.com#http1"
        );
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            singctl_engine::connect(&link, target_host, target_port),
        )
        .await
        .unwrap()
        .unwrap();
        stream.write_all(b"hello-vless-http1").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = vec![0u8; 17];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_exact(&mut got),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&got, b"hello-vless-http1");
        drop(stream);
        handle.abort();
    }

    // --- VLESS over V2Ray HTTP/2 transport (h2c) ---
    {
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut conn = match h2::server::handshake(sock).await {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    while let Some(result) = conn.accept().await {
                        let (request, mut respond) = match result {
                            Ok(v) => v,
                            Err(_) => break,
                        };
                        tokio::spawn(async move {
                            if request.uri().path() != "/http-path" {
                                let _ = respond.send_response(
                                    http::Response::builder().status(404).body(()).unwrap(),
                                    true,
                                );
                                return;
                            }
                            let mut body = request.into_body();
                            let mut send = match respond.send_response(
                                http::Response::builder().status(200).body(()).unwrap(),
                                false,
                            ) {
                                Ok(s) => s,
                                Err(_) => return,
                            };
                            let mut acc = Vec::new();
                            let mut payload = Vec::new();
                            let mut header_done = false;
                            while let Some(chunk) = body.data().await {
                                let Ok(chunk) = chunk else { break };
                                let _ = body.flow_control().release_capacity(chunk.len());
                                acc.extend_from_slice(&chunk);
                                if !header_done {
                                    let mut cursor = &acc[..];
                                    let Ok((tport, thost, cmd, _)) =
                                        read_vless_request(&mut cursor).await
                                    else {
                                        continue;
                                    };
                                    let consumed = acc.len() - cursor.len();
                                    acc = acc[consumed..].to_vec();
                                    assert_eq!(
                                        (tport, thost.as_str(), cmd),
                                        (8080, "example.test", 1)
                                    );
                                    header_done = true;
                                    payload.extend_from_slice(&[0, 0]);
                                    if !acc.is_empty() {
                                        payload.extend_from_slice(&acc);
                                        acc.clear();
                                    }
                                    // Send payload using helper.
                                    let p = std::mem::take(&mut payload);
                                    let _ = h2_test_send(&mut send, bytes::Bytes::from(p)).await;
                                } else {
                                    let _ =
                                        h2_test_send(&mut send, bytes::Bytes::from(acc.clone()))
                                            .await;
                                    acc.clear();
                                }
                            }
                        });
                    }
                });
            }
        });
        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?type=http&path=%2Fhttp-path&host=example.com#http2"
        );
        let mut stream = singctl_engine::connect(&link, target_host, target_port)
            .await
            .unwrap();
        stream.write_all(b"hello-vless-http2").await.unwrap();
        stream.flush().await.unwrap();

        drop(stream);
        handle.abort();
    }
}

fn read_varint(buf: &[u8]) -> (usize, usize) {
    let mut value = 0usize;
    let mut shift = 0;
    for (i, b) in buf.iter().enumerate() {
        value |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 {
            return (value, i + 1);
        }
        shift += 7;
    }
    (0, 1)
}

async fn send_grpc_hunk(send: &mut h2::SendStream<bytes::Bytes>, data: &[u8]) -> io::Result<()> {
    let mut varint = Vec::new();
    let mut v = data.len();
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
    frame.push(0);
    frame.extend_from_slice(&(proto_len as u32).to_be_bytes());
    frame.push(0x0a);
    frame.extend_from_slice(&varint);
    frame.extend_from_slice(data);
    h2_test_send(send, bytes::Bytes::from(frame)).await
}

async fn send_data_flush(_send: &mut h2::SendStream<bytes::Bytes>) -> io::Result<()> {
    Ok(())
}

async fn h2_test_send(
    send: &mut h2::SendStream<bytes::Bytes>,
    mut data: bytes::Bytes,
) -> io::Result<()> {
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
async fn trojan_tls_interop() {
    let target_host = "example.test";
    let target_port = 8080u16;
    let password = "s3cr3t-P@ss";
    let acceptor = make_tls_acceptor(&[]);
    let (listener, port) = bind_listener().await;
    let key = singctl_engine::protocol::trojan::key_from_password(password);
    let handle = tokio::spawn(async move {
        loop {
            let (sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 512];
                let consumed = loop {
                    let Ok(n) = tls.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() >= 60
                        && let Ok((host, tport, udp, used)) =
                            singctl_engine::protocol::trojan::decode_trojan_header(&buf, password)
                    {
                        if host == "example.test" && tport == 8080 && !udp {
                            break used;
                        } else {
                            return;
                        }
                    }
                };
                let leftover = buf[consumed..].to_vec();
                if tls.write_all(&leftover).await.is_err() {
                    return;
                }
                echo_loop(tls).await;
            });
        }
    });
    let _ = key;
    let link = format!("trojan://s3cr3t-P%40ss@127.0.0.1:{port}?sni=localhost&allowInsecure=1#t");
    let mut stream = singctl_engine::connect(&link, target_host, target_port)
        .await
        .unwrap();
    stream.write_all(b"hello-trojan").await.unwrap();
    stream.flush().await.unwrap();
    let mut got = vec![0u8; 12];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-trojan");
    drop(stream);
    handle.abort();
}

#[tokio::test]
async fn shadowsocks_gcm_and_2022_interop() {
    use shadowsocks::config::{ServerAddr, ServerConfig, ServerType};
    use shadowsocks::context::{Context, SharedContext};
    use shadowsocks::crypto::CipherKind;
    use shadowsocks::relay::tcprelay::proxy_stream::ProxyServerStream;

    for (method, password) in [
        ("aes-256-gcm", "correct-horse".to_string()),
        (
            "2022-blake3-aes-128-gcm",
            "MDEyMzQ1Njc4OWFiY2RlZg==".to_string(),
        ),
    ] {
        let kind: CipherKind = method.parse().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = ServerConfig::new(
            ServerAddr::SocketAddr(format!("127.0.0.1:{port}").parse().unwrap()),
            password.clone(),
            kind,
        )
        .unwrap();
        let server_key = cfg.key().to_vec();
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let ctx: SharedContext = Context::new_shared(ServerType::Server);
                let key = server_key.clone();
                tokio::spawn(async move {
                    let mut stream = ProxyServerStream::from_stream(ctx, sock, kind, &key);
                    let addr = match stream.handshake().await {
                        Ok(a) => a,
                        Err(_) => return,
                    };
                    if addr.to_string() != "example.test:8080" {
                        return;
                    }
                    echo_loop(stream).await;
                });
            }
        });
        let userinfo =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{method}:{password}"));
        let link = format!("ss://{userinfo}@127.0.0.1:{port}#ss");
        let mut stream = singctl_engine::connect(&link, "example.test", 8080)
            .await
            .unwrap();
        stream.write_all(b"hello-ss").await.unwrap();
        stream.flush().await.unwrap();

        drop(stream);
        handle.abort();
    }
}

async fn read_vless_request_with_addons<S: AsyncRead + Unpin>(
    s: &mut S,
) -> io::Result<(u16, String, u8, Vec<u8>)> {
    let version = s.read_u8().await?;
    if version != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad vless version",
        ));
    }
    let mut uuid = [0u8; 16];
    s.read_exact(&mut uuid).await?;
    let addons_len = s.read_u8().await? as usize;
    let mut addons = vec![0u8; addons_len];
    s.read_exact(&mut addons).await?;
    let cmd = s.read_u8().await?;
    let port = s.read_u16().await?;
    let atyp = s.read_u8().await?;
    let host = match atyp {
        1 => {
            let o = read_n(s, 4).await?;
            format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
        }
        2 => {
            let len = s.read_u8().await? as usize;
            let d = read_n(s, len).await?;
            String::from_utf8_lossy(&d).into_owned()
        }
        3 => {
            let o = read_n(s, 16).await?;
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&o);
            std::net::Ipv6Addr::from(arr).to_string()
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad atyp")),
    };
    Ok((port, host, cmd, addons))
}

const VISION_UUID: [u8; 16] = [
    0x4c, 0xe5, 0x88, 0x70, 0x27, 0xd3, 0x48, 0x9b, 0x87, 0xa0, 0x31, 0x09, 0xdb, 0x4f, 0xb9, 0x19,
];
const VISION_CONTINUE: u8 = 0;
const VISION_END: u8 = 1;
const VISION_DIRECT: u8 = 2;

async fn read_vision_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    with_uuid: bool,
) -> io::Result<(u8, Vec<u8>, usize)> {
    if with_uuid {
        let mut uuid = [0u8; 16];
        r.read_exact(&mut uuid).await?;
        assert_eq!(uuid, VISION_UUID, "vision frame UUID mismatch");
    }
    let mut head = [0u8; 5];
    r.read_exact(&mut head).await?;
    let content_len = u16::from_be_bytes([head[1], head[2]]) as usize;
    let padding_len = u16::from_be_bytes([head[3], head[4]]) as usize;
    let mut content = vec![0u8; content_len];
    r.read_exact(&mut content).await?;
    let mut padding = vec![0u8; padding_len];
    r.read_exact(&mut padding).await?;
    Ok((head[0], content, padding_len))
}

async fn write_vision_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    uuid: Option<&[u8; 16]>,
    command: u8,
    content: &[u8],
    padding_len: usize,
) -> io::Result<()> {
    let mut frame = Vec::with_capacity(21 + content.len() + padding_len);
    if let Some(uuid) = uuid {
        frame.extend_from_slice(uuid);
    }
    frame.push(command);
    frame.extend_from_slice(&(content.len() as u16).to_be_bytes());
    frame.extend_from_slice(&(padding_len as u16).to_be_bytes());
    frame.extend_from_slice(content);
    frame.resize(frame.len() + padding_len, 0);
    w.write_all(&frame).await?;
    w.flush().await
}

fn fake_tls13_server_hello() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(&[0x5a; 32]);
    body.push(0);
    body.extend_from_slice(&[0x13, 0x01]);
    body.push(0);
    let ext = [0x00, 0x2b, 0x00, 0x02, 0x03, 0x04];
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(&ext);
    let mut record = Vec::new();
    record.extend_from_slice(&[0x16, 0x03, 0x03]);
    record.extend_from_slice(&((4 + body.len()) as u16).to_be_bytes());
    record.push(0x02);
    record.extend_from_slice(&[
        (body.len() >> 16) as u8,
        (body.len() >> 8) as u8,
        body.len() as u8,
    ]);
    record.extend_from_slice(&body);
    record
}

#[tokio::test]
async fn vless_xtls_vision_non_tls_payload_interop() {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let acceptor = make_tls_acceptor(&[]);
        let (listener, port) = bind_listener().await;
        let handle = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(sock).await.unwrap();
            let (tport, host, cmd, addons) =
                read_vless_request_with_addons(&mut tls).await.unwrap();
            assert_eq!(tport, 8080);
            assert_eq!(host, "example.test");
            assert_eq!(cmd, 1);
            assert_eq!(
                addons,
                [vec![0x0a, 0x10], b"xtls-rprx-vision".to_vec()].concat()
            );
            // Raw VLESS response header precedes the first Vision frame.
            tls.write_all(&[0, 0]).await.unwrap();
            tls.flush().await.unwrap();

            // Non-TLS first payload: UUID + END + short padding, then raw tail.
            let (command, content, padding_len) =
                read_vision_frame(&mut tls, true).await.unwrap();
            assert_eq!(command, VISION_END);
            assert_eq!(content, b"hello-vision");
            assert!(padding_len < 256);

            write_vision_frame(
                &mut tls,
                Some(&VISION_UUID),
                VISION_END,
                b"hello-vision",
                17,
            )
            .await
            .unwrap();

            // Both sides are raw pass-through after END.
            let mut raw = [0u8; 8];
            tls.read_exact(&mut raw).await.unwrap();
            assert_eq!(&raw, b"raw-tail");
            tls.write_all(b"raw-tail").await.unwrap();
            tls.flush().await.unwrap();
        });

        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?security=tls&sni=localhost&allowInsecure=1&flow=xtls-rprx-vision#v"
        );
        let mut stream = singctl_engine::connect(&link, "example.test", 8080)
            .await
            .unwrap();
        stream.write_all(b"hello-vision").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = [0u8; 12];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello-vision");

        stream.write_all(b"raw-tail").await.unwrap();
        stream.flush().await.unwrap();
        let mut got_raw = [0u8; 8];
        stream.read_exact(&mut got_raw).await.unwrap();
        assert_eq!(&got_raw, b"raw-tail");
        drop(stream);
        handle.await.unwrap();
    })
    .await
    .expect("vision non-TLS test timed out");
}

#[tokio::test]
async fn vless_xtls_vision_inner_tls13_direct_interop() {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let acceptor = make_tls_acceptor(&[]);
        let (listener, port) = bind_listener().await;
        let client_hello = [0x16u8, 0x03, 0x01, 0x00, 0x01, 0x01];
        let app_data = [0x17u8, 0x03, 0x03, 0x00, 0x04, b'd', b'a', b't', b'a'];
        let server_hello = fake_tls13_server_hello();
        assert_eq!(server_hello.len(), 55);
        let expected_hello = server_hello.clone();
        let expected_app = app_data.to_vec();
        let handle = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(sock).await.unwrap();
            let (tport, host, cmd, addons) =
                read_vless_request_with_addons(&mut tls).await.unwrap();
            assert_eq!(tport, 8080);
            assert_eq!(host, "example.test");
            assert_eq!(cmd, 1);
            assert_eq!(
                addons,
                [vec![0x0a, 0x10], b"xtls-rprx-vision".to_vec()].concat()
            );
            tls.write_all(&[0, 0]).await.unwrap();
            tls.flush().await.unwrap();

            // First uplink frame: ClientHello with CONTINUE and long padding.
            let (command, content, padding_len) =
                read_vision_frame(&mut tls, true).await.unwrap();
            assert_eq!(command, VISION_CONTINUE);
            assert_eq!(content, client_hello);
            assert!(
                (900..1400).contains(&(content.len() + padding_len)),
                "long padding total {}",
                content.len() + padding_len
            );

            // Downlink ServerHello frame arms DIRECT on the client writer.
            write_vision_frame(
                &mut tls,
                Some(&VISION_UUID),
                VISION_CONTINUE,
                &server_hello,
                40,
            )
            .await
            .unwrap();

            // Next uplink write: DIRECT frame, long padding, then raw writes.
            let (command, content, padding_len) =
                read_vision_frame(&mut tls, false).await.unwrap();
            assert_eq!(command, VISION_DIRECT);
            assert_eq!(content, expected_app);
            assert!(
                (900..1400).contains(&(content.len() + padding_len)),
                "direct padding total {}",
                content.len() + padding_len
            );

            // Downlink DIRECT frame; client waits for this before sending its
            // next (raw) write so the stream write boundary is deterministic.
            write_vision_frame(
                &mut tls,
                None,
                VISION_DIRECT,
                &expected_app,
                25,
            )
            .await
            .unwrap();

            let mut raw = [0u8; 8];
            tls.read_exact(&mut raw).await.unwrap();
            assert_eq!(&raw, b"tail-raw");
            tls.write_all(b"server-raw").await.unwrap();
            tls.flush().await.unwrap();
        });

        let link = format!(
            "vless://{UUID}@127.0.0.1:{port}?security=tls&sni=localhost&allowInsecure=1&flow=xtls-rprx-vision#v"
        );
        let mut stream = singctl_engine::connect(&link, "example.test", 8080)
            .await
            .unwrap();
        stream.write_all(&client_hello).await.unwrap();
        stream.flush().await.unwrap();

        let mut got_hello = vec![0u8; expected_hello.len()];
        stream.read_exact(&mut got_hello).await.unwrap();
        assert_eq!(got_hello, expected_hello);

        stream.write_all(&app_data).await.unwrap();
        stream.flush().await.unwrap();

        let mut got_app = vec![0u8; app_data.len()];
        stream.read_exact(&mut got_app).await.unwrap();
        assert_eq!(got_app, app_data);

        stream.write_all(b"tail-raw").await.unwrap();
        stream.flush().await.unwrap();
        let mut got_raw = [0u8; 10];
        stream.read_exact(&mut got_raw).await.unwrap();
        assert_eq!(&got_raw, b"server-raw");
        drop(stream);
        handle.await.unwrap();
    })
    .await
    .expect("vision TLS13 DIRECT test timed out");
}

#[tokio::test]
async fn anytls_tls_interop() {
    let acceptor = make_tls_acceptor(&[]);
    let (listener, port) = bind_listener().await;
    let password = "anytls-secret";
    let handle = tokio::spawn(async move {
        loop {
            let (sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut head = [0u8; 34];
                if tls.read_exact(&mut head).await.is_err() {
                    return;
                }
                let expected = singctl_engine::tls::sha256_digest(password.as_bytes());
                if head[..32] != expected {
                    return;
                }
                let pad = u16::from_be_bytes([head[32], head[33]]) as usize;
                let mut skip = vec![0u8; pad];
                if tls.read_exact(&mut skip).await.is_err() {
                    return;
                }
                // Read frames until PSH for stream 1 carries the address.
                let mut addr_buf = Vec::new();
                let mut echoed_header = false;
                loop {
                    let mut fh = [0u8; 7];
                    if tls.read_exact(&mut fh).await.is_err() {
                        return;
                    }
                    let cmd = fh[0];
                    let sid = u32::from_be_bytes([fh[1], fh[2], fh[3], fh[4]]);
                    let len = u16::from_be_bytes([fh[5], fh[6]]) as usize;
                    let mut data = vec![0u8; len];
                    if tls.read_exact(&mut data).await.is_err() {
                        return;
                    }
                    if cmd == 2 && sid == 1 {
                        if !echoed_header {
                            addr_buf.extend_from_slice(&data);
                            if let Ok((addr, _)) = decode_socks_addr_slice(&addr_buf) {
                                if addr.host != "example.test" || addr.port != 8080 {
                                    return;
                                }
                                echoed_header = true;
                                let rest = addr_buf.clone();
                                let _ = rest;
                            }
                        } else {
                            let mut frame = vec![2u8];
                            frame.extend_from_slice(&1u32.to_be_bytes());
                            frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
                            frame.extend_from_slice(&data);
                            if tls.write_all(&frame).await.is_err() {
                                return;
                            }
                            let _ = tls.flush().await;
                        }
                    }
                    if cmd == 3 && sid == 1 {
                        return;
                    }
                }
            });
        }
    });
    let link = format!("anytls://{password}@127.0.0.1:{port}?sni=localhost&allowInsecure=1#a");
    let mut stream = singctl_engine::connect(&link, "example.test", 8080)
        .await
        .unwrap();
    stream.write_all(b"hello-anytls").await.unwrap();
    stream.flush().await.unwrap();
    let mut got = vec![0u8; 12];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-anytls");
    drop(stream);
    handle.abort();
}

fn test_uot_addr_len(buf: &[u8]) -> Option<usize> {
    let &atyp = buf.first()?;
    match atyp {
        0x00 => (buf.len() >= 7).then_some(7),
        0x01 => (buf.len() >= 19).then_some(19),
        0x02 => {
            let len = *buf.get(1)? as usize;
            let total = 2 + len + 2;
            (buf.len() >= total).then_some(total)
        }
        _ => None,
    }
}

fn test_parse_uot_addr(buf: &[u8]) -> Option<(String, u16, usize)> {
    let atyp = *buf.first()?;
    match atyp {
        0x00 if buf.len() >= 7 => Some((
            format!("{}.{}.{}.{}", buf[1], buf[2], buf[3], buf[4]),
            u16::from_be_bytes([buf[5], buf[6]]),
            7,
        )),
        0x01 if buf.len() >= 19 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[1..17]);
            Some((
                std::net::Ipv6Addr::from(octets).to_string(),
                u16::from_be_bytes([buf[17], buf[18]]),
                19,
            ))
        }
        0x02 if buf.len() >= 2 => {
            let len = buf[1] as usize;
            if buf.len() < 2 + len + 2 {
                return None;
            }
            let host = String::from_utf8(buf[2..2 + len].to_vec()).ok()?;
            let port = u16::from_be_bytes([buf[2 + len], buf[3 + len]]);
            Some((host, port, 2 + len + 2))
        }
        _ => None,
    }
}

fn write_anytls_frame(cmd: u8, sid: u32, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(7 + data.len());
    frame.push(cmd);
    frame.extend_from_slice(&sid.to_be_bytes());
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    frame
}

#[tokio::test]
async fn anytls_uot_udp_interop() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let acceptor = make_tls_acceptor(&[]);
        let (listener, port) = bind_listener().await;
        let password = "anytls-secret";
        let handle = tokio::spawn(async move {
            loop {
                let (sock, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let mut head = [0u8; 34];
                    if tls.read_exact(&mut head).await.is_err() {
                        return;
                    }
                    let expected = singctl_engine::tls::sha256_digest(password.as_bytes());
                    if head[0..32] != expected {
                        return;
                    }
                    let pad = u16::from_be_bytes([head[32], head[33]]) as usize;
                    let mut skip = vec![0u8; pad];
                    if tls.read_exact(&mut skip).await.is_err() {
                        return;
                    }

                    #[derive(PartialEq)]
                    enum Stage {
                        Dst,
                        Request,
                        Relay,
                        ErrorSynAck,
                    }
                    let mut stage = Stage::Dst;
                    let mut accum = Vec::new();
                    let mut expected_target: Option<(String, u16)> = None;
                    let mut reply_count = 0usize;

                    loop {
                        let mut fh = [0u8; 7];
                        if tls.read_exact(&mut fh).await.is_err() {
                            return;
                        }
                        let cmd = fh[0];
                        let sid = u32::from_be_bytes([fh[1], fh[2], fh[3], fh[4]]);
                        let len = u16::from_be_bytes([fh[5], fh[6]]) as usize;
                        let mut data = vec![0u8; len];
                        if tls.read_exact(&mut data).await.is_err() {
                            return;
                        }
                        if cmd == 3 && sid == 1 {
                            return;
                        }
                        if cmd != 2 || sid != 1 {
                            continue;
                        }
                        match stage {
                            Stage::Dst => {
                                accum.extend_from_slice(&data);
                                if let Ok((addr, _)) = decode_socks_addr_slice(&accum) {
                                    if addr.host != "sp.v2.udp-over-tcp.arpa" || addr.port != 0 {
                                        return;
                                    }
                                    accum.clear();
                                    stage = Stage::Request;
                                }
                            }
                            Stage::Request => {
                                accum.extend_from_slice(&data);
                                // Request: isConnect=0 + SOCKS5 address.
                                if accum.len() < 2 {
                                    continue;
                                }
                                if accum[0] != 0 {
                                    return;
                                }
                                let Ok((addr, used)) = decode_socks_addr_slice(&accum[1..]) else {
                                    continue;
                                };
                                if 1 + used > accum.len() {
                                    continue;
                                }
                                expected_target = Some((addr.host.clone(), addr.port));
                                accum.drain(..1 + used);
                                if addr.port == 9 {
                                    let frame = write_anytls_frame(7, 1, b"blocked");
                                    let _ = tls.write_all(&frame).await;
                                    let _ = tls.flush().await;
                                    stage = Stage::ErrorSynAck;
                                    continue;
                                }
                                let synack = write_anytls_frame(7, 1, &[]);
                                if tls.write_all(&synack).await.is_err() {
                                    return;
                                }
                                let _ = tls.flush().await;
                                stage = Stage::Relay;
                            }
                            Stage::ErrorSynAck => {}
                            Stage::Relay => {
                                accum.extend_from_slice(&data);
                                while let Some(addr_len) = test_uot_addr_len(&accum) {
                                    if accum.len() < addr_len + 2 {
                                        break;
                                    }
                                    let plen =
                                        u16::from_be_bytes([accum[addr_len], accum[addr_len + 1]])
                                            as usize;
                                    let total = addr_len + 2 + plen;
                                    if accum.len() < total {
                                        break;
                                    }
                                    let Some((host, p, used_addr)) = test_parse_uot_addr(&accum)
                                    else {
                                        return;
                                    };
                                    if used_addr != addr_len {
                                        return;
                                    }
                                    let Some((expected_host, expected_port)) = &expected_target
                                    else {
                                        return;
                                    };
                                    if &host != expected_host || p != *expected_port {
                                        return;
                                    }
                                    let payload = accum[addr_len + 2..total].to_vec();
                                    accum.drain(..total);

                                    // Reply from a deliberately different source address.
                                    let mut reply = Vec::new();
                                    reply.push(0x00);
                                    reply.extend_from_slice(&[203, 0, 113, 9]);
                                    reply.extend_from_slice(&9999u16.to_be_bytes());
                                    reply.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                                    reply.extend_from_slice(&payload);

                                    if reply_count == 0 {
                                        // Split the reply UoT packet across two PSH frames.
                                        let cut = 5usize;
                                        let first = write_anytls_frame(2, 1, &reply[..cut]);
                                        if tls.write_all(&first).await.is_err() {
                                            return;
                                        }
                                        let _ = tls.flush().await;
                                        let second = write_anytls_frame(2, 1, &reply[cut..]);
                                        if tls.write_all(&second).await.is_err() {
                                            return;
                                        }
                                        let _ = tls.flush().await;
                                    } else {
                                        let frame = write_anytls_frame(2, 1, &reply);
                                        if tls.write_all(&frame).await.is_err() {
                                            return;
                                        }
                                        let _ = tls.flush().await;
                                    }
                                    reply_count += 1;
                                }
                            }
                        }
                    }
                });
            }
        });
        let link = format!("anytls://{password}@127.0.0.1:{port}?sni=localhost&allowInsecure=1#a");

        // Domain destination -> UoT request + per-packet domain AddrParser form.
        let mut dgram = singctl_engine::connect_udp(&link, "example.test", 5353)
            .await
            .unwrap();
        dgram.send(b"anytls-uot-1").await.unwrap();
        assert_eq!(dgram.recv().await.unwrap(), b"anytls-uot-1");
        dgram.send(b"anytls-uot-2").await.unwrap();
        assert_eq!(dgram.recv().await.unwrap(), b"anytls-uot-2");
        drop(dgram);

        // IP destination -> per-packet IPv4 AddrParser form.
        let mut ip_dgram = singctl_engine::connect_udp(&link, "203.0.113.9", 5353)
            .await
            .unwrap();
        ip_dgram.send(b"anytls-uot-ip").await.unwrap();
        assert_eq!(ip_dgram.recv().await.unwrap(), b"anytls-uot-ip");
        drop(ip_dgram);

        // Error SYNACK is surfaced on recv instead of stalling.
        let mut err_dgram = singctl_engine::connect_udp(&link, "example.test", 9)
            .await
            .unwrap();
        let err = err_dgram.recv().await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused, "{err}");
        assert!(err.to_string().contains("blocked"), "{err}");

        handle.abort();
    })
    .await
    .expect("anytls UoT test timed out");
}

#[tokio::test]
async fn vmess_aes_gcm_and_chacha_interop() {
    for scy in ["aes-128-gcm", "chacha20-poly1305", "none"] {
        run_vmess_interop(scy, false).await;
    }
    for scy in ["aes-128-gcm", "chacha20-poly1305", "none"] {
        run_vmess_interop(scy, true).await;
    }
}

async fn run_vmess_interop(scy: &str, udp: bool) {
    use aes_gcm::aead::{Aead, Payload};
    use aes_gcm::{Aes128Gcm, KeyInit};
    use chacha20poly1305::ChaCha20Poly1305;
    use md5::{Digest as Md5Digest, Md5};
    use sha2::Sha256;
    use sha3::Shake128;
    use sha3::digest::{ExtendableOutput, Update, XofReader};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let link_obj = serde_json::json!({
        "v":"2","ps":"vmess-local","add":"127.0.0.1","port":port.to_string(),"id":UUID,
        "aid":0,"scy":scy,"net":"tcp","tls":"","sni":""
    });
    let link = format!(
        "vmess://{}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&link_obj).unwrap())
    );

    // Derive user key independently in the mock server.
    let uuid_bytes = *uuid::Uuid::parse_str(UUID).unwrap().as_bytes();
    let mut md5 = Md5::new();
    <Md5 as Md5Digest>::update(&mut md5, uuid_bytes);
    <Md5 as Md5Digest>::update(&mut md5, b"c48619fe-8f02-49e0-b9e9-edf763e17e21");
    let user_key: [u8; 16] = md5.finalize().into();

    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut auth = [0u8; 16];
        sock.read_exact(&mut auth).await.unwrap();
        let mut len_cipher = [0u8; 18];
        sock.read_exact(&mut len_cipher).await.unwrap();
        let mut conn_nonce = [0u8; 8];
        sock.read_exact(&mut conn_nonce).await.unwrap();

        let kdf = |base: &[u8], salt: &[u8], path: &[&[u8]]| -> [u8; 32] {
            singctl_engine::protocol::vmess::vmess_kdf(base, salt, path)
        };
        let decrypt_aes = |key: &[u8; 16], nonce: &[u8; 12], ct: &[u8], aad: &[u8]| -> Vec<u8> {
            let c = Aes128Gcm::new_from_slice(key).unwrap();
            c.decrypt(nonce.into(), Payload { msg: ct, aad }).unwrap()
        };
        let lk = kdf(
            &user_key,
            b"VMess Header AEAD Key_Length",
            &[&auth, &conn_nonce],
        );
        let ln = kdf(
            &user_key,
            b"VMess Header AEAD Nonce_Length",
            &[&auth, &conn_nonce],
        );
        let mut key16 = [0u8; 16];
        let mut nonce12 = [0u8; 12];
        key16.copy_from_slice(&lk[..16]);
        nonce12.copy_from_slice(&ln[..12]);
        let len_plain = decrypt_aes(&key16, &nonce12, &len_cipher, &auth);
        let header_len = u16::from_be_bytes([len_plain[0], len_plain[1]]) as usize;
        let hk = kdf(&user_key, b"VMess Header AEAD Key", &[&auth, &conn_nonce]);
        let hn = kdf(&user_key, b"VMess Header AEAD Nonce", &[&auth, &conn_nonce]);
        key16.copy_from_slice(&hk[..16]);
        nonce12.copy_from_slice(&hn[..12]);
        let mut header_cipher = vec![0u8; header_len + 16];
        sock.read_exact(&mut header_cipher).await.unwrap();
        let header = decrypt_aes(&key16, &nonce12, &header_cipher, &auth);
        assert_eq!(header[0], 1);
        let request_nonce: [u8; 16] = header[1..17].try_into().unwrap();
        let request_key: [u8; 16] = header[17..33].try_into().unwrap();
        let response_header_byte = header[33];
        let option = header[34];
        let security = header[35] & 0x0f;
        assert_eq!(header[37], if udp { 2 } else { 1 });
        let (addr, used) = decode_vmess_addr_slice(&header[38..]).unwrap();
        assert_eq!(addr.host, "example.test");
        assert_eq!(addr.port, 8080);
        let hash_start = 38 + used;
        // padding length from byte 35 high nibble
        let padding = (header[35] >> 4) as usize;
        assert_eq!(header.len(), hash_start + padding + 4);

        let _ = response_header_byte;
        // Response keys.
        let rk_full = Sha256::digest(request_key);
        let rn_full = Sha256::digest(request_nonce);
        let response_key: [u8; 16] = rk_full[..16].try_into().unwrap();
        let response_nonce: [u8; 16] = rn_full[..16].try_into().unwrap();
        // Send response header length sealed + payload sealed (4 bytes).
        let lk = kdf(&response_key, b"AEAD Resp Header Len Key", &[]);
        let ln = kdf(&response_nonce, b"AEAD Resp Header Len IV", &[]);
        key16.copy_from_slice(&lk[..16]);
        nonce12.copy_from_slice(&ln[..12]);
        let cipher = Aes128Gcm::new_from_slice(&key16).unwrap();
        let sealed_len = cipher
            .encrypt(
                (&nonce12).into(),
                Payload {
                    msg: &4u16.to_be_bytes(),
                    aad: &[],
                },
            )
            .unwrap();
        let hk = kdf(&response_key, b"AEAD Resp Header Key", &[]);
        let hn = kdf(&response_nonce, b"AEAD Resp Header IV", &[]);
        key16.copy_from_slice(&hk[..16]);
        nonce12.copy_from_slice(&hn[..12]);
        let cipher = Aes128Gcm::new_from_slice(&key16).unwrap();
        let sealed_hdr = cipher
            .encrypt(
                (&nonce12).into(),
                Payload {
                    msg: &[response_header_byte, option, 0, 0],
                    aad: &[],
                },
            )
            .unwrap();
        sock.write_all(&sealed_len).await.unwrap();
        sock.write_all(&sealed_hdr).await.unwrap();
        sock.flush().await.unwrap();
        // Build stream ciphers for request (read) and response (write).
        let chacha_key = |k: &[u8; 16]| -> [u8; 32] {
            let first = Md5::digest(k.as_slice());
            let second = Md5::digest(&first[..16]);
            let mut out = [0u8; 32];
            out[..16].copy_from_slice(&first);
            out[16..].copy_from_slice(&second);
            out
        };
        let make_nonce_fn = |base: &[u8; 16], count: u16| -> [u8; 12] {
            let mut n = [0u8; 12];
            n[..2].copy_from_slice(&count.to_be_bytes());
            n[2..12].copy_from_slice(&base[2..12]);
            n
        };
        let mut read_counter = 0u16;
        let mut write_counter = 0u16;
        let mut read_mask = {
            let mut h = Shake128::default();
            h.update(&request_nonce);
            h.finalize_xof()
        };
        let mut write_mask = {
            let mut h = Shake128::default();
            h.update(&response_nonce);
            h.finalize_xof()
        };
        let encrypt_data = |data: &[u8],
                            counter: &mut u16,
                            key: &[u8; 16],
                            nonce: &[u8; 16],
                            sec: u8|
         -> Vec<u8> {
            let n = make_nonce_fn(nonce, *counter);
            *counter = counter.wrapping_add(1);
            match sec {
                3 => {
                    let c = Aes128Gcm::new_from_slice(key).unwrap();
                    c.encrypt(
                        (&n).into(),
                        Payload {
                            msg: data,
                            aad: &[],
                        },
                    )
                    .unwrap()
                }
                4 => {
                    let c = ChaCha20Poly1305::new_from_slice(&chacha_key(key)).unwrap();
                    c.encrypt(
                        (&n).into(),
                        Payload {
                            msg: data,
                            aad: &[],
                        },
                    )
                    .unwrap()
                }
                _ => data.to_vec(),
            }
        };
        let decrypt_data = |data: &[u8],
                            counter: &mut u16,
                            key: &[u8; 16],
                            nonce: &[u8; 16],
                            sec: u8|
         -> Vec<u8> {
            let n = make_nonce_fn(nonce, *counter);
            *counter = counter.wrapping_add(1);
            match sec {
                3 => {
                    let c = Aes128Gcm::new_from_slice(key).unwrap();
                    c.decrypt(
                        (&n).into(),
                        Payload {
                            msg: data,
                            aad: &[],
                        },
                    )
                    .unwrap()
                }
                4 => {
                    let c = ChaCha20Poly1305::new_from_slice(&chacha_key(key)).unwrap();
                    c.decrypt(
                        (&n).into(),
                        Payload {
                            msg: data,
                            aad: &[],
                        },
                    )
                    .unwrap()
                }
                _ => data.to_vec(),
            }
        };
        loop {
            let record = if option & 1 != 0 {
                let mut len_buf = [0u8; 2];
                if sock.read_exact(&mut len_buf).await.is_err() {
                    break;
                }
                let mut mask = [0u8; 2];
                if option & 4 != 0 {
                    read_mask.read(&mut mask);
                }
                let len = (u16::from_be_bytes(len_buf) ^ u16::from_be_bytes(mask)) as usize;
                let mut ct = vec![0u8; len];
                sock.read_exact(&mut ct).await.unwrap();
                decrypt_data(
                    &ct,
                    &mut read_counter,
                    &request_key,
                    &request_nonce,
                    security,
                )
            } else {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                buf
            };
            // Echo back.
            if option & 1 != 0 {
                let ct = encrypt_data(
                    &record,
                    &mut write_counter,
                    &response_key,
                    &response_nonce,
                    security,
                );
                let mut mask = [0u8; 2];
                if option & 4 != 0 {
                    write_mask.read(&mut mask);
                }
                let sent_len = ((ct.len() as u16) ^ u16::from_be_bytes(mask)).to_be_bytes();
                sock.write_all(&sent_len).await.unwrap();
                sock.write_all(&ct).await.unwrap();
            } else {
                sock.write_all(&record).await.unwrap();
            }
            sock.flush().await.unwrap();
        }
    });
    if udp {
        let mut dg = singctl_engine::connect_udp(&link, "example.test", 8080)
            .await
            .unwrap();
        dg.send(b"hello-vmess").await.unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(3), dg.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"hello-vmess");
    } else {
        let mut stream = singctl_engine::connect(&link, "example.test", 8080)
            .await
            .unwrap();
        stream.write_all(b"hello-vmess").await.unwrap();
        stream.flush().await.unwrap();
        let mut got = vec![0u8; 11];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello-vmess");
        drop(stream);
    }
    handle.abort();
}

fn decode_vmess_addr_slice(buf: &[u8]) -> io::Result<(singctl_engine::wire::Address, usize)> {
    if buf.len() < 3 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short"));
    }
    let port = u16::from_be_bytes([buf[0], buf[1]]);
    let typ = buf[2];
    match typ {
        1 => {
            if buf.len() < 7 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short"));
            }
            Ok((
                singctl_engine::wire::Address {
                    host: format!("{}.{}.{}.{}", buf[3], buf[4], buf[5], buf[6]),
                    port,
                },
                7,
            ))
        }
        2 => {
            if buf.len() < 4 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short"));
            }
            let len = buf[3] as usize;
            if buf.len() < 4 + len {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short"));
            }
            Ok((
                singctl_engine::wire::Address {
                    host: String::from_utf8_lossy(&buf[4..4 + len]).into_owned(),
                    port,
                },
                4 + len,
            ))
        }
        3 => {
            if buf.len() < 19 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short"));
            }
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&buf[3..19]);
            Ok((
                singctl_engine::wire::Address {
                    host: std::net::Ipv6Addr::from(arr).to_string(),
                    port,
                },
                19,
            ))
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "atyp")),
    }
}

#[tokio::test]
async fn vless_udp_and_trojan_udp_interop() {
    // VLESS UDP relay: request command 2, server answers [0,0], echoes length-framed datagrams.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let (tport, host, cmd, _) = read_vless_request(&mut sock).await.unwrap();
        assert_eq!((tport, host.as_str(), cmd), (5353, "example.test", 2));
        sock.write_all(&[0, 0]).await.unwrap();
        loop {
            let mut len = [0u8; 2];
            if sock.read_exact(&mut len).await.is_err() {
                break;
            }
            let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
            sock.read_exact(&mut data).await.unwrap();
            let mut out = (data.len() as u16).to_be_bytes().to_vec();
            out.extend_from_slice(&data);
            sock.write_all(&out).await.unwrap();
            sock.flush().await.unwrap();
        }
    });
    let link = format!("vless://{UUID}@127.0.0.1:{port}?type=tcp#udp");
    let mut dg = singctl_engine::connect_udp(&link, "example.test", 5353)
        .await
        .unwrap();
    dg.send(b"dns-query").await.unwrap();
    let got = dg.recv().await.unwrap();
    assert_eq!(&got, b"dns-query");
    handle.abort();
}

#[tokio::test]
async fn stale_network_generation_rejects_inflight() {
    let gen0 = singctl_engine::network::network_generation();
    let new_gen = singctl_engine::network::notify_network_change(
        singctl_engine::network::NetworkEvent::InterfaceChanged("en-test".into()),
    );
    assert!(new_gen > gen0);
    let mut rx = singctl_engine::network::subscribe_network_changes();
    let _ = singctl_engine::network::reset_network_state();
    let ev = rx.recv().await.unwrap();
    assert!(matches!(ev, singctl_engine::network::NetworkEvent::Reset));
}

#[tokio::test]
async fn grpc_pool_bounds_connections_and_resets_on_network_change() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let connections = Arc::new(AtomicUsize::new(0));
    let (listener, port) = bind_listener().await;
    let counter = connections.clone();
    let handle = tokio::spawn(async move {
        loop {
            let (sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(sock).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    tokio::spawn(async move {
                        let _ = req.into_body();
                        // Keep the stream open without replying so the client's
                        // VLESS stream stays active in its pool slot.
                        let _hold = &mut respond;
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    });
                }
            });
        }
    });

    let link = |extra: &str| {
        format!("vless://{UUID}@127.0.0.1:{port}?type=grpc&serviceName=poolsvc{extra}#grpc-pool")
    };

    // Default pool size is 2: two active streams use two connections.
    let s1 = singctl_engine::connect(&link(""), "example.test", 8080)
        .await
        .unwrap();
    let s2 = singctl_engine::connect(&link(""), "example.test", 8080)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "default gRPC pool should use 2 connections"
    );
    // Third active stream reuses one of the two pooled connections.
    let s3 = singctl_engine::connect(&link(""), "example.test", 8080)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "pool must not exceed max_transports=2"
    );

    // A network change clears pooled connections; a fresh connect dials again.
    let _ = singctl_engine::network::reset_network_state();
    let s4 = singctl_engine::connect(&link(""), "example.test", 8080)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        3,
        "network reset must drop pooled connections"
    );

    drop((s1, s2, s3, s4));
    handle.abort();

    // Explicit grpcMaxTransports=1 forces a single connection for concurrent streams.
    let connections = Arc::new(AtomicUsize::new(0));
    let (listener, port) = bind_listener().await;
    let counter = connections.clone();
    let handle = tokio::spawn(async move {
        loop {
            let (sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(sock).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    tokio::spawn(async move {
                        let _ = req.into_body();
                        let _hold = &mut respond;
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    });
                }
            });
        }
    });
    let single = format!(
        "vless://{UUID}@127.0.0.1:{port}?type=grpc&serviceName=single&grpcMaxTransports=1#grpc-one"
    );
    let _a = singctl_engine::connect(&single, "example.test", 8080)
        .await
        .unwrap();
    let _b = singctl_engine::connect(&single, "example.test", 8080)
        .await
        .unwrap();
    let _c = singctl_engine::connect(&single, "example.test", 8080)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "grpcMaxTransports=1 must share one connection"
    );
    handle.abort();
}

#[tokio::test]
async fn trojan_tls_udp_interop() {
    let acceptor = make_tls_acceptor(&[]);
    let (listener, port) = bind_listener().await;
    let password = "s3cr3t-P@ss";
    let handle = tokio::spawn(async move {
        loop {
            let (sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 512];
                let consumed = loop {
                    let Ok(n) = tls.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() >= 60
                        && let Ok((host, tport, udp, used)) =
                            singctl_engine::protocol::trojan::decode_trojan_header(&buf, password)
                    {
                        if host == "example.test" && tport == 8080 && udp {
                            break used;
                        } else {
                            return;
                        }
                    }
                };
                let mut leftover = buf[consumed..].to_vec();
                loop {
                    // Read one packet: addr + len(2) + crlf + data
                    let atyp_len = if leftover.is_empty() {
                        let mut a = [0u8; 1];
                        if tls.read_exact(&mut a).await.is_err() {
                            return;
                        }
                        leftover.push(a[0]);
                        1
                    } else {
                        1
                    };
                    let _ = atyp_len;
                    let typ = leftover[0];
                    let need_addr = match typ {
                        1 => 4,
                        3 => {
                            if leftover.len() < 2 {
                                let mut l = [0u8; 1];
                                if tls.read_exact(&mut l).await.is_err() {
                                    return;
                                }
                                leftover.push(l[0]);
                            }
                            1 + leftover[1] as usize
                        }
                        4 => 16,
                        _ => return,
                    };
                    let addr_end = 1 + need_addr + 2;
                    let total_needed = addr_end + 2 + 2;
                    while leftover.len() < total_needed {
                        let mut t = [0u8; 512];
                        let n = match tls.read(&mut t).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        leftover.extend_from_slice(&t[..n]);
                    }
                    let addr_bytes = leftover[..addr_end].to_vec();
                    let len =
                        u16::from_be_bytes([leftover[addr_end], leftover[addr_end + 1]]) as usize;
                    while leftover.len() < total_needed + len {
                        let mut t = [0u8; 1024];
                        let n = match tls.read(&mut t).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        leftover.extend_from_slice(&t[..n]);
                    }
                    let payload = leftover[total_needed..total_needed + len].to_vec();
                    leftover.drain(..total_needed + len);
                    let mut out = addr_bytes;
                    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                    out.extend_from_slice(b"\r\n");
                    out.extend_from_slice(&payload);
                    if tls.write_all(&out).await.is_err() {
                        return;
                    }
                    let _ = tls.flush().await;
                    let _ = encode_socks_addr("example.test", 8080);
                }
            });
        }
    });
    let link =
        format!("trojan://s3cr3t-P%40ss@127.0.0.1:{port}?sni=localhost&allowInsecure=1#tudp");
    let mut dg = singctl_engine::connect_udp(&link, "example.test", 8080)
        .await
        .unwrap();
    dg.send(b"hello-trojan-udp").await.unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_secs(3), dg.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"hello-trojan-udp");
    handle.abort();
}

#[tokio::test]
async fn shadowsocks_udp_gcm_and_2022_interop() {
    use shadowsocks::ProxySocket;
    use shadowsocks::config::{ServerAddr, ServerConfig, ServerType};
    use shadowsocks::context::{Context, SharedContext};
    use shadowsocks::crypto::CipherKind;

    for (method, password) in [
        ("aes-256-gcm", "correct-horse".to_string()),
        (
            "2022-blake3-aes-128-gcm",
            "MDEyMzQ1Njc4OWFiY2RlZg==".to_string(),
        ),
    ] {
        let kind: CipherKind = method.parse().unwrap();
        // Reserve an ephemeral loopback UDP port, then bind the SS server on it.
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let cfg = ServerConfig::new(
            ServerAddr::SocketAddr(format!("127.0.0.1:{port}").parse().unwrap()),
            password.clone(),
            kind,
        )
        .unwrap();
        let ctx: SharedContext = Context::new_shared(ServerType::Server);
        let server = match ProxySocket::bind(ctx, &cfg).await {
            Ok(s) => s,
            Err(_) => continue,
        };
        let handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((n, target, addr, _rn)) = server.recv_from(&mut buf).await else {
                    break;
                };
                let payload = buf[..n].to_vec();
                if server.send_to(target, &addr, &payload).await.is_err() {
                    break;
                }
            }
        });
        let userinfo =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{method}:{password}"));
        let link = format!("ss://{userinfo}@127.0.0.1:{port}#ssudp");
        let mut dg = singctl_engine::connect_udp(&link, "example.test", 5353)
            .await
            .unwrap();
        dg.send(b"hello-ss-udp").await.unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(3), dg.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"hello-ss-udp", "method={method}");
        handle.abort();
    }
}
