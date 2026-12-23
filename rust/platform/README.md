# singctl-platform 1.18.0-dev.0

Standalone Cargo package (no `[workspace]`) for native macOS/Linux OS integration of the single
`singctl` executable. Targets macOS (arm64/x86_64) and Linux (x86_64/aarch64), Rust edition 2024.
There is no Go/Swift/TUI sidecar in this crate.

## Build and test

The package keeps its own default `target/` directory. Tests only use isolated temp roots, synthetic
files, loopback sockets and injected command/process/extension mocks; they never change real OS
proxy, DNS, routes, processes, startup or installed files.

```sh
cd rust/platform
CARGO_BUILD_JOBS=3 cargo fmt --check
CARGO_BUILD_JOBS=3 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=3 cargo test
CARGO_BUILD_JOBS=3 cargo build --release
CARGO_BUILD_JOBS=3 cargo build --bin singctl-netext
```

`cargo build --release` builds both the library and the optional `singctl-netext` target on macOS.
The extension target is compile/link-only evidence; it has not been signed, activated or run.

**Linux cfg guards:** all `objc2`, NetworkExtension and SystemExtensions dependencies/adapters are
declared under `[target.'cfg(target_os = "macos")'.dependencies]` and `#[cfg(target_os = "macos")]`
modules. On Linux `macos_native::{activation_status, request_activation}` return an explicit
unsupported/failed status, `netext_provider::run_system_extension` returns a specific macOS-only
error, and unused macOS-only imports/alias helpers are cfg-gated or `cfg_attr(not(macos),
allow(dead_code))` (the pure alias validation helpers remain unit-testable on Linux). The Linux
`singctl-netext` binary prints the same unsupported error and does not link Apple frameworks.




## Shared CLI contract for sibling crates

```rust
let reply = singctl_platform::handle("SYSPROXY-STATUS", "", config_dir)?;
```

* `handle(verb, arg, config_dir)` returns the raw 1.17 payload without control-socket framing or a
  trailing newline (`SYSPROXY-*`, `PROC-*`, `APP-*`). It memoizes one `Platform` per config directory
  in-process so the PAC listener/router state survives control requests.
* `SYSPROXY-SET` takes partial JSON merged onto the current saved config; `SYSPROXY-IMPORT` takes
  strict Base64 (CR/LF wrapped accepted like Go `StdEncoding`); `SYSPROXY-CONFIG` returns INI.
* `Platform::restore_sysproxy_on_startup()` is the explicit daemon-start hook that restores
  `sysproxy.ini` / crash ownership journal; `handle` itself never mutates OS state on status reads.
* `Platform::shutdown_restore()` restores only our own system proxy URL, journaled DNS and an
  unambiguous leaked TUN, clears extension targets and reports every failure. Call it before
  `Installer::uninstall()`.
* `Platform::extension_status()` distinguishes extension `enabled`, `waiting-approval`,
  `unavailable`, and `unsupported` (Linux).
* `Platform::vpn_controller()` exposes the default `VpnOsController` for DNS/network/fail-closed
  integration; sibling crates can also build `Platform` from explicit `PlatformDeps` (see
  `packaging/docs/integration.md`).
* `macos_native::{activation_status, request_activation}` expose the explicit System Extension
  activation/approval phase (non-macOS returns `failed`/error; tests only exercise the pure state
  machine and initial status, never a live request).
* `neetext::{verify_system_extension_bundle, bundle_content_digest, netext_info_plist}` support
  packaging and ownership/checksum verification of the optional native `.systemextension`.

All state files (`sysproxy.ini`, `sysproxy-ownership.json`, `dns-journal.json`,
`proxied-apps.json`, `vpn-fail-closed`, `install-state.json`, `install-journal.json`) live under
`SINGCTL_CONFIG_DIR` / the `config_dir` argument with private `0700` directories and `0600` files.

## Packaging assets

* `packaging/macos/Info.plist.template` — `.app` bundle metadata (`SingctlManaged`, GUI launch env,
  `NSSystemExtensionUsageDescription`).
* `packaging/macos/com.singctl.proxy.plist.template` — per-user LaunchAgent (`--daemon`).
* `packaging/macos/stage-netext-bundle.sh`, `netext-Info.plist.template`,
  `ProxyExtension.entitlements` — stage the optional native Rust
  `com.singctl.proxy.netext.systemextension` bundle (structure verified; signing and
  activation remain separate explicit steps; script never signs).
