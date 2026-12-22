use std::io;

use singctl_engine::parse::{Params, parse_link, set_label};
use singctl_engine::{connect, connect_udp};

const UUID: &str = "4ce58870-27d3-489b-87a0-3109db4fb919";

fn assert_unsupported(res: io::Result<impl Sized>, needle: &str) {
    let err = match res {
        Ok(_) => panic!("expected explicit unsupported error containing {needle:?}"),
        Err(e) => e,
    };
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
    assert!(
        err.to_string()
            .to_lowercase()
            .contains(&needle.to_lowercase()),
        "error {err:?} should mention {needle:?}"
    );
}

#[tokio::test]
async fn unsupported_features_fail_closed_with_specific_errors() {
    // Unknown VLESS flows still fail closed; XTLS Vision TCP is covered by the
    // synthetic Vision interop suite, while Vision UDP/mux.cool stays explicit.
    let vision = format!(
        "vless://{UUID}@127.0.0.1:1?security=tls&sni=example.com&flow=xtls-rprx-vision#vision"
    );
    let profile = parse_link(&vision).unwrap();
    let Params::Vless(params) = &profile.params else {
        panic!()
    };
    assert_eq!(params.flow, "xtls-rprx-vision");
    assert_unsupported(connect_udp(&vision, "example.test", 53).await, "mux.cool");

    let bad_flow = format!("vless://{UUID}@127.0.0.1:1?flow=unknown-flow#v");
    assert_unsupported(
        connect(&bad_flow, "example.test", 80).await,
        "unsupported flow",
    );

    // VMess legacy alterId is parsed and rejected explicitly rather than
    // silently downgrading the handshake.
    let json = serde_json::json!({
        "v":"2","ps":"legacy","add":"127.0.0.1","port":"1","id":UUID,
        "aid":4,"scy":"auto","net":"tcp"
    });
    let link = format!(
        "vmess://{}",
        base64::engine::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            serde_json::to_vec(&json).unwrap()
        )
    );
    let parsed = parse_link(&link).unwrap();
    let Params::Vmess(vp) = &parsed.params else {
        panic!()
    };
    assert_eq!(vp.alter_id, 4);
    assert_unsupported(connect(&link, "example.test", 80).await, "alterId");

    // Shadowsocks SIP003 plugins are parsed but not executed by the native
    // engine (no external plugin processes).
    let ss_plugin =
        "ss://YWVzLTI1Ni1nY206cGx1Z2lucGFzcw==@127.0.0.1:1/?plugin=obfs-local%3Bobfs%3Dtls#p";
    let parsed = parse_link(ss_plugin).unwrap();
    let Params::Shadowsocks(sp) = &parsed.params else {
        panic!()
    };
    assert_eq!(sp.plugin, "obfs-local");
    assert_unsupported(connect(ss_plugin, "example.test", 80).await, "plugin");

    // WireGuard now uses a native data plane; its parse/label contract stays
    // strict and relabeling remains refused. WireGuard data transfer is covered
    // by the synthetic-peer interop suite.
    let wg = "[Interface]\nPrivateKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\nAddress = 10.0.0.2/32\n[Peer]\nPublicKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\nEndpoint = 127.0.0.1:1\nAllowedIPs = 0.0.0.0/0\n";
    let parsed = parse_link(wg).unwrap();
    assert_eq!(parsed.protocol.name(), "wireguard");

    // XHTTP unsupported knobs fail closed explicitly.
    let xhttp = format!(
        "vless://{UUID}@127.0.0.1:1?type=xhttp&path=%2Fx&extra=%7B%22xPaddingMethod%22%3A%22tokenish%22%7D#x"
    );
    assert_unsupported(connect(&xhttp, "example.test", 80).await, "tokenish");

    // Relabeling WireGuard is explicitly refused.
    let err = set_label(wg, "name").unwrap_err();
    assert_eq!(err.kind, singctl_engine::ParseErrorKind::CannotRelabel);
}
