use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rcgen::CertifiedKey;
use rustls_upstream::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn quic_server_endpoint(alpn: &str) -> (quinn::Endpoint, u16) {
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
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
    cfg.alpn_protocols = vec![alpn.as_bytes().to_vec()];
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(cfg).unwrap();
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(256 * 1024));
    transport.datagram_send_buffer_size(256 * 1024);
    server_cfg.transport_config(Arc::new(transport));
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let endpoint = quinn::Endpoint::server(server_cfg, addr).unwrap();
    let port = endpoint.local_addr().unwrap().port();
    (endpoint, port)
}

fn spawn_hysteria_v1_echo_server(endpoint: quinn::Endpoint) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(_) => continue,
            };
            tokio::spawn(async move {
                let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                    return;
                };
                let mut head = [0u8; 19];
                if recv.read_exact(&mut head).await.is_err() {
                    return;
                }
                if head[0] != 3 {
                    return;
                }
                let auth_len = u16::from_be_bytes([head[17], head[18]]) as usize;
                let mut auth = vec![0u8; auth_len];
                if recv.read_exact(&mut auth).await.is_err() {
                    return;
                }
                if auth != b"secret" {
                    return;
                }
                let mut resp = Vec::new();
                resp.push(1u8);
                resp.extend_from_slice(&(100u64 * 125000).to_be_bytes());
                resp.extend_from_slice(&(100u64 * 125000).to_be_bytes());
                resp.extend_from_slice(&0u16.to_be_bytes());
                if send.write_all(&resp).await.is_err() {
                    return;
                }
                let _ = send.flush().await;
                let dg_conn = conn.clone();
                tokio::spawn(async move {
                    while let Ok(data) = dg_conn.read_datagram().await {
                        let _ = dg_conn.send_datagram(data);
                    }
                });
                loop {
                    let Ok((mut rs, mut rr)) = conn.accept_bi().await else {
                        break;
                    };
                    let udp = match rr.read_u8().await {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    let host_len = match rr.read_u16().await {
                        Ok(v) => v as usize,
                        Err(_) => break,
                    };
                    let mut host = vec![0u8; host_len];
                    if rr.read_exact(&mut host).await.is_err() {
                        break;
                    }
                    let _req_port = match rr.read_u16().await {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    if udp == 0 {
                        let mut r = vec![1u8];
                        r.extend_from_slice(&0u32.to_be_bytes());
                        r.extend_from_slice(&0u16.to_be_bytes());
                        if rs.write_all(&r).await.is_err() {
                            break;
                        }
                        let mut buf = [0u8; 1024];
                        loop {
                            match rr.read(&mut buf).await {
                                Ok(Some(0)) | Ok(None) | Err(_) => break,
                                Ok(Some(n)) => {
                                    if rs.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                    let _ = rs.flush().await;
                                }
                            }
                        }
                    } else {
                        let mut r = vec![1u8];
                        r.extend_from_slice(&7u32.to_be_bytes());
                        r.extend_from_slice(&0u16.to_be_bytes());
                        if rs.write_all(&r).await.is_err() {
                            break;
                        }
                        let _ = rs.flush().await;
                    }
                }
            });
        }
    })
}

