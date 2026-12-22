# v1.17.0 compatibility notes (service/CLI)

`singctl.1` preserves the v1.17.0 man page flag documentation/roff structure/parity (all long flags
remain documented) while updating the description/notes for the native Rust engine linked by
default, GPUI GUI (no automatic service start on open/Finder/preview/relaunch; UI starts daemon on
explicit actions), Finder `SINGCTL_GUI_LAUNCH=1` launch, on-demand `--daemon` off guard, update
subcommands, `SINGCTL_CONFIG_DIR`, SOCKS5 UDP ASSOCIATE with DNS names forwarded through the tunnel,
native in-process TUN/VPN mode (macOS/Linux; `tun-rs` + `netstack-smoltcp`), DNS interception,
route transactions with egress bypass, network-change resets, and explicit fail-closed limits
(unsupported protocol UDP fails with a specific error and no direct egress; VPN needs macOS root or
Linux root/CAP_NET_ADMIN and real privileged acceptance remains a VM/manual gap).

The production adapter lives in `src/engine_bridge.rs` (`singctl_engine::connect` /
`singctl_engine::connect_udp` plus engine network generation). A `--no-default-features` build
(feature `engine` off) still fails closed with `ENGINE_UNAVAILABLE_MESSAGE`; no supplemental
reintegration artifacts are needed.

Formats implemented from v1.17.0 sources (synthetic tests live in `tests/`):

* Control socket (`internal/control`): one request line `CMD[ arg]\n` (case-insensitive command,
  first-space argument split), reply line `ERR <msg>\n` or verbatim reply + newline; fast deadline
  15 s; slow deadline 3 min for `SUB-LIST/ADD/REMOVE/UPDATE` and `SYSPROXY-STATUS/SET/CONFIG/IMPORT`;
  `instance.json` pretty JSON with `pid/mode/log_path/control_socket/clash_api_addr/clash_secret/
  started_at` (omitempty clash fields); socket `control.sock`, lock `instance.lock` (flock, inode
  verified on adopt via a private inherited descriptor >=64, pinned `SINGCTL_CONFIG_DIR`).
  `STATUS` retains all 1.17 fields and adds optional `version` for update restart verification.
  Peer UID verified on accept.
* Profile store (`internal/profile`): `profile.txt` (trimmed, newline-joined manual links, duplicates
  kept), `subscriptions.json` (pretty JSON, 0600, empty removes file, corrupt names path),
  `firewall.json` (same), `sysproxy.ini` raw bytes, `vpn-fail-closed` `0|1`, `autostart-mode.txt`
  `off|proxy|vpn`, `intro-shown`. Go JSON HTML escaping (`&`→`\u0026`, `<`, `>`) is reproduced.
* Subscription model/parser (`internal/sub`): plain/base64 lists (std/URL, padded/unpadded,
  whitespace-wrapped), comma/semicolon/CRLF separators anchored on next scheme, structured JSON
  arrays/`links`/`subscription` and sing-box `outbounds`, Clash YAML `proxies`, metadata headers
  (`profile-title` incl. `base64:`, `profile-update-interval`, `subscription-userinfo`), v2rayNG UA,
  4 MiB cap, direct→local-HTTP-proxy fallback, 15 s per attempt.
* Protocol parsing/relabeling (`internal/protocol`): vless/vmess/trojan/ss (SIP002/legacy)/
  hysteria/hysteria2 (hy/hy2)/tuic/anytls links + WireGuard INI; scheme-anchored link splitting
  preserving labels with spaces; vmess base64 JSON relabel preserving unknown fields and base64
  flavour; WireGuard relabel refused.
* Firewall rules (`internal/firewall`): `{id,action,domain,cidr,process}` exact-one-match, action
  `block|allow`, CIDR validated, order preserved, unknown fields preserved.
* Settings (`internal/notify.Settings`): capitalized JSON field names, `VPNFailClosed` optional
  pointer; defaults `127.0.0.1:9090` Clash API, `3m` probe interval, 50 ms tolerance, autostart off.
* Failover/proxy group (`internal/app`): tags `proxy-N`, selector `proxy` with members
  `auto,proxy-0..`; `available=false` for <2 servers; manual selection persisted (new `state.json`);
  URLTest timeout vs fast response distinguished (`delay=0`+error vs `delay_ms>=1`, empty error).
* Connections payload (`internal/clashapi`): states `no_mode/api_disabled/api_unreachable/idle/
  active`; rows sorted/aggregated into apps/dests with `?` bucket for empty names.
* CLI (`cmd/singctl`): all v1.17 flags, Go flag parsing (dash/equals/repeatable/stop at first
  positional/`--`), env defaults after `.env`/`--env-file`, validation/error strings, remote
  headless mode via control socket, daemon lock handoff fd 3, daemon argv omits key (and also omits Clash secret, passing it via environment instead of argv),
  log rotation at 8 MiB. GUI launch (`gui` or Finder `SINGCTL_GUI_LAUNCH=1` no-arg) runs outside
  Tokio and does not create a service or files; preview also has no effects. On-demand `--daemon`
  without explicit mode starts/stays off even with saved autostart/state; macOS packaging template
  sets the Finder marker (`rust/platform/packaging/macos/Info.plist.template`, checked statically).
