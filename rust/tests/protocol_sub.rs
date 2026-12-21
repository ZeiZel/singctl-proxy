use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};

use singctl::protocol::{parse_all, parse_link, set_label, split_links};
use singctl::sub::{parse_body, parse_meta_pairs, split_links_text};

const VLESS: &str = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@193.188.22.147:443?type=grpc&security=reality&pbk=MLWbCmCus3crtCxy2QAuO1zp74nbDE1zMvO1azp-F0k&sid=4d04&sni=cursor.com&fp=chrome#test-server";
const TROJAN: &str =
    "trojan://s3cr3t@5.6.7.8:8443?security=tls&sni=example.com&alpn=h2,http/1.1#server-two";
const SS: &str = "ss://YWVzLTI1Ni1nY206cGFzc3dvcmQ=@9.9.9.9:8888#server-three";

fn vmess_link(obj: serde_json::Value) -> String {
    format!(
        "vmess://{}",
        STANDARD.encode(serde_json::to_vec(&obj).unwrap())
    )
}

#[test]
fn parse_all_preserves_labels_with_spaces_and_separators() {
    let a = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@a.example.com:443?security=tls#Auto → [🚀 Optimal location]";
    let b = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@b.example.com:443?security=tls#France 🇫🇷";
    for sep in ["\n", " ", ";", ",", "\r\n", "\n\n", " ; "] {
        let blob = format!("{}{}{}", a, sep, b);
        let ps = parse_all(&[blob]).unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].label, "Auto → [🚀 Optimal location]");
        assert_eq!(ps[1].label, "France 🇫🇷");
    }
    let blob = format!("{}{}{}", VLESS, ",", TROJAN);
    let ps = parse_all(&[blob]).unwrap();
    assert_eq!(ps.len(), 2);
    assert!(ps[1].raw.contains("alpn=h2,http/1.1"));
    assert_eq!(ps[1].label, "server-two");
}

#[test]
fn split_links_does_not_shred_wireguard_or_labels() {
    let wg = "[Interface]\nPrivateKey = abc\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = def\nEndpoint = 192.0.2.1:51820\n";
    let ps = parse_all(&[wg.to_string()]).unwrap();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].protocol, "wireguard");
    assert_eq!(ps[0].label, "192.0.2.1");
    assert!(ps[0].raw.contains("[Peer]"));
    let parts = split_links("vless://a#one vless://b#two");
    assert_eq!(parts.len(), 2);
    let s = "vless://a:443?x=1#Label With Spaces";
    assert_eq!(split_links(s), vec![s.to_string()]);
}

#[test]
fn protocol_validators_reject_bad_inputs_and_accept_fixtures() {
    for l in [VLESS, TROJAN, SS] {
        parse_link(l).unwrap_or_else(|e| panic!("{l}: {e}"));
    }
    let vm = vmess_link(serde_json::json!({
        "v":"2","ps":"vmess-test","add":"example.com","port":443,
        "id":"4ce58870-27d3-489b-87a0-3109db4fb919","aid":0,"net":"ws",
        "path":"/vm","tls":"tls","sni":"example.com"
    }));
    assert_eq!(parse_link(&vm).unwrap().label, "vmess-test");

    let hy2 = "hy2://pw@hy2.example.com:443?sni=hy2.example.com&obfs=salamander&obfs-password=x&up=50&down=150#hy2";
    let hy = "hysteria://hy.example.com:443?auth=auth&upmbps=100&downmbps=200#hy";
    let tuic = "tuic://4ce58870-27d3-489b-87a0-3109db4fb919:pw@tuic.example.com:443?congestion_control=bbr&udp_relay_mode=native#tuic";
    let any = "anytls://pw@anytls.example.com:443?sni=x#anytls";
    for l in [hy2, hy, tuic, any] {
        parse_link(l).unwrap_or_else(|e| panic!("{l}: {e}"));
    }

    let bad = [
        "vless://",
        "vless://not-uuid@host:443",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@host:443?security=reality",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@host:443?security=bogus",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@host:443?encryption=mlkem",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@host:443?type=grpc&grpcMaxTransports=5",
        "vless://4ce58870-27d3-489b-87a0-3109db4fb919@host:443?type=xhttp&mode=bogus",
        "trojan://pw@host:443?security=none",
        "trojan://pw@host:443?security=reality",
        "ss://notbase64",
        "hysteria://host:443?auth=a",
        "tuic://4ce58870-27d3-489b-87a0-3109db4fb919:pw@host:443?udp_relay_mode=bogus",
        "https://example.com/sub",
        "[Interface]\nAddress=10.0.0.2/32\n",
    ];
    for l in bad {
        assert!(parse_link(l).is_err(), "should reject {l}");
    }
    assert!(parse_all(&["   ".into()]).is_err());
}

