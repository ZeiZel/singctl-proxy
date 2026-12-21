# singctl 1.18.0-dev.0 (Rust / GPUI migration — service & CLI crate)

This is the root `singctl` package (binary `singctl` + library crate `singctl`) for the real
v1.17.0 → Rust migration. It is a **standalone Cargo package** (no `[workspace]`, edition 2024,
version `1.18.0-dev.0`). It owns the CLI, daemon/service lifecycle, control-socket IPC (all 43
verbs), secure profile store + v1.17 migration, proxy listeners, subscriptions, failover/URLTest,
mode lifecycle, firewall, settings, logging, traffic/connections, Clash-compatible API, and root
integration of the sibling crates under `rust/{ui,update,platform}` with the engine adapter kept as a
supplemental compat artifact for the next reintegration turn.

## Build & test

Run from `rust/` with the crate-local target directory (build jobs capped at 3):

```sh
cd rust
CARGO_BUILD_JOBS=3 cargo build            # default QA checkpoint: ui, platform, update
CARGO_BUILD_JOBS=3 cargo test             # all root integration tests (UI mock, no engine)
CARGO_BUILD_JOBS=3 cargo clippy --all-targets
# Same feature slice explicitly (also does not resolve/build rust/engine):
CARGO_BUILD_JOBS=3 cargo test --no-default-features --features ui,platform,update
CARGO_BUILD_JOBS=3 cargo build --no-default-features --features ui,platform,update
```

Features (sibling crates are optional path dependencies; QA default is UI+platform+update):

| Feature | Sibling path | Effect |
| --- | --- | --- |
| `platform` (default) | `platform` (`singctl-platform`) | forwards `SYSPROXY-*`, `PROC-*`, `APP-*`; sysproxy lifecycle hooks |
| `update` (default) | `update` (`singctl-update`) | `singctl update <args>` and silent auto checks |
| `ui` (default) | `ui` (`singctl-ui`) | `singctl gui` and Finder launch invoke `singctl_ui::run()` |
| engine (supplemental only) | `engine` (`singctl-engine`) | not in this QA manifest; see reintegration below |

**QA checkpoint / engine reintegration.** `rust/Cargo.toml` has **no engine feature, dependency or
path reference**, so it builds independently even when `rust/engine` is absent. The preserved real
adapter (`singctl_engine::connect`) lives in `rust/compat/engine_bridge_wired.rs`; the exact small
manifest patch (`engine = ["dep:singctl-engine"]`, optional path dependency, default enable) is in
`rust/compat/engine-reintegration.toml`. Apply that supplemental change and copy/swap the adapter
back in the next session when the engine crate is available. Until then
`engine_bridge::engine_available()` is false, `SystemConnector` returns
`ENGINE_UNAVAILABLE_MESSAGE`, `Service::open` publishes it in `STATUS.warning`, and proxy/VPN modes
fail closed with an unmistakable unavailable error (no listeners, no false success/protection).
Root `[patch.crates-io]` patches both vendored `gpui` and `gpui-macros` to `ui/vendor/*` (needed
for the repository Rust 1.99 toolchain); `rust/Cargo.lock` reflects the path patches and contains
no engine package. All sibling crates remain standalone packages; nested
`Cargo.lock`/`target/`/`.cargo-ok` are ignored by `rust/.gitignore`, root `rust/Cargo.lock` is
retained.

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
* Engine (when reintegrated via `rust/compat/engine-reintegration.toml` and
  `engine_bridge_wired.rs`): `singctl_engine::connect(&str, &str, u16).await ->
  io::Result<Box<dyn Stream>>` wrapped by `engine_bridge::SystemConnector`; stream-only, never falls
  back to direct egress. In this QA checkpoint `SystemConnector` always returns the explicit
  unavailable error.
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
  previous mode when the engine is linked; empty-profile off services and off services stay off.
  Update verifies `STATUS.version`; stopped services remain stopped because the updater does not
  start them. Without the engine, explicit proxy restoration fails closed and stays off.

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
* Rust intentionally does not require root for loopback proxy mode (user-level service); VPN/TUN is
  not available and fails closed with a specific error instead of pretending protection.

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
netext_available/warning/protection_active/vpn_fail_closed` JSON shapes and omitempty rules.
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
after verifying the manifest checksum. `vpn-fail-closed=1` is preserved on disk but reported as
inactive (no false protection).

## Proxy, subscriptions, failover, firewall

* Listeners: SOCKS5 on `127.0.0.1:<socks>` (no-auth, CONNECT only; UDP ASSOCIATE is refused with
  reply `0x07` and an explicit warning; BIND refused `0x07`), HTTP proxy on `127.0.0.1:<http>`
  (defaults 1080/2080; custom `--port P` gives SOCKS `P`, HTTP `P+1`) supporting `CONNECT` and
  plain absolute-form `http://` requests (origin-form rewrite, `Proxy-*` headers stripped).
  Domain names are passed to the engine unresolved (no local direct DNS resolution).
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
  generation, reset probes, and close active connections; a wall-clock sleep/wake gap resets probes
  and connections. Probes only run while proxy mode is active.
