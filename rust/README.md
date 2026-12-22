# singctl 1.18.0-dev.0 (Rust / GPUI migration — service & CLI crate)

This is the root `singctl` package (binary `singctl` + library crate `singctl`) for the real
v1.17.0 → Rust migration. It is a **standalone Cargo package** (no `[workspace]`, edition 2024,
version `1.18.0-dev.0`). It owns the CLI, daemon/service lifecycle, control-socket IPC (all 43
verbs), secure profile store + v1.17 migration, proxy listeners, subscriptions, failover/URLTest,
mode lifecycle (proxy and native TUN/VPN), firewall, settings, logging, traffic/connections,
Clash-compatible API, and root integration of sibling crates under
`rust/{engine,ui,update,platform}` (the native engine is linked by default; VPN data plane uses
`tun-rs` + `netstack-smoltcp` in-process).

## Build & test

Run from `rust/` with the crate-local target directory (build jobs capped at 3):

```sh
cd rust
CARGO_BUILD_JOBS=3 cargo build            # default: engine, ui, platform, update
CARGO_BUILD_JOBS=3 cargo test             # all root integration tests incl. real-engine loopback
CARGO_BUILD_JOBS=3 cargo clippy --offline --all-targets -- -D warnings
# Fail-closed no-engine build slice (engine/ui/platform/update all disabled):
CARGO_BUILD_JOBS=3 cargo test --offline --locked --no-default-features
```

Features (sibling crates are optional path dependencies; all four are enabled by default):

| Feature | Sibling path | Effect |
| --- | --- | --- |
| `engine` (default) | `engine` (`singctl-engine`) | native protocols via `connect`/`connect_udp`, network generation/reset |
| `platform` (default) | `platform` (`singctl-platform`) | forwards `SYSPROXY-*`, `PROC-*`, `APP-*`; sysproxy hooks; network monitor |
| `update` (default) | `update` (`singctl-update`) | `singctl update <args>` and silent auto checks |
| `ui` (default) | `ui` (`singctl-ui`) | `singctl gui` and Finder launch invoke `singctl_ui::run()` |

**Engine integration.** `rust/Cargo.toml` enables the in-tree `singctl-engine` path dependency by
default (`default = ["engine", "ui", "platform", "update"]`). `engine_bridge::SystemConnector`
adapts `singctl_engine::connect` and `singctl_engine::connect_udp`; unsupported protocol features
return explicit errors and never fall back to direct egress. The optional `--no-default-features`
build keeps the fail-closed contract: `engine_available()` is false, `SystemConnector` returns
`ENGINE_UNAVAILABLE_MESSAGE`, `Service::open` publishes it in `STATUS.warning`, and proxy/VPN modes
fail closed with no listeners and no false success/protection. Root `[patch.crates-io]` patches
vendored `gpui` and `gpui-macros` to `ui/vendor/*` (needed for the repository Rust 1.99 toolchain);
`rust/Cargo.lock` reflects the path dependencies/patches including `singctl-engine`,
`singctl-update` and current engine `aws_lc_rs` feature resolution (latest UI uses the updater).
Root `[patch.crates-io]` and `rust/ui/Cargo.toml` also patch `gpui_platform_linux 0.3.0` to
`ui/vendor/gpui_platform_linux`: the upstream Linux backend calls unstable `str::trim_prefix` in
`src/linux/platform.rs` (`read_sysfs_hex_id`, sysfs GPU hint), which breaks the Rust 1.99
`rust:1.99-bookworm` ARM64 desktop build. The vendored minimal copy preserves Apache-2.0 license,
crate provenance, and all files are unmodified except that one call, replaced with the stable
equivalent `content.trim()` + `strip_prefix("0x").unwrap_or(trimmed)` (identical whitespace
handling and behavior); see `ui/vendor/gpui_platform_linux/README.md`. Both `rust/Cargo.lock` and
`rust/ui/Cargo.lock` resolve the path patch. All sibling crates remain standalone packages; nested
`Cargo.lock`/`target/`/`.cargo-ok` are ignored by `rust/.gitignore`, root `rust/Cargo.lock` is
retained.

### Linux desktop libraries (GPUI Wayland/X11)

The default `ui` feature builds the native GPUI Linux backend (`gpui_platform_linux`, Wayland and
X11 enabled). A service-only build without desktop libraries can use
`--no-default-features --features engine,platform,update`; `singctl gui` requires the libraries and
a Wayland compositor (`WAYLAND_DISPLAY`) or X11 display (`DISPLAY`), while `--headless`/`--daemon`
work without a graphical session. On Debian/Ubuntu bookworm install the native build/runtime
libraries (names follow Debian packages; use the distro equivalents elsewhere):

