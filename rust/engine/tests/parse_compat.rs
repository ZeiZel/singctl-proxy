use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use singctl_engine::parse::*;
use singctl_engine::wire::{encode_socks_addr, encode_tuic_addr, encode_vmess_addr};

const UUID: &str = "4ce58870-27d3-489b-87a0-3109db4fb919";
const SS2022_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZg==";

fn vmess_link(extra: serde_json::Value) -> String {
    let mut obj = serde_json::json!({
        "v": "2", "ps": "vmess-node", "add": "example.com", "port": "443",
        "id": UUID, "aid": 0, "scy": "auto", "net": "tcp", "tls": "tls", "sni": "example.com"
    });
    if let (Some(map), Some(extra_map)) = (obj.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_map {
            map.insert(k.clone(), v.clone());
        }
    }
    format!(
        "vmess://{}",
        STANDARD.encode(serde_json::to_vec(&obj).unwrap())
    )
}

#[test]
fn conformance_all_nine_protocols() {
    let wg = r#"[Interface]
PrivateKey = uIlt6l0MZjOFCUyGSFHK1uZ8gr0od7CIvS9nXqOSlmg=
Address = 10.66.66.2/32, fd66:66::2/128
MTU = 1420
ListenPort = 51820
DNS = 1.1.1.1, 1.0.0.1

[Peer]
PublicKey = xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=
PresharedKey = FpCyhws9cxwWoV4xELtfJvjJN+zJ4kFyR9d9GkkzWlM=
Endpoint = vpn.example.com:51820
AllowedIPs = 0.0.0.0/0, ::/0
PersistentKeepalive = 25

[Peer]
PublicKey = 7voWWqmxb2vJvzOAgj0aFvOtGZ0nkTUUfHPxdVJnKlk=
Endpoint = 198.51.100.7:51821
AllowedIPs = 192.168.1.0/24
"#;
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "vless",
            format!("vless://{UUID}@193.188.22.147:443?type=grpc&security=reality&pbk=MLWbCmCus3crtCxy2QAuO1zp74nbDE1zMvO1azp-F0k&sid=4d04&sni=cursor.com&fp=chrome#test-server"),
            "test-server",
        ),
        (
            "vmess",
            vmess_link(serde_json::json!({})),
            "vmess-node",
        ),
        (
            "trojan",
            "trojan://s3cr3t-P%40ss@1.2.3.4:443#conformance".to_string(),
            "conformance",
        ),
        (
            "shadowsocks",
            "ss://YWVzLTI1Ni1nY206cGFzc3dvcmQx@example.com:8388#conformance".to_string(),
            "conformance",
        ),
        (
            "hysteria",
            "hysteria://1.2.3.4:443?auth=s3cr3t&upmbps=100&downmbps=50&obfs=xplus&peer=example.com&alpn=h3&insecure=1#my-server".to_string(),
            "my-server",
        ),
        (
            "hysteria2",
            "hysteria2://s3cr3t@1.2.3.4:443?sni=example.com&alpn=h3&insecure=1&obfs=salamander&obfs-password=obfspw&up=100&down=50#my-server".to_string(),
            "my-server",
        ),
        (
            "tuic",
            format!("tuic://{UUID}:s3cr3t@1.2.3.4:443?congestion_control=bbr&udp_relay_mode=quic&zero_rtt_handshake=1&sni=example.com&alpn=h3&allow_insecure=1#my-server"),
            "my-server",
        ),
        (
            "anytls",
            "anytls://s3cr3t@example.com:8443?sni=example.com&alpn=h2,http%2F1.1&fp=chrome&insecure=1#anytls-server".to_string(),
            "anytls-server",
        ),
        ("wireguard", wg.to_string(), "vpn.example.com"),
    ];
    for (name, link, label) in cases {
        let p = parse_link(&link).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(p.protocol.name(), name);
        assert_eq!(p.label, label, "{name}");
        assert_eq!(p.raw, link.trim(), "{name} raw");
        if name != "wireguard" {
            let renamed =
                set_label(&link, "renamed-by-test").unwrap_or_else(|e| panic!("{name}: {e}"));
            let after = parse_link(&renamed).unwrap_or_else(|e| panic!("{name} renamed: {e}"));
            assert_eq!(after.label, "renamed-by-test", "{name} renamed label");
            assert_eq!(after.protocol, p.protocol);
        } else {
            assert_eq!(
                set_label(&link, "x").unwrap_err().kind,
                ParseErrorKind::CannotRelabel
            );
        }
    }
}

