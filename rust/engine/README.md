# singctl-engine

Native Rust network engine for `singctl` (crate `singctl-engine`, version
`1.18.0-dev.0`). It is a standalone crate (no Cargo workspace) implementing
share-link/config parsing, transports, all nine protocols, URLTest/egress and
network-reset hooks behind the public contracts consumed by
`rust/src/engine_bridge.rs`:

* `connect(link, host, port) -> io::Result<Box<dyn Stream>>`
* `connect_profile(profile, host, port)`
* `connect_udp(link, host, port)` / `connect_udp_profile(profile, host, port)`
* `Stream`, `Datagram`, `PacketSession`
* `network::{network_generation, notify_network_change, subscribe_network_changes, NetworkEvent}`
* parsing (`parse_link`, `parse_all`, `set_label`, `Registry`) and
  `urltest` / `egress` helpers.

Unsupported protocol features fail closed with an `io::ErrorKind::Unsupported`
(or specific validation) error; there is no silent fallback to a direct
connection or downgraded handshake. No external testing, live services, real
keys/configs or OS TUN/NIC devices are used.

## Verification commands

Run from `rust/engine` with the crate-local target directory:

```bash
cargo fmt --check
CARGO_BUILD_JOBS=3 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=3 cargo test --tests -- --test-threads=1
CARGO_BUILD_JOBS=3 cargo build
```

### Optional REALITY Xray interop matrix

`tests/reality_xray_interop.rs` is environment-selected and is a no-op when
the variables are unset. Point it at local reference binaries; paths may be
relative to `rust/engine` or absolute:

```bash
XRAY_BIN_26_7_11=target/test-oracles/xray-26.7.11 \
XRAY_BIN_26_7_28=target/test-oracles/xray-26.7.28 \
XRAY_BIN_26_9_9=target/test-oracles/xray-26.9.9 \
CARGO_BUILD_JOBS=3 cargo test --test reality_xray_interop -- --test-threads=1
```

Each configured binary runs all three VLESS transports (`tcp`, `grpc`,
`xhttp`) against a loopback Xray VLESS/REALITY inbound with a synthetic UUID,
X25519 keypair and short ID, a loopback TLS fallback destination and a
loopback echo target. Temporary configs/logs stay under `target/test-tmp/`;
the tests do not download, bundle or execute anything else, never use real
keys or external endpoints, and redact the synthetic private key from failure
output. `reality_xray_bad_short_id_rejected` checks all configured
binaries/transports, and `reality_xray_old_client_version_rejected` checks the
`26.7.11` minimum-client-version boundary.

R7 compatibility findings:

* `shaped-rustls` `FixedX25519KeyShare` requires the `aws_lc_rs` feature and
  the `aws_lc_rs` provider. With the previous `ring` provider REALITY
  handshakes failed with `tls: unexpected error: fixed X25519 key share
  requires the aws_lc_rs feature`.
* The REALITY ClientHello offers `X25519MLKEM768` and `X25519` key shares
  with the same fixed X25519 component. `src/tls.rs` rebuilds the provider
  `kx_groups` from the direct `aws_lc_rs::kx_group` re-exports so
  `shaped-rustls`'s pointer-identity check takes its real ML-KEM +
  fixed-X25519 path. Xray 26.7.11/26.7.28 and 26.9.9 accept the resulting
  ClientHello; 26.9.9 requires the hybrid share to be present.
* Xray's REALITY server may omit ALPN for gRPC/XHTTP. The gRPC and XHTTP h2
  paths accept an absent ALPN or `h2` and still reject an explicit non-`h2`
  ALPN; ordinary TLS still requires `h2` for h2 transports.
* The first connection to a fresh Xray REALITY server can wait about five
  seconds while Xray probes post-handshake record lengths against its
  fallback destination; this is server-side test-oracle behavior, not an
  engine stall.

## Native implementation / evidence matrix