* Build tools/native deps: `build-essential`, `pkg-config`, `cmake` (plus the C toolchain needed by
  `aws-lc-sys` when the engine's `aws_lc_rs` feature is enabled).
* Wayland/X11 keyboard and connection libraries: `libwayland-dev`, `libwayland-client0`,
  `libwayland-cursor0`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libxkbcommon0`,
  `libxkbcommon-x11-0`, `libxcb1-dev`, `libxcb1`, `libx11-dev`, `libxcursor-dev`, `libxcursor1`.
* Fonts: `libfontconfig1-dev`, `libfontconfig1`, `libfreetype6-dev`, `libfreetype6` (freetype-sys
  can also compile its bundled fallback with a C/C++ compiler when system freetype is absent).
* Graphics runtime: `libegl1-mesa-dev`, `libgl1-mesa-dev`, `libvulkan-dev`, `libegl1`, `libgl1`,
  `libvulkan1` and a working GPU driver such as `mesa-vulkan-drivers` (wgpu selects Vulkan/GL/EGL
  at runtime). The patched Linux ARM64 path is checked by source review and formatting here; the
  actual `rust:1.99-bookworm` Linux container build is run separately by Codex because Docker is
  not available in this QA environment.

## Entry points and integration interfaces

* Binary: `singctl` (`src/main.rs` → `singctl::run_cli`).
* Top-level dispatch (`cli::classify_invocation`) happens **before** constructing Tokio, so GPUI and
  the updater never run nested inside a Tokio runtime:
  * `singctl gui` → calls `singctl_ui::run()` directly. It does **not** start a service, create
    files/settings, or touch OS state merely by opening the window.
  * Finder `.app` launch (`SINGCTL_GUI_LAUNCH=1`, set by `Info.plist` `LSEnvironment`, with no args
    or only macOS `-psn_*` args) → same GUI entry; CLI arguments keep normal CLI behavior even when
    that env var is present. Preview (`SINGCTL_UI_PREVIEW=1`) and post-update relaunch
    (`spawn_new_gui`) also never start a stopped service. The UI starts the daemon only on explicit
    user actions via `singctl --daemon`.
  * `singctl update <args>` → `singctl_update::run(args: &[String]) -> i32` (args exclude `update`).
  * `singctl ctl VERB [argument]` → one control-socket request, reply on stdout, errors on stderr.
* On-demand daemon guard: `singctl --daemon` without an explicit `--proxy`/`--vpn` always starts the
  child in off mode (guard env `SINGCTL_DAEMON_OFF=1`), ignoring persisted `state.json` active mode
  and `autostart-mode.txt`/settings autostart and skipping startup sysproxy restoration. Starting a
  service from a GUI action therefore cannot change mode, open listeners or alter OS state until an
  explicit `MODE proxy|vpn`/`--proxy`/`--vpn` request. Empty-profile off services are supported.
  `STATUS` includes `version` so update restart can verify the new binary; update restart starts
  off and re-applies the previous mode via explicit `MODE`, while stopped services stay stopped.
* VPN (TUN) mode (`MODE vpn` / `--vpn` / autostart `vpn`): starts the in-process TUN data plane
  described below; requires the `engine` and `platform` features, a configured proxy server, and
  macOS root or Linux root/CAP_NET_ADMIN. `SINGCTL_DISABLE_TUN=1` always refuses real TUN creation
  (used by all hermetic tests); the provider checks this and privileges before any OS preflight
  command, never invokes `sudo`, and reports an explicit `VPN (TUN) mode is not available: ...`
  error instead of claiming protection. Without the engine/platform features it fails closed.
* Engine (default): `engine_bridge::SystemConnector` calls
  `singctl_engine::connect(link, host, port).await -> io::Result<Box<dyn Stream>>` and
  `singctl_engine::connect_udp(link, host, port).await -> io::Result<Box<dyn Datagram>>` wrapped as
  a `UdpRelay`; hostnames are passed unresolved so remote tunnel endpoints resolve them. Missing
  links, failed dials and unsupported protocol features (for example VLESS XTLS Vision flow or unsupported UDP feature combinations)
  return explicit errors and never fall back to direct egress. Without the `engine` feature the
  same connector returns `ENGINE_UNAVAILABLE_MESSAGE`.
* Network-change/wake watcher: with the `platform` feature the service polls
  `singctl_platform::netmon::NetworkMonitor` (`CommandNetworkSource`, read-only OS queries) every
  5 s. On a wake/interface change it calls the engine network-generation API
  (`notify_network_reset`), closes all active proxy connections, resets URLTest probes and bumps
  the route generation so stale probe results are discarded; active VPN sessions are signalled to
  stop their data plane, roll back routes, re-run preflight/route protection and restart cleanly;
  the probe loop keeps a wall-clock sleep/wake fallback. Hermetic tests set
  `SINGCTL_DISABLE_NETWORK_WATCH=1` (via `clean_cmd`) so they never invoke real OS commands.
* Hermetic/offline operation: `SINGCTL_DISABLE_UPDATE_CHECK=1` disables the service's scheduled
  auto update check (manual `singctl update check` is unaffected); the integration tests set it so
  no test ever contacts GitHub.
* Platform: a single `singctl_platform::Platform` per config dir (`default_platform`) is used for
  unframed `Platform::handle(verb, arg)` (semantics identical to `singctl_platform::handle(verb,
  arg, config_dir)`) plus daemon hooks `restore_sysproxy_on_startup`, `sysproxy().resume()/suspend()`
  and `shutdown_restore()`.
* Update background: service calls the library API `singctl_update::check(RuntimeOptions with
  state_dir=config_dir, auto=true)` at startup and every 6 hours (backend throttles/locks; never
  installs, never prints offers/secrets to redirected CLI stdout/stderr or `singbox.log`). All state
  honors `SINGCTL_CONFIG_DIR` (default `$HOME/.config/singctl`, `SUDO_USER` home when run under sudo).
* Update restart: `--daemon` starts off (on-demand guard) and update's explicit `MODE` restores the
  previous mode with the default engine-linked build; empty-profile off services and off services
  stay off. Update verifies `STATUS.version`; stopped services remain stopped because the updater
  does not start them. Without the engine feature, explicit proxy restoration fails closed and
  stays off. A normal service launch (not the on-demand `--daemon` guard) still applies persisted
  autostart (`autostart-mode.txt`/settings).

## CLI compatibility (v1.17.0)

Supported flags with Go `flag` semantics (single/double dash, `=` values, repeats, flags stop at
the first positional argument, `--` terminator):

`--version/-v`, `--man`, `--yes/-y`, `--env-file`, `-k/--key` (repeatable), `--sub` (repeatable),
`--no-save`, `-p/--proxy`, `--vpn`, `--vpn-fail-closed`, `--port`, `--headless`, `-l/--logs`,
`--verbose`, `--daemon`, `--clash-api`, `--no-clash-api`, `--clash-secret`, `--urltest-url`,
`--urltest-interval`, `--urltest-tolerance`, `--route-pid` (repeatable), `--restart-pid`
(repeatable), `--launch`, `--attach`, `--stop`, `--status`.

* `.env` handling: explicit `--env-file` must exist; `./.env` best-effort; process environment wins
  over `.env`, flags win over both. `SINGCTL_KEY/KEYS/SUB/PORT/CLASH_API/CLASH_SECRET` defaults.
* Informational flags (`--version`, `--man`, `-h/--help`) work without a service or root.
* Bare invocation with a live instance attaches (applies requested mode and prints status) instead
  of starting a second instance; with nothing running it prints status/help.
* `--headless` runs in the foreground with the lifetime lock; `--daemon` re-executes the same
  binary detached with `setsid`, handing the flock to the child on a private descriptor >=64
  (passed through `SINGCTL_DAEMON_LOCK_FD` and validated by inode), never putting the key in argv
  (Clash secret is passed via environment and consumed at startup; `SINGCTL_CONFIG_DIR` is always
  pinned for the child). Parent waits up to 5 s for a verified live instance. `--daemon` with an
  empty profile may start a safe off-mode waiting service.
* `--status` / `--stop --yes` / `--attach` work over `instance.json` + `control.sock` without root.
* `--no-save` loads the key in memory without persisting `profile.txt`.
* Rust intentionally does not require root for loopback proxy mode (user-level service); VPN (TUN)
  mode requires macOS root or Linux root/CAP_NET_ADMIN, checks privileges before touching the OS,
  and fails closed with a specific error when unavailable (never invokes sudo or pretends
  protection).

## Control socket (all 43 verbs)

Wire format is exactly v1.17.0: one line per request `VERB` or `VERB argument\n`, one line reply
(`OK`, JSON, text) or `ERR <message>\n`; errors are sanitized/redacted for secrets. Timeouts:
15 s fast commands, 3 min for `SUB-*` and `SYSPROXY-STATUS/SET/CONFIG/IMPORT`. Request size capped
at 4 MiB, reply at 32 MiB. Socket `0600`, config dir `0700`, peer UID verified (`SO_PEERCRED` on
Linux, `getpeereid` on macOS/BSD), owner/symlink checks; stale sockets are removed only after a
probe proves no live peer and the path is a socket.

Native service verbs (23): `STATUS STOP MODE SETTINGS-GET SETTINGS-SET CONSOLE-POLL TRAFFIC
KEYS-GET KEYS-ADD KEYS-ADD-CONFIG KEYS-REMOVE KEYS-RENAME SUB-LIST SUB-ADD SUB-REMOVE SUB-UPDATE
PROXY-GROUP PROXY-SELECT CONNECTIONS CONNECTION-CLOSE FIREWALL-LIST FIREWALL-ADD FIREWALL-REMOVE`.

Delegated platform verbs (20): `SYSPROXY-STATUS SYSPROXY-SET SYSPROXY-CONFIG SYSPROXY-IMPORT
SYSPROXY-RECLAIM-PORT PROC-LIST PROC-LIST-ROUTED PROC-ROUTE PROC-UNROUTE PROC-KILL PROC-RESTART
PROC-LAUNCH APP-LIST APP-LIST-ROUTED APP-ROUTE APP-UNROUTE APP-LIST-PROXIED APP-LAUNCH
APP-SET-ENABLED APP-REMOVE`. Platform framing is unframed; mode-dependent verbs (`PROC-ROUTE`,
`PROC-RESTART`, `PROC-LAUNCH`, `APP-ROUTE`, `APP-LAUNCH`) require an active proxy mode and return
the v1.17 error `start PROXY or VPN mode first, then route a process` otherwise.

`STATUS` preserves `pid/mode/started_at/cisco_active/proxy_bypass/phys_iface/netext_supported/
netext_available/warning/protection_active/vpn_fail_closed` JSON shapes and omitempty rules. In VPN
mode `phys_iface` reports the preflight physical egress, `vpn_fail_closed` reflects the active
fail-closed preference, and `protection_active` is true only while the macOS emergency blocking
TUN is actually present; a lost data plane without blocking is reported as mode off with an
explicit warning (no false protection).
`SETTINGS-*` uses the exact capitalized v1.17 field names plus `VPNFailClosed` pointer semantics.
`SUB-LIST` preserves subscription/meta JSON shapes (including Go zero-time serialization and
unknown-field passthrough). `PROXY-GROUP` always emits `members: []`. `CONNECTIONS` preserves the
`no_mode/api_disabled/api_unreachable/idle/active` state model and null/array shapes for
rows/apps/dests. `CONSOLE-POLL` returns `{id,pid,app,stream,text}` entries (max ring 2000, batch
500). `TRAFFIC` returns `{up,down}` cumulative counters (zero when Clash API disabled; error when
Clash enabled but no mode is running).

## Secure store & v1.17 migration

`SINGCTL_CONFIG_DIR` is created/forced to `0700` (owned by the current euid, symlinks refused).
Sensitive files are read/written atomically (`temp + fsync + rename + dir fsync`) at `0600`, with
owner/symlink verification. Legacy directory `0755`/file `0644` from v1.17 is tightened after the
snapshot is written. Imports:

* `profile.txt` — raw share links, order and duplicates preserved byte-for-byte; runtime dedup and
  manual-first priority match v1.17. WireGuard INI multi-line configs are kept intact and mixed
  share-link + WireGuard profiles reload correctly (line-wise entry splitter rather than the v1.17
  whole-blob WireGuard sniff).
* `subscriptions.json` — array order preserved, unknown subscription/meta fields preserved through
  load/save/fetch; corrupt JSON left untouched with path + backup/recovery message.
* `firewall.json` — rule order and unknown fields preserved, validation errors reported the same
  way; process-scoped rules produce an explicit runtime warning.
* `sysproxy.ini` — raw bytes preserved (platform parses/applies); `vpn-fail-closed` (`0`/`1`),
  `autostart-mode.txt` (`off|proxy|vpn`), `intro-shown`.
* New files: `settings.json` (explicit settings, unknown fields preserved), `state.json` (manual
  proxy selection, active mode, unknown fields preserved). Go-style HTML JSON escaping (`&`, `<`,
  `>`) is applied on writes.

Migration is idempotent: before modifying anything it validates every present file and writes a
private snapshot under `backups/migration-<hash>/` (`0700` dir, `0600` files, `manifest.json` with
sizes + SHA-256 only, no secret material). Re-running against unchanged files reuses the snapshot
and advances nothing. On corruption (invalid JSON/UTF-8/links/modes/rules/settings) the original
file is never rewritten or deleted, the service still starts with safe defaults, `STATUS.warning`
and logs name the offending path, and `Store::restore_from_backup(snapshot_dir, file)` restores
after verifying the manifest checksum. `vpn-fail-closed=1` is preserved and used on macOS for the
VPN loss detector; on other platforms it is reported as macOS-only/inactive (no false protection).

## Proxy, subscriptions, failover, firewall

* Listeners: SOCKS5 on `127.0.0.1:<socks>` (no-auth, CONNECT and UDP ASSOCIATE; BIND refused `0x07`),
  HTTP proxy on `127.0.0.1:<http>` (defaults 1080/2080; custom `--port P` gives SOCKS `P`, HTTP
  `P+1`) supporting `CONNECT` and plain absolute-form `http://` requests (origin-form rewrite,
  `Proxy-*` headers stripped). Domain names are passed to the engine unresolved (no local direct
  DNS resolution).