* Firewall rules (`domain` suffix, `cidr` IPv4/IPv6, `process` name): first match wins, `block`
  drops, `allow` explicitly directs; unknown action/multiple fields/bad CIDR rejected; ids are
  random 128-bit hex; persisted on success only. Process attribution is best-effort (`/proc` on
  Linux, `/usr/sbin/lsof` on macOS); an unresolved process-scoped **block** rule fails closed
  (refuses connections), unresolved allow rules simply stay tunneled.

## Known limitations / missing acceptance cases (honest gaps)

1. **VPN/TUN mode is not implemented in this crate.** `MODE vpn`, `--vpn`, autostart `vpn`,
   `--vpn-fail-closed` and settings `VPNFailClosed=true` fail with explicit errors and never claim
   protection; TUN handshake/route/DNS/Cisco/System Extension/3 s fail-closed tests remain missing.
2. **UDP/DNS.** The shared engine stream contract (`connect`) is TCP-stream only; SOCKS5 UDP
   ASSOCIATE is refused with `0x07`. No UDP relay, DNS proxy/DoH bootstrap, or UDP firewall path is
   exposed by the root service. Engine crate has additional datagram APIs but is not wired here.
3. **Network change detection.** No OS route/interface watcher is wired; only sleep/wake clock jump
   resets probes/connections and profile/settings changes reset paths/pools.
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
9. **Engine checkpoint.** This QA manifest intentionally excludes `rust/engine`; proxy/VPN modes
   fail closed with `ENGINE_UNAVAILABLE_MESSAGE` and `STATUS.warning` reports it. Injection-based
   proxy/failover/firewall tests use explicit loopback mock connectors (`ProxyManager`/`RouteState`
   and `Service::open_with_connector`); a single test verifies `SystemConnector` fails closed
   without the engine. Real protocol handshake parity belongs to `singctl-engine` and must be
   re-run after applying `rust/compat/engine-reintegration.toml` + `engine_bridge_wired.rs`.
   `--man` describes the Rust implementation, GUI/preview/daemon guard, fail-closed unavailable
   engine behavior and limitations while retaining all v1.17 flag documentation for parity.
10. **Log/sensitive data.** Service/error/log output is redacted for share links, UUIDs, WireGuard
    private keys and subscription URL path/query tokens; `singbox.log` is created 0644 (matching
    v1.17 convenience) while config/state/subscription/profile/socket files are 0600.

## Actual local evidence

Commands run from `rust/` with isolated temp dirs and loopback-only mocks (no real configs,
running `singctl`, credentials, live services, signing, installation or network changes):

```sh
CARGO_BUILD_JOBS=3 cargo test --locked --no-default-features --features ui,platform,update
# cli_service_e2e: 13 passed (CLI flags/errors, foreground + daemon lifecycle, 43 verbs contract and
#   side-effect-free platform dispatch, subscriptions with loopback HTTP mock, failover selection
#   persistence, firewall CRUD, logs/attach/no-save/Clash toggle, migration/corruption startup,
#   daemon race, no-secret argv, update CLI dispatch, UI/Finder launch dispatch + packaging
#   template + symlink CLI checks, GUI/Finder preview no-service/files/settings, on-demand daemon
#   off guard despite persisted proxy/autostart, consent-safe update errors, silent scheduled
#   update check, engine-missing fail-closed + update restart off/empty states)
# firewall_settings: 3 passed
# protocol_sub: 9 passed (link protocols, subscription formats/meta, mixed profile + WireGuard)
# proxy_e2e: 5 passed (SOCKS/HTTP CONNECT/plain HTTP relay, traffic, connections, Clash API auth,
#   fail-closed no-direct-leak, firewall allow/block, UDP refusal, failover/hysteresis/timeout,
#   mock probe fast vs timeout, SystemConnector unavailable fail-closed, explicit mock-connector
#   Service proxy lifecycle)
# store_migration: 6 passed (legacy import/backup/permissions/unknown fields, Go escaping,
#   corruption preservation/recovery, checksum restore, symlink refusal, invalid settings/state)
```

Observed local results (this QA checkpoint): `cargo test --locked --no-default-features --features
ui,platform,update` **36/36 passed**; `cargo build --no-default-features --features ui,platform,update`
(and default alias) succeeded for `rust/target/debug/singctl`; `cargo clippy --all-targets` completed
with no errors (style warnings only); `rustfmt --edition 2024` was run on owned `src/*.rs` and
`tests/*.rs` only, and trailing whitespace was stripped from owned README/compat/Cargo files.
`rust/Cargo.lock` contains no `singctl-engine` package and `rust/Cargo.toml` has no engine path
reference. `rust/engine` was neither inspected nor built. A release rebuild was not run in this turn.