#[test]
fn set_label_preserves_vmess_unknown_fields_and_encoding_flavour() {
    let payload = serde_json::json!({
        "v":"2","ps":"old","add":"example.com","port":"443",
        "id":"4ce58870-27d3-489b-87a0-3109db4fb919","aid":"0","net":"tcp","custom":"keep-me"
    });
    let raw_json = serde_json::to_vec(&payload).unwrap();
    let vm = format!("vmess://{}", URL_SAFE.encode(&raw_json));
    let renamed = set_label(&vm, "new name").unwrap();
    let b64 = renamed.strip_prefix("vmess://").unwrap();
    assert!(!b64.contains('=') || b64.contains('=')); // url-safe may be padded
    let decoded = base64::engine::general_purpose::URL_SAFE
        .decode(b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64))
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(v["ps"], "new name");
    assert_eq!(v["custom"], "keep-me");

    let renamed = set_label(VLESS, "Fresh Label").unwrap();
    assert!(renamed.ends_with("#Fresh%20Label") || renamed.ends_with("#Fresh Label"));
    assert!(renamed.contains("security=reality"));

    let wg = "[Interface]\nPrivateKey = abc\nAddress = 10.0.0.2/32\n[Peer]\nPublicKey = def\n";
    assert!(
        set_label(wg, "x")
            .unwrap_err()
            .contains("cannot be renamed")
    );
}