* SOCKS5 UDP ASSOCIATE: replies with a loopback ephemeral UDP relay address, accepts only datagrams
  from the control connection's peer IP, drops malformed/fragmented packets, evaluates firewall
  rules per datagram and routes each destination through the selected tunnel link via
  `connect_udp` (failover/selection applies) — domain destinations (including DNS queries to port
  53) are forwarded unresolved through the tunnel. Protocols/connectors without UDP relay fail
  closed with no direct packet leak. Per-destination queues are bounded (256); a slow/idle
  datagram read times out by dropping the whole session rather than cancelling and reusing a
  partially-read framed stream. Explicit firewall `allow` rules may route directly as documented.
* Fail-closed: no links or all dial attempts failing returns SOCKS/HTTP errors (`0x01`/502) and
  closes; there is no direct fallback. Firewall block returns SOCKS `0x02` / HTTP 403.
* Traffic: byte counters are incremented on both relay directions; active connections carry
  origin/destination/rule/chain/byte counters/start time and can be closed by id (abort) or all at
  once. Clash-compatible API on the configured address with Bearer secret (`/version`,
  `/connections`, `DELETE /connections[/{id}]`, `/traffic?once=1`, `/proxies`,
  `PUT /proxies/proxy`, `/proxies/{tag}/delay`).