#[test]
fn rejects_invalid_links() {
    let bad = vec![
        "vless://1.2.3.4:443",
        "vless://not-a-uuid@1.2.3.4:443",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@1.2.3.4:443?security=reality",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@1.2.3.4:443?encryption=mlkem",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@1.2.3.4:443?type=grpc&grpcMaxTransports=5",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@1.2.3.4:443?type=xhttp&mode=bad",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@1.2.3.4:443?type=xhttp&extra=%7Bbad",
        "vmess://not-valid-base64!!!",
        "trojan://1.2.3.4:443",
        "trojan://pw@1.2.3.4:443?security=none",
        "ss://OnBhc3N3b3Jk@example.com:8388",
        "hysteria://1.2.3.4:443?auth=pw",
        "hysteria2://1.2.3.4:443",
        "hysteria2://pw@1.2.3.4:443?obfs=bad",
        "tuic://not-a-uuid:pw@1.2.3.4:443",
        "tuic://4ce58870-27d3-489b-87a0-3109db4fb919:pw@1.2.3.4:443?congestion_control=nope",
        "anytls://example.com:443",
        "[Interface]\nAddress = 10.0.0.2/32\n",
        "ftp://example.com",
    ];
    for link in bad {
        assert!(parse_link(link).is_err(), "should reject {link}");
    }
}

#[test]
fn vless_transport_and_grpc_default() {
    let link = format!(
        "vless://{UUID}@example.com:443?type=grpc&security=tls&sni=example.com&serviceName=grpc-svc#g"
    );
    let p = parse_link(&link).unwrap();
    let Params::Vless(v) = p.params else { panic!() };
    assert_eq!(v.transport.kind, TransportType::Grpc);
    assert_eq!(v.transport.effective_max_transports(), 2);
    assert_eq!(v.transport.service_name, "grpc-svc");
    assert_eq!(v.security, Security::Tls);

    for n in 1..=4u8 {
        let link = format!("vless://{UUID}@example.com:443?type=grpc&grpcMaxTransports={n}");
        let Params::Vless(v) = parse_link(&link).unwrap().params else {
            panic!()
        };
        assert_eq!(v.transport.effective_max_transports(), n);
    }

    let xhttp = format!(
        "vless://{UUID}@1.2.3.4:443?type=xhttp&host=cdn.example.com&path=%2Fxh&mode=stream-one&extra=%7B%22a%22%3A%201%2C%20%22b%22%3A%20%5B1%2C%202%5D%7D"
    );
    let Params::Vless(v) = parse_link(&xhttp).unwrap().params else {
        panic!()
    };
    assert_eq!(v.transport.kind, TransportType::Xhttp);
    assert_eq!(v.transport.extra, r#"{"a":1,"b":[1,2]}"#);
    let split = format!("vless://{UUID}@1.2.3.4:443?type=splithttp&path=%2Fxh");
    let Params::Vless(v) = parse_link(&split).unwrap().params else {
        panic!()
    };
    assert_eq!(v.transport.kind, TransportType::Xhttp);
}

#[test]
fn shadowsocks_formats() {
    let sip002 = "ss://YWVzLTI1Ni1nY206cGFzc3dvcmQx@example.com:8388#server1";
    let Params::Shadowsocks(p) = parse_link(sip002).unwrap().params else {
        panic!()
    };
    assert_eq!(p.method, "aes-256-gcm");
    assert_eq!(p.password, "password1");
    assert_eq!(p.host, "example.com");
    assert_eq!(p.port, 8388);

    let legacy = "ss://YWVzLTI1Ni1nY206cGFzc3dvcmRAbGVnLmV4YW1wbGUuY29tOjgzODg=#My%20Server";
    let p = parse_link(legacy).unwrap();
    assert_eq!(p.label, "My Server");
    let Params::Shadowsocks(p) = p.params else {
        panic!()
    };
    assert_eq!(p.host, "leg.example.com");
    assert_eq!(p.password, "password");

    let userinfo = URL_SAFE_NO_PAD.encode(format!("2022-blake3-aes-128-gcm:{SS2022_KEY}"));
    let link = format!("ss://{userinfo}@example.com:8388#aead2022");
    let Params::Shadowsocks(p) = parse_link(&link).unwrap().params else {
        panic!()
    };
    assert_eq!(p.method, "2022-blake3-aes-128-gcm");
    assert_eq!(p.password, SS2022_KEY);

    let plugin = "ss://YWVzLTI1Ni1nY206cGx1Z2lucGFzcw==@example.com:8388/?plugin=obfs-local%3Bobfs%3Dtls%3Bobfs-host%3Dwww.bing.com#withplugin";
    let Params::Shadowsocks(p) = parse_link(plugin).unwrap().params else {
        panic!()
    };
    assert_eq!(p.plugin, "obfs-local");
    assert_eq!(p.plugin_options, "obfs=tls;obfs-host=www.bing.com");

    let v6 = "ss://YWVzLTI1Ni1nY206aXB2NnBhc3M=@[2001:db8::1]:8388#ipv6";
    let Params::Shadowsocks(p) = parse_link(v6).unwrap().params else {
        panic!()
    };
    assert_eq!(p.host, "2001:db8::1");
}

#[test]
fn vmess_flavours_and_relabel() {
    let json = serde_json::json!({
        "v":"2","ps":"old","add":"example.com","port":443,"id":UUID,
        "aid":0,"scy":"auto","net":"ws","host":"cdn.example.com","path":"/ws",
        "tls":"tls","sni":"example.com","extra_key":"keep-me"
    });
    let bytes = serde_json::to_vec(&json).unwrap();
    for encode in [
        |b: &[u8]| STANDARD.encode(b),
        |b: &[u8]| base64::engine::general_purpose::STANDARD_NO_PAD.encode(b),
        |b: &[u8]| base64::engine::general_purpose::URL_SAFE.encode(b),
        |b: &[u8]| URL_SAFE_NO_PAD.encode(b),
    ] {
        let link = format!("vmess://{}", encode(&bytes));
        let p = parse_link(&link).unwrap();
        assert_eq!(p.label, "old");
        let Params::Vmess(v) = &p.params else {
            panic!()
        };
        assert_eq!(v.transport.kind, TransportType::Ws);
        assert_eq!(v.transport.host, vec!["cdn.example.com"]);
        let renamed = set_label(&link, "new name").unwrap();
        let after = parse_link(&renamed).unwrap();
        assert_eq!(after.label, "new name");
        let decoded = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(renamed.trim_start_matches("vmess://"))
            .or_else(|_| URL_SAFE_NO_PAD.decode(renamed.trim_start_matches("vmess://")))
            .or_else(|_| STANDARD.decode(renamed.trim_start_matches("vmess://")))
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(value["extra_key"], "keep-me");
    }
}

#[test]
fn parse_all_splits_links_preserving_labels_with_spaces() {
    let raws = vec![format!(
        "vless://{UUID}@a.example.com:443?type=ws#Poland 🇵🇱\n vless://{UUID}@b.example.com:443?sni=b#Auto → [🚀 Optimal]"
    )];
    let profiles = parse_all(&raws).unwrap();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].label, "Poland 🇵🇱");
    assert_eq!(profiles[1].label, "Auto → [🚀 Optimal]");
    assert!(matches!(
        parse_all(&[String::new()]).unwrap_err().kind,
        ParseErrorKind::NoProfiles
    ));
}