* `packaging/linux/singctl.desktop.template` — desktop shortcut opening `singctl gui`.
* `packaging/linux/com.singctl.proxy.service.template` — per-user disabled systemd unit.
* `packaging/singctl-proxy-rules.example.ini` — generic rules template.
* `packaging/install-macos.sh`, `packaging/install-linux.sh`, `packaging/lib.sh` — portable
  per-user layout helpers with checksummed shell manifests, backup/rollback and ownership-checked
  uninstall. The canonical transactional installer is `singctl_platform::installer` (exclusive lock,
  free-space check, same-filesystem staging, crash journal/recovery, update transactions).
* `packaging/docs/integration.md` — VPN/network/DNS/cleanup, startup, installer and native
  Network Extension integration contracts, support matrix and known gaps.

## Native macOS Network Extension target (optional, compile-only here)

`cargo build --bin singctl-netext` builds the optional Rust extension executable
(`src/bin/singctl-netext.rs`, `src/netext_provider.rs`, `src/macos_native.rs`,
`src/netext_core.rs`) using `objc2-network-extension` / `objc2-system-extensions`:

* pure/tested `netext_core`: exact bundle-ID target rules, provider runtime/counters,
  typed versioned JSON provider IPC (`ping`, `status`, `getConfig`, `reloadConfig`),
  SOCKS5 RFC 1928 framing ported from legacy Swift tests, and explicit
  activation/approval state machine (`idle`, `requesting`, `needs-user-approval`,
  `activated`, `activated-pending-reboot`, `failed`);
* `NETransparentProxyProvider` subclass with `startProxy` rule configuration
  (TCP/UDP outbound), flow source-app filtering, typed `handleAppMessage` IPC,
  TCP SOCKS relay over BSD sockets, and real UDP relay via SOCKS5 UDP ASSOCIATE
  over `SocksUdpAssociation` (IPv4/IPv6 endpoints, RFC 1928 framing, bounded
  batches/datagram size, 120 s idle timeout, control-connection liveness).
  `FlowTracker` bounds active TCP/UDP flows (default 1024), records rejected
  flows and cancels/closes every active flow on `stopProxy` shutdown. The core
  UDP association is exercised against loopback SOCKS mocks (IPv4 and IPv6 where
  available); the native NetworkExtension path remains compile-only;
* `OSSystemExtensionRequest` activation delegate that records approval, completion,
  reboot-required and full domain/code errors without claiming approval prematurely;
* bundle helpers `netext_info_plist`, `netext_entitlements_plist`,
  `verify_system_extension_bundle`, `bundle_content_digest` and optional installer
  embedding (`with_system_extension_executable` / `with_system_extension_bundle`).

Nothing here signs, installs, activates or runs the system extension in tests. The
extension is an explicit optional exception to the one-binary core; without it the
service and per-app routing still fail closed with specific status/errors.

## Installer hardening

* Rejects symlinked ancestors before chmod/copy/uninstall for root, config dir,
  parent dirs, source binary, extension bundle and uninstall targets. macOS
  allows only the verified Apple root-owned `/var -> private/var` and
  `/tmp -> private/tmp` root aliases (so `/var/folders/...` config dirs and
  `/tmp` work); every other symlink, including nested `var`/`tmp` symlinks, is
  still rejected.
* Requires strict current-user ownership of root/config/state/journal/targets
  (installer and startup manager), and validates backup/stage journal directories
  stay as direct children of the target root.
* Refuses to overwrite unmanaged or user-modified installed files during both
  install/upgrade and uninstall (preserves edits and previous install state).
* Verifies CLI symlink resolution/executability, parsed host `Info.plist`,
  embedded extension bundle digest, desktop entry semantics and systemd/Linux and
  launchd/plist startup semantics (public `verify_*` helpers).
* Shell packaging helpers mirror the same symlink/owner/preservation rules and
  checksummed manifests; canonical transactional installer remains
  `singctl_platform::installer`.

## Layout installed by `singctl_platform::installer`

macOS (root is typically `$HOME`, no admin rights):

```
<root>/Applications/Singctl.app/Contents/MacOS/singctl   same executable
<root>/Applications/Singctl.app/Contents/Info.plist
<root>/Applications/Singctl.app/Contents/PkgInfo
<root>/.local/bin/singctl -> <root>/Applications/Singctl.app/Contents/MacOS/singctl
```

Linux:

```
<root>/.local/bin/singctl                                same executable
<root>/.local/share/applications/singctl.desktop         Exec=<abs executable> gui
<root>/.config/systemd/user/com.singctl.proxy.service   disabled user unit (opt-in)
```

User profiles in `<config_dir>` are preserved by uninstall. Install never enables startup or
modifies OS proxy/DNS/VPN settings. The full installer with the signed Apple extension is an explicit
single-file exception described in the task specification; this crate currently installs the single
Rust executable layout and fails per-app capture closed while the extension is missing/unapproved.