* Subscriptions: HTTP(S) fetcher (`v2rayNG/1.9.0` UA, 15 s per attempt direct-then-local-HTTP-proxy
  fallback, 4 MiB body cap) parses plain/base64 (all four flavours, whitespace-wrapped), JSON
  arrays/wrappers, sing-box `outbounds`, Clash/Mihomo `proxies` YAML, comma/semicolon-separated
  links without splitting commas inside `alpn`, and metadata headers (`profile-title` incl.
  `base64:`, `profile-update-interval`, `subscription-userinfo`). Failed validation/refresh keeps
  the last good links, records `last_error`, and never overwrites a working set. Background
  refresher checks every 30 s for due subscriptions (default 12 h). `SUB-ADD` is synchronous and
  rejects invalid/duplicate URLs; `SUB-UPDATE` returns changed count (partial failure counts success
  when ≥1 changed; zero changed returns the error).
* Failover/URLTest: multi-server group (`proxy-0..N`) with `auto` URLTest and manual selection
  (`PROXY-SELECT`, persisted in `state.json`). Probing uses HTTP GET through the engine in parallel
  with 5 s timeout; timeout (`ok=false`, `delay=0`, `error="timeout..."`) is distinguished from a
  sub-millisecond success (`ok=true`, `delay_ms>=1`, empty error). Selection uses millisecond
  hysteresis (default 50 ms); stale generation results are ignored; profile/settings changes bump
  generation, reset probes, and close active connections; the OS network watcher resets engine
  network generation, probes and active connections on interface/wake changes, and a wall-clock
  sleep/wake gap is a fallback. Probes only run while proxy mode is active.
