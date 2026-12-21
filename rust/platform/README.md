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
```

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

All state files (`sysproxy.ini`, `sysproxy-ownership.json`, `dns-journal.json`,
`proxied-apps.json`, `vpn-fail-closed`, `install-state.json`, `install-journal.json`) live under
`SINGCTL_CONFIG_DIR` / the `config_dir` argument with private `0700` directories and `0600` files.

## Packaging assets

* `packaging/macos/Info.plist.template` — `.app` bundle metadata (`SingctlManaged`, GUI launch env).
* `packaging/macos/com.singctl.proxy.plist.template` — per-user LaunchAgent (`--daemon`).
* `packaging/linux/singctl.desktop.template` — desktop shortcut opening `singctl gui`.
* `packaging/linux/com.singctl.proxy.service.template` — per-user disabled systemd unit.
* `packaging/singctl-proxy-rules.example.ini` — generic rules template.
* `packaging/install-macos.sh`, `packaging/install-linux.sh`, `packaging/lib.sh` — portable
  per-user layout helpers with checksummed shell manifests, backup/rollback and ownership-checked
  uninstall. The canonical transactional installer is `singctl_platform::installer` (exclusive lock,
  free-space check, same-filesystem staging, crash journal/recovery, update transactions).
* `packaging/docs/integration.md` — VPN/network/DNS/cleanup, startup and installer integration
  contracts, support matrix and known gaps.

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