#[tokio::test]
async fn hysteria_v1_xplus_obfs_interop() {
    use sha2::{Digest, Sha256};
    let (endpoint, server_port) = quic_server_endpoint("hysteria");
    let server_handle = spawn_hysteria_v1_echo_server(endpoint);

    let proxy_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_sock.local_addr().unwrap().port();
    let relay_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    relay_sock
        .connect(("127.0.0.1", server_port))
        .await
        .unwrap();
    let decoded = Arc::new(AtomicUsize::new(0));
    let decoded_task = decoded.clone();
    let proxy_handle = tokio::spawn(async move {
        let key = b"xplus";
        let mut client_addr: Option<SocketAddr> = None;
        let mut cbuf = [0u8; 65536];
        let mut sbuf = [0u8; 65536];
        loop {
            tokio::select! {
                res = proxy_sock.recv_from(&mut cbuf) => {
                    let Ok((n, src)) = res else { break };
                    if n < 16 {
                        continue;
                    }
                    let salt = &cbuf[..16];
                    let mut hasher = Sha256::new();
                    hasher.update(key);
                    hasher.update(salt);
                    let digest = hasher.finalize();
                    let payload_len = n - 16;
                    let mut plain = vec![0u8; payload_len];
                    for i in 0..payload_len {
                        plain[i] = cbuf[16 + i] ^ digest[i % 32];
                    }
                    client_addr = Some(src);
                    decoded_task.fetch_add(1, Ordering::Relaxed);
                    if relay_sock.send(&plain).await.is_err() {
                        break;
                    }
                }
                res = relay_sock.recv(&mut sbuf) => {
                    let Ok(n) = res else { break };
                    let Some(dst) = client_addr else { continue };
                    let mut salt = [0u8; 16];
                    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut salt);
                    let mut hasher = Sha256::new();
                    hasher.update(key);
                    hasher.update(salt);
                    let digest = hasher.finalize();
                    let mut out = Vec::with_capacity(16 + n);
                    out.extend_from_slice(&salt);
                    for (i, byte) in sbuf[..n].iter().enumerate() {
                        out.push(byte ^ digest[i % 32]);
                    }
                    if proxy_sock.send_to(&out, dst).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let link = format!(
        "hysteria://127.0.0.1:{proxy_port}?auth=secret&upmbps=100&downmbps=100&peer=localhost&insecure=1&obfs=xplus#hy"
    );
    let mut stream = singctl_engine::connect(&link, "example.test", 8080)
        .await
        .unwrap();
    stream.write_all(b"hello-xplus").await.unwrap();
    stream.flush().await.unwrap();
    let mut got = vec![0u8; 11];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-xplus");
    drop(stream);

    let mut dg = singctl_engine::connect_udp(&link, "example.test", 5353)
        .await
        .unwrap();
    dg.send(b"xplus-udp").await.unwrap();
    let got = dg.recv().await.unwrap();
    assert_eq!(&got, b"xplus-udp");
    assert!(decoded.load(Ordering::Relaxed) > 0);
    proxy_handle.abort();
    server_handle.abort();
}

#[tokio::test]
async fn hysteria_v1_tcp_and_udp_interop() {
    let (endpoint, port) = quic_server_endpoint("hysteria");
    let handle = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(_) => continue,
            };
            tokio::spawn(async move {
                let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                    return;
                };
                // ClientHello: version(1) sendBPS(8) recvBPS(8) authLen(2) auth
                let mut head = [0u8; 19];
                if recv.read_exact(&mut head).await.is_err() {
                    return;
                }
                if head[0] != 3 {
                    return;
                }
                let auth_len = u16::from_be_bytes([head[17], head[18]]) as usize;
                let mut auth = vec![0u8; auth_len];
                if recv.read_exact(&mut auth).await.is_err() {
                    return;
                }
                if auth != b"secret" {
                    return;
                }
                // ServerHello OK
                let mut resp = Vec::new();
                resp.push(1u8);
                resp.extend_from_slice(&(100u64 * 125000).to_be_bytes());
                resp.extend_from_slice(&(100u64 * 125000).to_be_bytes());
                resp.extend_from_slice(&0u16.to_be_bytes());
                if send.write_all(&resp).await.is_err() {
                    return;
                }
                let _ = send.flush().await;
                // Datagram echo loop for UDP mode.
                let dg_conn = conn.clone();
                tokio::spawn(async move {
                    while let Ok(data) = dg_conn.read_datagram().await {
                        let _ = dg_conn.send_datagram(data);
                    }
                });
                loop {
                    let Ok((mut rs, mut rr)) = conn.accept_bi().await else {
                        break;
                    };
                    let udp = match rr.read_u8().await {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    let host_len = match rr.read_u16().await {
                        Ok(v) => v as usize,
                        Err(_) => break,
                    };
                    let mut host = vec![0u8; host_len];
                    if rr.read_exact(&mut host).await.is_err() {
                        break;
                    }
                    let _req_port = match rr.read_u16().await {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    if udp == 0 {
                        // ServerResponse OK, session id 0
                        let mut r = vec![1u8];
                        r.extend_from_slice(&0u32.to_be_bytes());
                        r.extend_from_slice(&0u16.to_be_bytes());
                        if rs.write_all(&r).await.is_err() {
                            break;
                        }
                        // Echo stream data.
                        let mut buf = [0u8; 1024];
                        loop {
                            match rr.read(&mut buf).await {
                                Ok(Some(0)) | Ok(None) | Err(_) => break,
                                Ok(Some(n)) => {
                                    if rs.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                    let _ = rs.flush().await;
                                }
                            }
                        }
                    } else {
                        // UDP associate: OK with session id 7.
                        let mut r = vec![1u8];
                        r.extend_from_slice(&7u32.to_be_bytes());
                        r.extend_from_slice(&0u16.to_be_bytes());
                        if rs.write_all(&r).await.is_err() {
                            break;
                        }
                        let _ = rs.flush().await;
                        // Keep stream open; datagram echo loop handles packets.
                    }
                }
            });
        }
    });

    let link = format!(
        "hysteria://127.0.0.1:{port}?auth=secret&upmbps=100&downmbps=100&peer=localhost&insecure=1#hy"
    );
    let mut stream = singctl_engine::connect(&link, "example.test", 8080)
        .await
        .unwrap();
    stream.write_all(b"hello-hysteria").await.unwrap();
    stream.flush().await.unwrap();
    let mut got = vec![0u8; 14];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-hysteria");
    drop(stream);

    let mut dg = singctl_engine::connect_udp(&link, "example.test", 5353)
        .await
        .unwrap();
    dg.send(b"hy-udp").await.unwrap();
    let got = dg.recv().await.unwrap();
    assert_eq!(&got, b"hy-udp");
    handle.abort();
}

#[tokio::test]
async fn tuic_tcp_and_udp_interop() {
    let (endpoint, port) = quic_server_endpoint("h3");
    let handle = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(_) => continue,
            };
            tokio::spawn(async move {
                let c_uni = conn.clone();
                let c_dg = conn.clone();
                let c_bi = conn.clone();
                // Datagram echo (native UDP relay).
                tokio::spawn(async move {
                    while let Ok(data) = c_dg.read_datagram().await {
                        if data.len() >= 2 && data[0] == 5 && data[1] == 2 {
                            let _ = c_dg.send_datagram(data);
                        }
                    }
                });
                // Uni streams: first authenticate, subsequent are UDP-over-stream packets.
                tokio::spawn(async move {
                    let mut authed = false;
                    while let Ok(mut uni) = c_uni.accept_uni().await {
                        let mut data = Vec::new();
                        let mut buf = [0u8; 4096];
                        loop {
                            match uni.read(&mut buf).await {
                                Ok(Some(0)) | Ok(None) => break,
                                Ok(Some(n)) => data.extend_from_slice(&buf[..n]),
                                Err(_) => break,
                            }
                        }
                        if !authed {
                            if data.len() != 50 || data[0] != 5 || data[1] != 0 {
                                return;
                            }
                            let uuid: [u8; 16] = data[2..18].try_into().unwrap();
                            let token = &data[18..50];
                            let mut expected = [0u8; 32];
                            if c_uni
                                .export_keying_material(&mut expected, &uuid, b"secret")
                                .is_err()
                            {
                                return;
                            }
                            if token != expected {
                                return;
                            }
                            authed = true;
                        } else {
                            if let Ok(mut out) = c_uni.open_uni().await {
                                let _ = out.write_all(&data).await;
                                let _ = out.finish();
                            }
                        }
                    }
                });
                // Bi streams: TCP CONNECT.
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = c_bi.accept_bi().await {
                        let mut head = [0u8; 2];
                        if recv.read_exact(&mut head).await.is_err() {
                            continue;
                        }
                        if head[0] != 5 || head[1] != 1 {
                            continue;
                        }
                        let atyp = match recv.read_u8().await {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        let skip = match atyp {
                            0 => {
                                let len = match recv.read_u8().await {
                                    Ok(v) => v as usize,
                                    Err(_) => continue,
                                };
                                len + 2
                            }
                            1 => 4 + 2,
                            2 => 16 + 2,
                            _ => continue,
                        };
                        let mut skip_buf = vec![0u8; skip];
                        if recv.read_exact(&mut skip_buf).await.is_err() {
                            continue;
                        }
                        let mut buf = [0u8; 1024];
                        loop {
                            match recv.read(&mut buf).await {
                                Ok(Some(0)) | Ok(None) | Err(_) => break,
                                Ok(Some(n)) => {
                                    if send.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                    let _ = send.flush().await;
                                }
                            }
                        }
                    }
                });
            });
        }
    });

    let uuid = "4ce58870-27d3-489b-87a0-3109db4fb919";
    let link = format!(
        "tuic://{uuid}:secret@127.0.0.1:{port}?sni=localhost&allow_insecure=1&udp_relay_mode=native#tuic"
    );
    let mut stream = singctl_engine::connect(&link, "example.test", 8080)
        .await
        .unwrap();
    stream.write_all(b"hello-tuic").await.unwrap();
    stream.flush().await.unwrap();
    let mut got = vec![0u8; 10];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-tuic");
    drop(stream);

    let mut dg = singctl_engine::connect_udp(&link, "example.test", 5353)
        .await
        .unwrap();
    dg.send(b"tuic-udp").await.unwrap();
    let got = dg.recv().await.unwrap();
    assert_eq!(&got, b"tuic-udp");

    let quic_link = format!(
        "tuic://{uuid}:secret@127.0.0.1:{port}?sni=localhost&allow_insecure=1&udp_relay_mode=quic#tuicq"
    );
    let mut dgq = singctl_engine::connect_udp(&quic_link, "example.test", 5353)
        .await
        .unwrap();
    dgq.send(b"tuic-quic-udp").await.unwrap();
    let got = dgq.recv().await.unwrap();
    assert_eq!(&got, b"tuic-quic-udp");
    handle.abort();
}