* Firewall rules (`domain` suffix, `cidr` IPv4/IPv6, `process` name): first match wins, `block`
  drops, `allow` explicitly directs; unknown action/multiple fields/bad CIDR rejected; ids are
  random 128-bit hex; persisted on success only. Process attribution is best-effort (`/proc` on
  Linux, `/usr/sbin/lsof` on macOS); an unresolved process-scoped **block** rule fails closed
  (refuses connections), unresolved allow rules simply stay tunneled.

## TUN / VPN mode (macOS & Linux)

* **Data plane (in-process, no sidecar/subprocess):** `tun-rs` creates an OS TUN device (macOS
  `utunN`, Linux `singctl0`) with `198.18.0.1/30` + peer `198.18.0.2` and
  `fdfe:dcba:9876::1/64`; `netstack-smoltcp` terminates TCP/UDP/ICMP from the interface. TCP
  streams and UDP flows are dialed through `RouteState` (`connect_through` /
  `connect_udp_through`) using failover/manual selection and the same engine `connect` /
  `connect_udp` paths as proxy mode; firewall rules apply per TCP connection/UDP datagram (block
  drops, explicit `allow` may use direct sockets with family-correct loopback/wildcard binds,
  everything else tunnels and fails closed on engine/protocol errors with no direct fallback).
  Traffic counters feed `TRAFFIC` in VPN mode; no local SOCKS/HTTP listener is started just for
  VPN mode.