#[test]
fn url_and_wire_addresses() {
    assert_eq!(
        encode_vmess_addr("1.2.3.4", 443).unwrap(),
        vec![1, 187, 1, 1, 2, 3, 4]
    );
    assert_eq!(
        encode_socks_addr("example.com", 80).unwrap(),
        vec![
            3, 11, b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.', b'c', b'o', b'm', 0, 80
        ]
    );
    assert_eq!(
        encode_tuic_addr("1.2.3.4", 53).unwrap(),
        vec![1, 1, 2, 3, 4, 0, 53]
    );
}

#[test]
fn kdf_known_reference_values() {
    // Independent Go reference vectors for the documented nested-HMAC VMess
    // KDF; the inputs are synthetic constants.
    let key = [0x11u8; 16];
    let auth = [0x22u8; 16];
    let nonce = [0x33u8; 8];
    let hex = |b: [u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let out = singctl_engine::protocol::vmess::vmess_kdf(
        &key,
        b"VMess Header AEAD Key",
        &[&auth, &nonce],
    );
    assert_eq!(
        hex(out),
        "07e1f284c0e855cc140258d823fb42689f163a2bf09e9dfcfbdd5e29dfc9b263"
    );
    let out = singctl_engine::protocol::vmess::vmess_kdf(&key, b"AES Auth ID Encryption", &[]);
    assert_eq!(
        hex(out),
        "17006ab48d2107259c44f8ff7eb8348aaa910497084f75620e632f8a20be5ccd"
    );
    let out = singctl_engine::protocol::vmess::vmess_kdf(&key, b"AEAD Resp Header Key", &[]);
    assert_eq!(
        hex(out),
        "3613051855cb2ea0e210b125c8504a27e93f685feb16b73e9bdaf2f02353e811"
    );
}