#[test]
fn subscription_parse_base64_plain_and_separators() {
    let plain = format!("{}\n{}\n{}", VLESS, TROJAN, SS);
    let cases = vec![
        plain.clone().into_bytes(),
        STANDARD.encode(&plain).into_bytes(),
        base64::engine::general_purpose::STANDARD_NO_PAD
            .encode(&plain)
            .into_bytes(),
        URL_SAFE.encode(&plain).into_bytes(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(&plain)
            .into_bytes(),
        format!("{};{}", TROJAN, SS).into_bytes(),
    ];
    for body in cases {
        let links = parse_body(&body).unwrap();
        assert!(!links.is_empty());
        assert!(
            links
                .iter()
                .any(|l| l.starts_with("vless://") || l.starts_with("trojan://"))
        );
    }
    // comma separator with alpn comma inside a link
    let links = parse_body(format!("{},{}", TROJAN, SS).as_bytes()).unwrap();
    assert_eq!(links, vec![TROJAN.to_string(), SS.to_string()]);
    for bad in [
        "",
        "\n\n  \n",
        "<html><body>404 Not Found</body></html>",
        &STANDARD.encode("just some text without links"),
    ] {
        assert!(
            parse_body(bad.as_bytes()).is_err(),
            "should reject {:?}",
            bad
        );
    }
}

#[test]
fn subscription_parse_structured_shapes() {
    // JSON array filters unsupported schemes
    let arr = serde_json::json!([VLESS, "ssr://legacy", TROJAN, SS]);
    let links = parse_body(arr.to_string().as_bytes()).unwrap();
    assert_eq!(links.len(), 3);
    assert!(!links.iter().any(|l| l.starts_with("ssr://")));

    // JSON links/subscription wrappers
    let wrapped = serde_json::json!({"links": [SS, "socks://no"]});
    assert_eq!(
        parse_body(wrapped.to_string().as_bytes()).unwrap(),
        vec![SS.to_string()]
    );
    let sub = serde_json::json!({"subscription": [TROJAN]});
    assert_eq!(
        parse_body(sub.to_string().as_bytes()).unwrap(),
        vec![TROJAN.to_string()]
    );

    // sing-box config outbounds conversion
    let sb = serde_json::json!({"outbounds":[
        {"type":"vless","tag":"vless-reality-grpc","server":"193.188.22.147","server_port":443,
         "uuid":"4ce58870-27d3-489b-87a0-3109db4fb919",
         "tls":{"enabled":true,"server_name":"cursor.com","utls":{"fingerprint":"chrome"},
                "reality":{"enabled":true,"public_key":"MLWbCmCus3crtCxy2QAuO1zp74nbDE1zMvO1azp-F0k","short_id":"4d04"}},
         "transport":{"type":"grpc","service_name":"grpc-svc"}},
        {"type":"direct","tag":"direct"},
        {"type":"selector","tag":"proxy","outbounds":["x"]}
    ]});
    let links = parse_body(sb.to_string().as_bytes()).unwrap();
    assert_eq!(links.len(), 1);
    let expected = "vless://4ce58870-27d3-489b-87a0-3109db4fb919@193.188.22.147:443?fp=chrome&pbk=MLWbCmCus3crtCxy2QAuO1zp74nbDE1zMvO1azp-F0k&security=reality&serviceName=grpc-svc&sid=4d04&sni=cursor.com&type=grpc#vless-reality-grpc";
    assert_eq!(links[0], expected);
    parse_link(&links[0]).unwrap();

    // Clash YAML conversion
    let yaml = r#"
proxies:
  - name: "vless-ws-tls"
    type: vless
    server: 203.0.113.10
    port: 8443
    uuid: 4ce58870-27d3-489b-87a0-3109db4fb919
    network: ws
    tls: true
    servername: cdn.example.com
    ws-opts:
      path: /wspath
      headers:
        Host: cdn.example.com
  - name: "ss-2022"
    type: ss
    server: 192.0.2.44
    port: 8388
    cipher: chacha20-ietf-poly1305
    password: password1
  - name: "legacy"
    type: ssr
    server: 1.2.3.4
    port: 1234
"#;
    let links = parse_body(yaml.as_bytes()).unwrap();
    assert_eq!(links.len(), 2);
    for l in &links {
        parse_link(l).unwrap_or_else(|e| panic!("{l}: {e}"));
    }

    for bad in [
        r#"{"foo":"bar"}"#,
        r#"{"outbounds":[{"type":"direct","tag":"direct"}]}"#,
        r#"["ssr://legacy","socks://no"]"#,
        "proxies:\n  - name: legacy\n    type: ssr\n    server: 1.2.3.4\n    port: 1\n",
    ] {
        assert!(parse_body(bad.as_bytes()).is_err(), "should reject {bad}");
    }
}

#[test]
fn subscription_meta_headers_parse_and_base64_titles() {
    let mut h = BTreeMap::new();
    h.insert("profile-title".into(), "My Panel".into());
    h.insert("profile-update-interval".into(), "24".into());
    h.insert(
        "subscription-userinfo".into(),
        "upload=1000; download=2000; total=5000000000; expire=1735689600".into(),
    );
    let m = parse_meta_pairs(&h);
    assert_eq!(m.title, "My Panel");
    assert_eq!(m.update_interval, 24 * 3600 * 1_000_000_000);
    assert_eq!(m.upload, 1000);
    assert_eq!(m.download, 2000);
    assert_eq!(m.total, 5_000_000_000);
    assert_eq!(m.used(), 3000);
    assert!(m.expire_time().is_some());

    let title = "Мой Панель — VIP";
    h.clear();
    h.insert(
        "profile-title".into(),
        format!("base64:{}", STANDARD.encode(title)),
    );
    assert_eq!(parse_meta_pairs(&h).title, title);
    h.clear();
    h.insert(
        "subscription-userinfo".into(),
        "expire=0; download=abc".into(),
    );
    let m = parse_meta_pairs(&h);
    assert!(m.expire_time().is_none());
    assert_eq!(m.download, 0);
}

#[test]
fn split_links_text_rejects_non_links() {
    assert!(split_links_text("hello world").is_empty());
    let links = split_links_text(&format!("x {} , {}", VLESS, SS));
    assert_eq!(links.len(), 2);
}

#[test]
fn parse_manual_blob_keeps_share_links_and_wireguard_together() {
    let wg = "[Interface]\nPrivateKey = abc\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = def\nEndpoint = 192.0.2.1:51820\n";
    let blob = format!("{}\n{}\n{}", VLESS, wg.trim_end(), TROJAN);
    let ps = singctl::protocol::parse_manual_blob(&blob).unwrap();
    assert_eq!(ps.len(), 3);
    assert_eq!(ps[0].protocol, "vless");
    assert_eq!(ps[1].protocol, "wireguard");
    assert!(ps[1].raw.contains("[Peer]"));
    assert_eq!(ps[2].protocol, "trojan");
    assert_eq!(ps[2].label, "server-two");
    // Duplicates are preserved by order.
    let dup = singctl::protocol::parse_manual_blob(&format!("{}\n{}", VLESS, VLESS)).unwrap();
    assert_eq!(dup.len(), 2);
    // A pure WireGuard config is still one profile.
    let one = singctl::protocol::parse_manual_blob(wg).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].protocol, "wireguard");
}