* **DNS through the tunnel:** TCP/UDP traffic is captured by the TUN netstack. UDP port 53 queries
  to any resolver are intercepted: proxy server hostnames are pre-resolved before route setup and
  answered locally from a synthetic DNS response (preventing recursive proxy-host resolution),
  while all other DNS queries are forwarded through the tunnel via `connect_udp` to the configured
  upstream resolver (`1.1.1.1:53` default), never sent direct. No OS resolver files are mutated
  (least privilege); a pending platform DNS rollback journal is restored before start and the
  platform shutdown cleanup runs at teardown. TCP DNS follows the ordinary TCP tunnel path.
* **Route protection / loop avoidance / transaction:** production `SystemVpnOs` calls the platform
  `VpnOsController::preflight()` (physical egress, pending DNS journal, strictly owned orphan TUN
  cleanup), resolves every proxy server endpoint, and installs bypass host routes for those egress
  IPs via the physical gateway/interface *first* (resolved hostnames are pinned for synthetic DNS),
  then split default routes `0.0.0.0/1` + `128.0.0.0/1` and `::/1` + `8000::/1` via the TUN
  (macOS `/sbin/route`, Linux `ip route` through the platform audited `CommandRunner` seam; never
  shells out to a proxy/engine binary). Only route adds that succeeded are recorded as owned; a
  failed add rolls back owned adds and aborts VPN start. Teardown cancels data-plane tasks, rolls
  back only owned routes before dropping the TUN handle, and runs platform `shutdown_cleanup`;
  rollback errors are returned and keep ownership for retry. Privileges are checked before any OS
  query or TUN creation; `SINGCTL_DISABLE_TUN=1` hard-refuses TUN creation even as root.
* **Lifecycle & fail-closed:** `Service::set_mode("vpn")` (and `--vpn`/autostart `vpn`) starts the
  session, switches off proxy listeners/sysproxy as needed, advertises mode `vpn`, and restarts the
  VPN transaction on profile/settings changes and network-change/wake resets. Platform
  `VpnLossDetector` implements the macOS fail-closed rule (3 s grace, two missing checks):
  `--vpn-fail-closed` / `VPNFailClosed=true` creates a separate emergency blocking TUN with split
  routes that drops every packet (including proxy endpoints) and sets `protection_active` plus the
  platform best-effort warning; losing the blocking TUN reports `WARNING_BLOCKING_LOST` and stops
  VPN. Without the option, confirmed tunnel loss stops the data plane and reports an explicit
  unprotected failure; it never falls back direct. Failure to create/route the blocking TUN is
  reported as unprotected failure, never as protection.
* **Injected test seams:** `VpnDeps` (`TunProvider` + `VpnOs`) isolates device and OS operations.
  All root tests use an in-memory fake TUN channel and fake OS (no TUN device, route/DNS command
  or privileged port), set `SINGCTL_DISABLE_TUN=1` for CLI child tests, and cover DNS/UDP transfer,
  firewall allow/block, TCP relay, no-link/no-direct-leak, preflight journal/orphan cleanup,
  route transaction rollback/failure, cleanup errors, wake reset, Service mode lifecycle and macOS
  fail-closed blocking-TUN state transitions.

## Known limitations / missing acceptance cases (honest gaps)

1. **VPN/TUN acceptance limits.** The native TUN/VPN data plane, route transaction, DNS
   interception, lifecycle and fail-closed state machine are implemented and exercised with fake
   device/injected OS tests, but real privileged acceptance was not run in this environment
   (default tests set `SINGCTL_DISABLE_TUN=1` and never create TUN devices or change OS routes).
   Real macOS `utunN`/route/DNS resolver behavior, Linux TUN/CAP_NET_ADMIN/`ip route` and
   systemd-resolved stub resolver loopback source behavior, real IPv6 routing, real sleep/wake,
   Cisco/VPN coexistence, per-app System Extension routing and live throughput need a disposable
   VM/manual acceptance pass with privileges. VPN requires macOS root or Linux root/CAP_NET_ADMIN;
   the GUI never runs as root.
