//! Native Rust network engine for singctl.
//!
//! Public contracts:
//! * [`connect`] opens a real protocol connection through the parsed share link
//!   to `(host, port)` and returns a bidirectional [`Stream`].
//! * [`connect_udp`] opens a connected UDP relay through the proxy.
//! * [`parse_link`], [`parse_all`], [`set_label`] and [`Registry`] implement the
//!   full share-link/config parsing surface of singctl 1.17.0.
//! * [`network`] exposes network-change hooks and generation checks.
//! * [`urltest`] and [`egress`] provide URLTest health checks and selection.

use std::io;

pub mod egress;
pub mod network;
pub mod parse;
pub mod protocol;
pub mod stream;
pub mod tls;
pub mod transport;
pub mod urltest;
pub(crate) mod vision;
pub mod wire;

pub use parse::{
    AnyTlsParams, Hysteria2Params, HysteriaParams, Params, ParseError, ParseErrorKind, Profile,
    Protocol, RealityParams, Security, ShadowsocksParams, TlsParams, TransportParams,
    TransportType, TrojanParams, TuicParams, VlessParams, VmessParams, WireGuardParams,
    WireGuardPeer, parse_all, parse_link, schemes, set_label,
};
pub use stream::{Datagram, PacketSession, Stream};

/// Registry facade mirroring the 1.17.0 protocol registry semantics.
#[derive(Debug, Clone, Default)]
pub struct Registry;

impl Registry {
    pub fn new() -> Self {
        Self
    }

    pub fn schemes(&self) -> Vec<&'static str> {
        parse::schemes()
    }

    pub fn parse(&self, raw: &str) -> Result<Profile, ParseError> {
        parse::parse_link(raw)
    }

    pub fn parse_all(&self, raws: &[String]) -> Result<Vec<Profile>, ParseError> {
        parse::parse_all(raws)
    }

    pub fn set_label(&self, raw: &str, label: &str) -> Result<String, ParseError> {
        parse::set_label(raw, label)
    }
}

/// Connect to `(host, port)` through the server described by `link`.
///
/// The link is parsed strictly; unsupported protocol features fail with a
/// specific `io::ErrorKind::Unsupported` error and never fall back to direct.
pub async fn connect(link: &str, host: &str, port: u16) -> io::Result<Box<dyn Stream>> {
    let profile = parse::parse_link(link)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    connect_profile(&profile, host, port).await
}

/// Connect using an already-parsed profile.
pub async fn connect_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Stream>> {
    match profile.protocol {
        Protocol::Vless => protocol::vless::connect_profile(profile, host, port).await,
        Protocol::Vmess => protocol::vmess::connect_profile(profile, host, port).await,
        Protocol::Trojan => protocol::trojan::connect_profile(profile, host, port).await,
        Protocol::Shadowsocks => protocol::shadowsocks::connect_profile(profile, host, port).await,
        Protocol::AnyTls => protocol::anytls::connect_profile(profile, host, port).await,
        Protocol::Hysteria2 => protocol::hysteria2::connect_profile(profile, host, port).await,
        Protocol::Hysteria => protocol::hysteria::connect_profile(profile, host, port).await,
        Protocol::Tuic => protocol::tuic::connect_profile(profile, host, port).await,
        Protocol::WireGuard => protocol::wireguard::connect_profile(profile, host, port).await,
    }
}

/// Open a connected UDP relay to `(host, port)` through the server in `link`.
pub async fn connect_udp(link: &str, host: &str, port: u16) -> io::Result<Box<dyn Datagram>> {
    let profile = parse::parse_link(link)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    connect_udp_profile(&profile, host, port).await
}

/// Open a connected UDP relay using an already-parsed profile.
pub async fn connect_udp_profile(
    profile: &Profile,
    host: &str,
    port: u16,
) -> io::Result<Box<dyn Datagram>> {
    match &profile.params {
        Params::Vless(params) => protocol::vless::connect_datagram(profile, host, port)
            .await
            .inspect_err(|_e| {
                let _ = params;
            }),
        Params::Vmess(_) => protocol::vmess::connect_udp(profile, host, port).await,
        Params::Trojan(params) => protocol::trojan::connect_udp(params, host, port).await,
        Params::Shadowsocks(_) => protocol::shadowsocks::connect_udp(profile, host, port).await,
        Params::Hysteria2(params) => protocol::hysteria2::connect_udp(params, host, port).await,
        Params::Hysteria(params) => protocol::hysteria::connect_udp(params, host, port).await,
        Params::Tuic(params) => protocol::tuic::connect_udp(params, host, port).await,
        Params::AnyTls(params) => protocol::anytls::connect_udp(params, host, port).await,
        Params::WireGuard(_) => protocol::wireguard::connect_udp(profile, host, port).await,
    }
}

/// Names of protocol/transport combinations implemented natively, for diagnostics.
pub fn capability_report() -> serde_json::Value {
    serde_json::json!({
        "version": "1.18.0-dev.0",
        "protocols": ["vless", "vmess", "trojan", "shadowsocks", "anytls", "hysteria", "hysteria2", "tuic", "wireguard"],
        "transports": ["tcp", "tls", "reality", "ws", "grpc", "http", "xhttp"],
        "tls_client": true,
        "reality_client": true,
        "stream_tcp": ["vless", "vmess", "trojan", "shadowsocks", "anytls", "hysteria", "hysteria2", "tuic", "wireguard"],
        "stream_udp": ["vless", "vmess", "trojan", "shadowsocks", "anytls", "hysteria2", "hysteria", "tuic", "wireguard"],
        "vless_transports": ["tcp", "tls", "reality", "ws", "grpc", "http", "xhttp"],
        "vless_flows": ["xtls-rprx-vision"],
        "vmess_transports": ["tcp", "tls", "ws", "grpc", "http"],
        "trojan_transports": ["tcp", "tls", "reality", "ws", "grpc", "http"],
        "xhttp_wire": true,
        "xhttp_modes": ["packet-up", "stream-up", "stream-one"],
        "xhttp_http_versions": ["http/1.1", "h2"],
        "xhttp_unsupported": ["xPaddingMethod=tokenish", "non-path session/seq placement", "non-body uplinkDataPlacement", "HTTP/3 alpn=h3"],
        "grpc_pool": true,
        "grpc_pool_default": 2,
        "grpc_pool_range": [1, 4],
        "http2_grpc_pool_default": 2,
        "xtls_vision": true,
        "xtls_vision_udp_mux": false,
        "vmess_alter_id_legacy": false,
        "shadowsocks_sip003_plugins": false,
        "hysteria_v1_xplus_obfs": true,
        "anytls_udp_uot": true,
        "anytls_uot_protocol": "sing-box udp-over-tcp v2 (Datagram mode)",
        "wireguard_data_transfer": true,
        "wireguard_data_plane": "boringtun + smoltcp userspace stack (no TUN/NIC/sidecar)",
        "missing_acceptance": [
            "VLESS flow=xtls-rprx-vision over UDP (requires mux.cool; fails closed explicitly)",
            "VMess alterId > 0 legacy AES-CFB (fails closed explicitly)",
            "Shadowsocks SIP003 plugins (fail closed explicitly)",
            "REALITY live external server matrix (env-selected local Xray 26.7.11/26.7.28/26.9.9 tcp/grpc/xhttp oracle tests exist under tests/reality_xray_interop.rs; no live external endpoints)",
            "Live external server interop for XTLS Vision, AnyTLS UoT, Hysteria xplus and WireGuard (local synthetic protocol/peer tests only)"
        ]
    })
}