fn read_quic_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let first = *buf.first()?;
    let len = 1usize << (first >> 6);
    if buf.len() < len {
        return None;
    }
    let mut val = (first & 0x3f) as u64;
    for &b in &buf[1..len] {
        val = (val << 8) | b as u64;
    }
    Some((val, len))
}

#[tokio::test]
async fn hysteria2_tcp_and_udp_interop() {
    let (endpoint, port) = {
        let (endpoint, port) = quic_server_endpoint("h3");
        (endpoint, port)
    };
    let handle = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(_) => continue,
            };
            let conn_clone = conn.clone();
            tokio::spawn(async move {
                let h3_conn = h3_quinn::Connection::new(conn_clone.clone());
                let mut server: h3::server::Connection<h3_quinn::Connection, bytes::Bytes> =
                    match h3::server::Connection::new(h3_conn).await {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                // Accept the HTTP/3 auth request and answer 233.
                if let Ok(Some(resolver)) = server.accept().await
                    && let Ok((req, mut stream)) = resolver.resolve_request().await
                {
                    let ok = req.method() == http::Method::POST
                        && req.uri().path() == "/auth"
                        && req
                            .headers()
                            .get("hysteria-auth")
                            .and_then(|v| v.to_str().ok())
                            == Some("hy2-pass");
                    let status = if ok { 233 } else { 401 };
                    let resp = http::Response::builder()
                        .status(status)
                        .header("hysteria-udp", "true")
                        .header("hysteria-cc-rx", "auto")
                        .header("content-type", "text/plain")
                        .body(())
                        .unwrap();
                    let _ = stream.send_response(resp).await;
                    let _ = stream.finish().await;
                }
                // Datagram echo (UDP relay).
                let dg_conn = conn_clone.clone();
                tokio::spawn(async move {
                    while let Ok(data) = dg_conn.read_datagram().await {
                        let _ = dg_conn.send_datagram(data);
                    }
                });
                // After auth, handle TCP request streams.
                while let Ok((mut send, mut recv)) = conn_clone.accept_bi().await {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    // Read until the request header is complete.
                    let (addr, header_len) = loop {
                        match recv.read(&mut tmp).await {
                            Ok(Some(n)) => {
                                buf.extend_from_slice(&tmp[..n]);
                                let Some((frame_type, n1)) = read_quic_varint(&buf) else {
                                    continue;
                                };
                                if frame_type != 0x401 {
                                    break (String::new(), 0);
                                }
                                let Some((addr_len, n2)) = read_quic_varint(&buf[n1..]) else {
                                    continue;
                                };
                                let addr_end = n1 + n2 + addr_len as usize;
                                if buf.len() < addr_end {
                                    continue;
                                }
                                let addr =
                                    String::from_utf8_lossy(&buf[n1 + n2..addr_end]).into_owned();
                                let Some((pad_len, n3)) = read_quic_varint(&buf[addr_end..]) else {
                                    continue;
                                };
                                let header_end = addr_end + n3 + pad_len as usize;
                                if buf.len() < header_end {
                                    continue;
                                }
                                break (addr, header_end);
                            }
                            _ => break (String::new(), 0),
                        }
                    };
                    if addr != "example.test:8080" {
                        continue;
                    }
                    // TCPResponse OK: status 0, msg_len 0, pad_len 0.
                    let _ = send.write_all(&[0u8, 0u8, 0u8]).await;
                    let _ = send.flush().await;
                    let leftover = buf[header_len..].to_vec();
                    if !leftover.is_empty() {
                        let _ = send.write_all(&leftover).await;
                        let _ = send.flush().await;
                    }
                    let mut data = [0u8; 1024];
                    loop {
                        match recv.read(&mut data).await {
                            Ok(Some(0)) | Ok(None) | Err(_) => break,
                            Ok(Some(n)) => {
                                if send.write_all(&data[..n]).await.is_err() {
                                    break;
                                }
                                let _ = send.flush().await;
                            }
                        }
                    }
                }
            });
        }
    });

    let link = format!(
        "hysteria2://hy2-pass@127.0.0.1:{port}?sni=localhost&insecure=1&up=100&down=100#hy2"
    );
    let mut stream = singctl_engine::connect(&link, "example.test", 8080)
        .await
        .unwrap();
    stream.write_all(b"hello-hy2").await.unwrap();
    stream.flush().await.unwrap();
    let mut got = vec![0u8; 9];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello-hy2");
    drop(stream);

    let mut dg = singctl_engine::connect_udp(&link, "example.test", 5353)
        .await
        .unwrap();
    dg.send(b"hy2-udp").await.unwrap();
    let got = dg.recv().await.unwrap();
    assert_eq!(&got, b"hy2-udp");
    handle.abort();
}