2. **UDP/DNS limits.** SOCKS5 UDP ASSOCIATE and TUN UDP both forward unresolved domain destinations
   through the engine datagram API with firewall evaluation and fail-closed unsupported-protocol
   handling. TUN DNS interception covers UDP/53 through the tunnel with synthetic answers for
   pre-resolved proxy endpoints; TCP DNS falls back to ordinary TCP tunneling to the original
   resolver address. There is no DoH/bootstrap resolver, no OS resolver mutation, and protocols
   whose engine UDP path is unsupported (e.g. VLESS XTLS Vision flow or other unsupported UDP
   feature combinations) fail explicitly rather than leaking direct. Network-change OS DNS cache flushing is not invoked by the root watcher; the engine's
   process DNS cache/pools, active connections and VPN routes are reset/restarted.
3. **Network change detection.** With the `platform` feature the service polls the platform
   network snapshot monitor (read-only interface/route queries) every 5 s and resets engine
   generation, active connections, probes and active VPN sessions on wake/interface changes;
   without `platform` only the wall-clock sleep/wake fallback applies (and VPN mode itself requires
   the platform feature). Hermetic tests disable the OS watcher via
   `SINGCTL_DISABLE_NETWORK_WATCH=1` and exercise the reset path directly.
4. **Per-process console capture.** `CONSOLE-POLL` ring exists, but platform-launched children
   inherit the daemon's stdout/stderr (log file) rather than being tagged into the ring, because the
   unframed platform handle API has no output callback; `CONSOLE-POLL` therefore returns `[]` in
   normal proxy launches. Acceptance case for launched-app console streaming is missing. GUI
   bootstrap test also intentionally avoided binding default loopback ports 1080/2080 so it cannot
   collide with a real installed service; real window event-loop launch is not exercised headlessly.
5. **Platform operations.** `SYSPROXY-*`/`PROC-*`/`APP-*` behavior (PAC server/port collisions,
   networksetup/gsettings restore, extension capture, lsof process listing, launch/restart env) is
   owned by `singctl-platform`; root tests only invoke side-effect-free platform verbs with
   synthetic config dirs. Platform default process proxy endpoints are 1080/2080; a custom
   `--port` is not propagated through the platform handle API. Root `--route-pid`/`--restart-pid`/
   `--launch` are wired but real OS behavior is not exercised in root tests.
6. **Stale/orphan `--stop`.** `--stop` handles live instances via the control socket; it does not
   kill orphan process-tree port holders or run `launchctl bootout` for a legacy system daemon (only
   prints the stale advertisement note and exits 1). `--attach` tails the log; `--logs` streams
   service logger lines, not an engine per-connection firehose (`--verbose` toggles a flag only).
7. **GUI.** `ui` is a default feature and invokes the real `singctl_ui::run()` (GPUI window) with no
   root-level auto-start. Root tests verify Finder/CLI dispatch, packaging-template markers (macOS
   `LSEnvironment` `SINGCTL_GUI_LAUNCH=1` + executable name, Linux `Exec=__BIN__ gui`) and that
   preview launches (explicit `gui` and Finder no-arg) create no config dir/service/files/settings;
   an on-demand `--daemon` guard test proves persisted proxy/autostart state is not applied without
   explicit mode flags. Actual GPUI window rendering, tray, screenshots, keyboard/accessibility,
   interactive first-run clicking and real post-update UI relaunch are not exercised headlessly in
   root tests; those remain GUI/manual/VM acceptance gaps. The macOS template itself was checked
   statically in-tree (not signed/installed).
8. **Update installation.** `singctl update <args>` runs the real `singctl_update::run` outside
   Tokio; service scheduled checks use the silent library API with explicit state dir. Root tests
   cover dispatch, consent-safe errors (install without pending offer/confirmation token, wrong
   later/skip token) with no staging/install side effects, silence of scheduled auto checks, and
   simulated running-off/proxy/empty-profile restart states. Actual signed download/install/
   rollback against mocked GitHub is owned by `singctl-update` and was not run end-to-end here; no
   release trust key is embedded by this crate.