| Area | Native implementation | Local test evidence | Missing acceptance / fail-closed |
|---|---|---|---|
| Parsing (all 9 schemes/configs) | `src/parse.rs`: VLESS, VMess, Trojan, Shadowsocks (SIP002/legacy/2022), AnyTLS, Hysteria v1, Hysteria2, TUIC, WireGuard INI; label preservation/relabel restrictions | `conformance_all_nine_protocols`, `rejects_invalid_links`, `parse_all_splits_links_preserving_labels_with_spaces`, `shadowsocks_formats`, `vmess_flavours_and_relabel`, `vless_transport_and_grpc_default`, `url_and_wire_addresses` | Invalid links/fields return structured parse errors; WireGuard relabel refused |
| VLESS | TCP/TLS, REALITY client, WS, gRPC, HTTP/1.1, HTTP/2, XHTTP (packet-up/stream-up/stream-one), VLESS TCP+UDP | `vless_tcp_tls_ws_grpc_http1_http2_interop`, `vless_udp_and_trojan_udp_interop`, `xhttp_http1_all_modes_interop`, `xhttp_http2_all_modes_interop` | Unknown VLESS flows fail closed with "unsupported flow"; Vision over UDP requires mux.cool and fails closed explicitly |
| VLESS XTLS Vision | `src/vision.rs` + `src/protocol/vless.rs`: UUID/header padding frames, CONTINUE/END/DIRECT state machines, inner TLS ClientHello/ServerHello filtering, TLS 1.3 DIRECT switch, raw pass-through after END/DIRECT, canonical `-udp443` addon handling | `vless_xtls_vision_non_tls_payload_interop` (END + raw), `vless_xtls_vision_inner_tls13_direct_interop` (UUID, long padding, CONTINUE→DIRECT, TLS 1.3 ServerHello detection) | Vision UDP/mux.cool fail closed; live Xray server matrix not run (local synthetic wire mock only) |
| VMess | AEAD VMess TCP+UDP, AES-128-GCM / ChaCha20-Poly1305 / none, WS/gRPC/HTTP/TLS; KDF checked against independent Go vectors | `vmess_aes_gcm_and_chacha_interop`, `kdf_known_reference_values` | `alterId > 0` legacy AES-CFB fails closed explicitly |
| Trojan | TLS/REALITY, WS/gRPC/HTTP, TCP + UDP framing | `trojan_tls_interop`, `trojan_tls_udp_interop`, `vless_udp_and_trojan_udp_interop` | Invalid auth/transport ALPN fails explicitly |
| Shadowsocks | SIP002/legacy/2022 AEAD TCP + UDP via `shadowsocks` crate (`ss://` parsing and UDP relay) | `shadowsocks_gcm_and_2022_interop`, `shadowsocks_udp_gcm_and_2022_interop`, `shadowsocks_formats` | SIP003 plugin execution fails closed explicitly; unknown cipher fails Unsupported |
| AnyTLS TCP | TLS auth header, settings, framing, stream 1, background upload/download, SYNACK/ALERT handling | `anytls_tls_interop` | Custom frames beyond supported commands are ignored as protocol allows; no live server matrix |
| AnyTLS UDP/UoT | `src/protocol/anytls.rs`: sing-box UoT v2 Datagram mode (`sp.v2.udp-over-tcp.arpa:0`, `isConnect=0` request, SOCKS5 request address, per-packet UoT AddrParser 0x00/0x01/0x02, PSH frame reassembly, error SYNACK/ALERT propagation) | `anytls_uot_udp_interop`: domain + IPv4 destination, split PSH reply reassembly, source-address parsing, error SYNACK | UoT Connect mode (`isConnect=1`) and UoT v1 are not emitted; live upstream matrix not run |
| Hysteria v1 | QUIC (`quinn`), v1 auth/handshake, rate headers, TCP stream + UDP associate/datagram fragmentation; xplus UDP obfuscation over `quinn::AsyncUdpSocket` (16-byte salt + SHA-256(password||salt) repeating XOR, matching sing-quic `XPlusPassword`) | `hysteria_v1_tcp_and_udp_interop`, `hysteria_v1_xplus_obfs_interop` (loopback xplus decode/encode UDP proxy around quinn server), `xplus_matches_go_reference_wire_transform` (independent vector) | Live Hysteria v1 server matrix not run; `obfs` is treated as xplus password as in sing-box (no separate mode switch) |
| Hysteria2 | `rsteria2` QUIC/H3 client, TCP + UDP, Salamander/obfs, bandwidth/SNI/insecure | `hysteria2_tcp_and_udp_interop` | Server must enable UDP relay for `connect_udp`; otherwise Unsupported explicitly |
| TUIC | Native `quinn` v5 client, auth, TCP stream, native QUIC datagram UDP and UDP-over-stream fragmentation, heartbeat | `tuic_tcp_and_udp_interop` | QUIC datagram unavailable in native mode fails Unsupported explicitly |
| WireGuard | Native data plane: `boringtun` Noise/WireGuard state machine + `smoltcp` medium-IP userspace stack; parses PrivateKey/Address/MTU/ListenPort/DNS/Peer PublicKey/PresharedKey/Endpoint/AllowedIPs/PersistentKeepalive; longest-prefix peer routing, inbound source AllowedIPs checks, DNS A/AAAA through tunnel (hickory-proto), endpoint DNS bootstrap, authenticated endpoint roaming, profile endpoint change via runtime key, generation+reset hook clearing cached runtimes, ListenPort socket binding, MTU caps inner segmentation, TCP/UDP bridging to `Stream`/`Datagram` | `wireguard_tcp_udp_dns_interop_with_synthetic_peer` (TCP large payload, UDP, DNS-resolved TCP/UDP, MTU), `wireguard_multiple_peers_longest_prefix_endpoint_and_reset`, `wireguard_endpoint_roaming_uses_authenticated_source`, `wireguard_profile_fields_listen_port_keepalive_default_allowed_ips`, `wireguard_allowed_ips_and_dns_fail_closed`, `wireguard_profile_validation_errors` | Synthetic `boringtun`+`smoltcp` loopback peer tests only; live upstream peer matrix not run. No OS TUN/NIC/sidecar. No IPv4 fragmentation support in inner stack (smoltcp `proto-ipv4-fragmentation` disabled); DNS uses A when IPv4 Address is configured, else AAAA |
| Transports | TCP/TLS (shaped-rustls with aws-lc-rs; upstream rustls for QUIC servers), REALITY client seal/verify with fixed X25519 + X25519MLKEM768 ClientHello, WS, HTTP/1.1, HTTP/2, gRPC bounded pool (default 2, explicit 1..4), XHTTP HTTP/1.1 + h2 | `tls::tests::*`, `vless_tcp_tls_ws_grpc_http1_http2_interop`, `grpc_pool_bounds_connections_and_resets_on_network_change`, `xhttp_*_interop`, `xhttp_settings_fail_closed_for_unsupported_placements`, env-selected `reality_xray_26_7_11_tcp_grpc_xhttp`, `reality_xray_26_7_28_tcp_grpc_xhttp`, `reality_xray_26_9_9_tcp_grpc_xhttp`, `reality_xray_bad_short_id_rejected`, `reality_xray_old_client_version_rejected` | REALITY oracle matrix is optional (runs only when `XRAY_BIN_*` is set; no bundled binaries/live external endpoints); local TLS downgrade rejected; XHTTP HTTP/3 (`alpn=h3`), `tokenish` padding, non-path session/seq placement and non-body uplink placement fail closed explicitly |
| URLTest / Egress | `src/urltest.rs`, `src/egress.rs`: HTTP probes through proxy, timeout and <1ms clamp, tolerance, manual pin, stale-generation rejection | `urltest_probe_success_through_local_vless_and_timeout_distinguished`, `urltest_tolerance_manual_and_stale_generation`, `clamp_latency_rules` | Probe failure never selects/false-falls back to direct; `egress_selection_never_falls_back_to_direct` |
| Network reset hooks | `src/network.rs`: monotonic generation, DNS cache clear, reset hook dispatch, broadcast events; gRPC pool and WireGuard registry scoped by generation | `stale_network_generation_rejects_inflight`, `grpc_pool_bounds_connections_and_resets_on_network_change`, `wireguard_multiple_peers_longest_prefix_endpoint_and_reset` | Stale in-flight connection attempts return `Interrupted` "network changed during connection attempt" |

## Unsupported matrix (all fail closed)

The following intentionally remain explicit `Unsupported` errors and are
reported by `capability_report()`:

1. VLESS `flow=xtls-rprx-vision` over UDP / mux.cool.
2. VMess `alterId > 0` legacy AES-CFB.
3. Shadowsocks SIP003 plugins (no external plugin process).
4. XHTTP HTTP/3 (`alpn=h3`), `xPaddingMethod=tokenish`, non-default
   session/seq placement and non-body `uplinkDataPlacement`.
5. Live external REALITY endpoint matrix (optional loopback-only Xray
   26.7.11/26.7.28/26.9.9 `tcp`/`grpc`/`xhttp` oracle tests exist when
   `XRAY_BIN_*` is set; no binaries are bundled and no external endpoints are
   contacted).

WireGuard data transfer, AnyTLS UDP/UoT v2 Datagram mode, VLESS XTLS Vision
(TCP) and Hysteria v1 xplus obfuscation are implemented and covered by local
synthetic tests; live external server matrices remain outside the allowed
loopback-only verification scope.