9. **Engine integration.** The default manifest links `rust/engine`; real-engine root tests use a
   synthetic loopback VLESS server to exercise `SystemConnector` TCP CONNECT, SOCKS5 UDP ASSOCIATE
   with an unresolved DNS domain through the tunnel, fail-closed unsupported UDP relay (no direct
   leak), `Service` proxy lifecycle, and network-reset closing active connections. Protocol/QUIC
   parity and all engine transport interop are covered by the engine crate's own tests; XTLS
   Vision, unsupported flows and feature combinations fail closed with specific errors. A
   `--no-default-features` build excludes the engine and preserves the explicit unavailable
   warning/errors. `--man` describes the Rust implementation, GUI/preview/daemon guard, default
   engine linkage and remaining limitations while retaining all v1.17 flag documentation for parity.
10. **Log/sensitive data.** Service/error/log output is redacted for share links, UUIDs, WireGuard
    private keys and subscription URL path/query tokens; `singbox.log` is created 0644 (matching
    v1.17 convenience) while config/state/subscription/profile/socket files are 0600.

## Actual local evidence

Commands run from `rust/` with `CARGO_BUILD_JOBS=3`, isolated temp dirs/HOME and synthetic data.
Default tests set `SINGCTL_DISABLE_TUN=1`/`SINGCTL_DISABLE_NETWORK_WATCH=1` for CLI children and use
in-memory fake TUN/OS components; no real TUN device, route/DNS/OS setting, live service, config,
credential, signing, installation, external DNS/dial or privileged port is touched.

```sh
CARGO_BUILD_JOBS=3 cargo test --offline --locked
# default features (engine, ui, platform, update): 51 passed, 0 failed
# lib unit tests: 5 passed (direct UDP family/wildcard bind mapping, macOS/Linux route command
#   layouts with split routes + egress bypass, synthetic DNS answers for pre-resolved proxy hosts,
#   TCP relay through tunnel + cancel + firewall block)
# cli_service_e2e: 14 passed (CLI flags/errors, foreground + daemon lifecycle, 43 verbs, platform
#   dispatch, subscriptions mock, failover selection, firewall CRUD, logs/attach/no-save, migration/
#   corruption, daemon race/no-secret argv, update CLI dispatch/consent/silent auto, UI/Finder
#   dispatch/preview no effects, on-demand daemon off guard, autostart normal launch vs update mode
#   restore, real-engine + no-engine mode contract)
# firewall_settings: 3 passed
# protocol_sub: 9 passed
# proxy_e2e: 9 passed (SOCKS/HTTP CONNECT/plain HTTP, traffic/connections/Clash API auth, fail-closed
#   no-direct-leak/firewall, UDP unsupported connector fail-closed no leak, VLESS flow unsupported UDP feature
#   fail-closed, failover/hysteresis/timeout, real-engine VLESS loopback TCP + UDP ASSOCIATE
#   DNS-through-tunnel incl. second datagram, IPv6 direct-allow UDP socket-family test, real-engine
#   Service proxy lifecycle + network reset, explicit mock Service lifecycle)
# store_migration: 6 passed
# vpn_e2e: 5 passed (fake TUN + fake OS: UDP DNS-through-tunnel and UDP transfer, firewall block,
#   route transaction/teardown, no-link/no-direct-leak, preflight pending-DNS journal + orphan
#   cleanup + route/TUN failure fail-closed + rollback failure retry + cleanup error reporting,
#   direct explicit-allow UDP, macOS fail-closed loss monitor + emergency blocking TUN state,
#   Service VPN mode lifecycle + wake/network reset rebuilding routes + MODE off rollback)

CARGO_BUILD_JOBS=3 cargo test --offline --locked --no-default-features
# no engine/ui/platform/update: 42 passed, 0 failed (lib 5, cli_service_e2e 13, firewall_settings 3,
#   protocol_sub 9, proxy_e2e 6 incl. SystemConnector unavailable + IPv6 direct allow, store 6)
# vpn_e2e is empty without the engine feature; VPN mode reports the explicit unavailable error.
```

Observed final local results: `cargo build --offline --locked` succeeded for
`rust/target/debug/singctl` (`--version` → `1.18.0-dev.0`); strict
`cargo clippy --offline --all-targets -- -D warnings` finishes cleanly with zero warnings/errors in
owned code (also clean with `--no-default-features`); `rustfmt --edition 2024 --check` passes for
owned `src/*.rs` and `tests/*.rs`; trailing whitespace was stripped from owned README/compat/Cargo
files. `rust/Cargo.lock` includes `singctl-engine`, `singctl-update`, `singctl-platform`,
`singctl-ui`, `tun-rs`, `netstack-smoltcp`, `futures` and their locked dependencies.
Sibling crates (`engine`, `ui`, `platform`, `update`) were neither edited nor formatted by this
pass. Release build, real privileged TUN/routing/DNS VM acceptance, signed update install/rollback
and live GUI testing were not run in this environment.
