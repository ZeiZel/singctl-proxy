# OS integration contracts (VPN, DNS, network, cleanup, startup, installer)

This document is the public API and acceptance contract of `singctl-platform`. All OS actions are
behind injectable traits (`osrun::CommandRunner`, `ProcessProvider`, `ProcessLauncher`,
`ProcessSignals`, `ExtensionControl`, `SystemProxyBackend`, `PortDiagnostics`, `DnsBackend`,
`NetworkSnapshotSource`), so integration code and tests never touch real OS settings by default.

## 1. TUN VPN safe preflight / restoration (`vpn`, `netstate`, `dns`)

The packet/TUN engine is owned by the network sibling crate. `singctl-platform` owns the OS-side
preflight, DNS rollback, orphan cleanup, network-change reaction and fail-closed confirmation:

```rust
let vpn = singctl_platform::vpn::VpnOsController::new(
    runner,                    // Arc<dyn CommandRunner>
    TargetOs::MacOs,           // or TargetOs::Linux
    dns_backend,               // MacDnsBackend / LinuxResolvectlDnsBackend
    snapshot_source,           // CommandNetworkSource or injected source
    config_dir,
);
let pre = vpn.preflight()?;    // read-only: physical_iface, pending DNS, safe orphan commands
let plan = vpn.handle_network_change(&change)?; // flush DNS cache + reset plan
vpn.restore_dns()?;            // explicit journaled restore (refuses external edits)
let report = vpn.shutdown_cleanup(); // best-effort, never hides failures
```

Rules enforced:

* `preflight()` requires a non-tunnel physical egress interface (`NetworkSnapshot::physical_iface`);
  if only a tunnel default route exists it fails with `vpn: no physical egress interface detected`
  instead of binding egress into our own TUN.
* Orphan cleanup emits **only** `ifconfig <numeric-utun> destroy` (macOS) or
  `ip link del dev <tunN|singctlN>` (Linux) when exactly one interface carries BOTH configured
  addresses (`198.18.0.1` and `fdfe:dcba:9876::1`). Shared prefixes, partial address evidence,
  foreign names, and multiple matches produce no commands. No global/scoped route or firewall
  command is ever generated.
* DNS overrides are journaled **before** success is returned, verified by readback, and restored only
  if the OS still reports exactly what singctl applied. External DNS changes, machine/backend
  mismatches and corrupt journals fail closed and keep the journal for the operator.
* On network change/wake the engine must drop old connections/path caches/pools, revalidate/recreate
  the local PAC URL, and recompute the physical interface. `VpnOsController::handle_network_change`
  flushes the DNS cache only when `NetworkResetPlan::flush_dns_cache` asks for it
  (`dscacheutil -flushcache` + `killall -HUP mDNSResponder` on macOS, `resolvectl flush-caches` on
  Linux).
* `VpnLossDetector` mirrors 1.17.0 confirmation semantics: 3 second forwarder startup grace and two
  consecutive missing-tunnel checks. On confirmation it returns the exact warning that only packets
  reaching the best-effort blocking TUN are rejected (no all-traffic/DNS guarantee, no protection if
  singctl itself stops). A disappeared blocking TUN returns the separate `NOT protected` warning.
  `--vpn-fail-closed` is rejected on Linux with a specific error (`only on macOS`).
* `save_vpn_fail_closed` / `load_vpn_fail_closed` use `<config_dir>/vpn-fail-closed` (`1`/`0`, 0600).

Limitations (fail-closed, tracked as missing acceptance cases):

* The Rust TUN device/data path itself is not in this crate; the engine sibling must call these
  hooks around its existing TUN lifecycle and provide packet verification evidence in a VM.
* `NetworkMonitor` polls snapshots and detects suspend/resume by a wall-clock gap (default 90 s). It
  does not open a Darwin `PF_ROUTE` / Linux netlink event socket in this crate; callers poll it or
  feed their own `NetworkSnapshotSource`.
* Linux per-link DNS restoration via `resolvectl` refuses when the original resolver list is empty,
  because `resolvectl revert` would also reset unrelated link domains/routing. That case needs a
  dedicated Linux DNS plan before claiming full parity.

## 2. System proxy, PAC and DNS (`sysproxy`, `dns`)

* `sysproxy::Manager` keeps desired (`saved_mode`) and observed OS state separate; `status()` returns
  the exact 1.17 JSON payload (`mode`, `saved_mode`, `service`, optional `pac_url`, `pac_server_up`,
  `domain_count`), while `observed_os_status()` reads the OS backend separately.
* `SYSPROXY-SET` merges partial JSON onto the saved config and persists `sysproxy.ini`; an invalid
  config touches nothing. `SYSPROXY-IMPORT` accepts INI, legacy YAML (`domains`/`ru_domains` aliases)
  or a plain domain list.
* Before pointing the OS at a PAC URL the manager binds the listener (ephemeral by default, 21080
  legacy pin falls back to ephemeral if busy; explicit busy pins get an actionable holder error) and
  fetches `/proxy.pac` from the loopback listener, verifying the generated body is actually served.
  Failures roll back OS proxy fields and close the candidate listener.
* A pre-activation snapshot is stored in `sysproxy-ownership.json`; restoration happens only when the
  OS still reports our recorded URL. Foreign URLs and explicit edits are never overwritten. Shutdown
  cleanly restores the original proxy state even after a daemon restart/crash.
* macOS backend: per-field `networksetup` proxy commands (`-getwebproxy`, `-getsecurewebproxy`,
  `-getautoproxyurl`, `-getproxybypassdomains`, `-setautoproxyurl`, `-setautoproxystate`,
  `-setwebproxystate`, `-setsecurewebproxystate`, `-setproxybypassdomains`). Unlike the Go shipping
  build's SystemConfiguration C writer, `networksetup` retains the last URL string while disabled;
  the manager accounts for that in its released snapshot. Legacy `com.singctl.pacserver` reclaim
  still requires the exact `http.server` + `.config/singctl` ownership evidence and never touches a
  foreign agent.
* Linux backend: GNOME/GTK `gsettings` (`org.gnome.system.proxy` mode/autoconfig-url/ignore-hosts and
  `org.gnome.system.proxy.http enabled`), with exact readback verification. GNOME has no independent
  HTTPS enable switch, so a non-false `secure_web_proxy_enabled` is refused instead of faking restore.
  Non-GNOME desktops or missing schemas fail closed with the `gsettings` error.
* DNS backends are `MacDnsBackend` (`networksetup -getdnsservers/-setdnsservers`, `Empty` restores
  DHCP/DNS) and `LinuxResolvectlDnsBackend` (`resolvectl dns`). `DnsGuard` is the only writer and
  enforces the journal/readback/ownership rules.

## 3. Per-app and process routing (`process`, `neetext`)

Payloads implemented by `handle`:

| Verb | Payload |
| --- | --- |
| `PROC-LIST` | JSON array `{"PID","Name","Ports","Children"}` (macOS lsof+ps or Linux `/proc`) |
| `PROC-LIST-ROUTED` | JSON array of PIDs |
| `PROC-ROUTE <pid>` | `"OK"`; macOS registers bundle + writes extension targets; Linux restarts with proxy env (1.17 fallback) |
| `PROC-UNROUTE <pid>` / `PROC-KILL <pid>` | `"OK"` |
| `PROC-RESTART <pid>` | new PID decimal string |
| `PROC-LAUNCH ["argv",...]` | child PID decimal string |
| `APP-LIST` | JSON `{"name","bundleID","running","pids"}` (running apps with bundle IDs; `[]` on Linux) |
| `APP-LIST-ROUTED` | JSON array of bundle IDs (`[]` on Linux) |
| `APP-ROUTE <bundle>` / `APP-UNROUTE <bundle>` | `"OK"`; requires approved extension on macOS, explicit error elsewhere |
| `APP-LIST-PROXIED` | JSON `{"bundleID","name","enabled","running"}[]` from `proxied-apps.json` |
| `APP-LAUNCH <app path>` | child PID decimal string (macOS bundle, persisted enabled) |
| `APP-SET-ENABLED {"bundleID":...,"enabled":...}` | `"OK"` |
| `APP-REMOVE <bundle>` | `"OK"` |

* macOS extension contract: `~/Library/Group Containers/group.com.singctl.proxy/config.json`
  (`targets` sorted, `socksHost`, `socksPort`); `systemextensionsctl list` distinguishes
  `[activated enabled]` (routing config write allowed), waiting-for-approval (actionable error naming
  System Settings → General → Login Items & Extensions → Network Extensions), unavailable and
  unsupported. Every write is read back and compared; failure never returns `OK`.
* `APP-UNROUTE` clears live PIDs and sets the persistent store entry `enabled=false` so capture
  actually stops instead of being re-added by the union recompute.
* Linux supports `PROC-LAUNCH` / `PROC-ROUTE` / `PROC-RESTART` through proxy environment variables
  (`HTTP_PROXY/HTTPS_PROXY/ALL_PROXY`, lowercase too, Chromium `--proxy-server`, Electron
  `NODE_USE_ENV_PROXY=1`), matching 1.17. Existing-PID routes restart the process after reading
  `/proc/<pid>/cmdline`. `UNROUTE`/`KILL` terminate it. Per-app bundle routing is not supported on
  Linux and every `APP-*` mutating verb fails with a specific error before spawning/mutating state.
* `proxied-apps.json` is stored at `<config_dir>/proxied-apps.json` (0600, sorted, atomic); corrupt
  files are reported with the path rather than silently replaced.
* Native Rust extension target (`singctl-netext`, optional, compile-only here):
  `macos_native` uses `objc2-system-extensions` (`OSSystemExtensionRequest` delegate) for an
  explicit activation/approval state machine (`idle`, `requesting`, `needs-user-approval`,
  `activated`, `activated-pending-reboot`, `failed` with domain/code text). `netext_provider`
  subclasses `NETransparentProxyProvider` with `objc2-network-extension`: start/stop, TCP/UDP
  included rules, source signing-ID matching, typed versioned `handleAppMessage` IPC
  (`ping`/`status`/`getConfig`/`reloadConfig`), a TCP SOCKS5 relay over BSD sockets, and a real
  UDP SOCKS5 UDP ASSOCIATE relay (`SocksUdpAssociation`) supporting IPv4/IPv6 relay and
  destination endpoints, bounded datagram/batch sizes, 120 s idle timeout and TCP control
  liveness. `netext_core` ports SOCKS5 framing, UDP association, bounded `FlowTracker` (default
  1024 active flows, rejected-flow accounting, shutdown cancellation), target/IPC/state rules and
  loopback mock tests (IPv4 + IPv6 when available). Native TCP/UDP/IPC/activation still have no
  live NetworkExtension tests. Bundle staging is supported via `with_system_extension_executable`,
  `with_system_extension_bundle`, `verify_system_extension_bundle`, `bundle_content_digest`,
  `packaging/macos/stage-netext-bundle.sh` and `install-macos.sh --extension-bundle`; signing,
  Developer ID/Team checks and `OSSystemExtensionManager` approval remain external/VM acceptance
  steps. No per-app traffic coverage is claimed without an approved signed extension on a VM.
* Linux has no native cgroup/nft per-PID interception router (`PROC-*` env fallback remains).
  All Objective-C/NetworkExtension/SystemExtensions imports and modules are
  `cfg(target_os = "macos")` gated; Linux builds expose the explicit unsupported
  activation/`run_system_extension` results above and compile without Apple frameworks or
  macOS-only unused imports.

## 4. User startup (`startup`)

* macOS: `~/Library/LaunchAgents/com.singctl.proxy.plist` (`launchctl bootstrap gui/<uid> <plist>`,
  verified with `launchctl print`; `bootout` on disable). `RunAtLoad`/`KeepAlive` run
  `<absolute singctl> --daemon` with `SINGCTL_CONFIG_DIR=<config_dir>`.
* Linux: `~/.config/systemd/user/com.singctl.proxy.service` (`systemctl --user daemon-reload`,
  `enable --now`, verified with `is-enabled`; `disable --now` on disable). The installer writes the
  unit file but leaves it disabled; enabling is always opt-in.
* Files are marked managed (`<!-- singctl user agent (managed); do not edit -->` /
  `# singctl user unit (managed); do not edit`); foreign files with the same path are never
  overwritten or removed. Failed enable rolls back the file change. No root or system-wide service
  is used.

## 5. Reversible staged installer (`installer`)

```rust
let inst = Installer::new(root, config_dir, source_bin, TargetOs::MacOs, "1.18.0-dev.0");
inst.recover_pending()?;                 // recover an interrupted transaction first
let tx = inst.begin()?;                  // locks, stages, applies, verifies; backup kept
// optional updater work while rollback window is open
tx.commit()?;                            // removes backup/journal, writes report (or tx.rollback())
// later:
inst.uninstall()?;                       // ownership/checksum-verified removal, profiles preserved
```

* Exclusive `flock` on `<config_dir>/install.lock`; concurrent transaction returns a lock error.
* Same-filesystem hidden staging and backup directories under the target root; free-space check
  (`statvfs`) before staging; source must be a regular, non-symlink, executable file; target root and
  path components reject symlinks; output file modes `0755`/`0644`; lock/journal/state `0600`.
* Unit tests cover macOS `.app` + CLI symlink and Linux binary + `.desktop` + user unit, checksum
  verification, `begin`/`rollback` restoring a previous version byte-for-byte, commit cleanup,
  crash recovery after a forgotten transaction (including fresh install and interrupted commit), and
  tampered-target recovery refusal.
* Uninstall pre-validates every target (marker/checksum/extension digest/symlink target/owner)
  before deleting anything; modified/foreign files cause a refusal with everything left in place.
  Existing unmanaged or user-edited targets are also refused during upgrade rather than silently
  replaced. It never touches profile files in the config directory.
* Symlinked ancestors are rejected before chmod/copy/uninstall (target root, config dir, install
  parents, source binary, extension bundle, startup unit parents). On macOS only the verified
  Apple root-owned aliases `/var -> private/var` and `/tmp -> private/tmp` are allowed (checked via
  lstat owner uid 0, exact readlink target, root-owned `/private` and target directory); all other
  aliases and nested symlinks are rejected. Target/config/state/journal/
  backup/stage and startup files require the current effective UID as owner (strict for installer
  and startup manager); journal backup/stage dirs must be direct `.singctl-*` children of the
  target root. Free-space is checked before parent creation/copy. Packaging verification parses
  host `Info.plist`, CLI symlink resolution/executability, extension bundle digest, desktop entry
  semantics and launchd/systemd unit semantics (`verify_mac_launch_agent_content`,
  `verify_linux_unit_content`, `verify_linux_desktop_content`, `verify_mac_app_bundle`).
* Shell packaging helpers (`install-macos.sh`, `install-linux.sh`, `stage-netext-bundle.sh`) use
  checked absolute paths, symlink-component rejection, owner checks and checksummed manifests;
  they refuse unmanaged/modified replacements and preserve profiles.
* Integration sequence for complete uninstall:
  1. Disable startup through `StartupManager::disable()` if enabled.
  2. Call `Platform::shutdown_restore()` (restores owned proxy URL, DNS journal and leaked TUN).
  3. Call `Installer::uninstall()`.
* Remaining gaps: the installer copies a built executable; it does not sign `.app`/binaries, embed a
  signed Apple extension, verify Developer ID/Team ID, or handle macOS Gatekeeper quarantine (belongs
  to the update/verification sibling and release tooling). No updater download/rollback of this
  layout is implemented here beyond the transaction primitives.

## 6. Tested vs unverified

Automated tests in this crate (mocked runner/temp roots/loopback only) cover INI/YAML/domain import,
PAC generation and matching, PAC server and rollback, Mac/Linux proxy backends, ownership journals,
DNS guard/backends, network snapshot parsers and cleanup policy, reset plans, fail-closed detector,
process parsers/`/proc`, extension contract/status, app store/router, startup unit generation and
mocked command sequences, installer rollback/recovery/uninstall, extension executable/prebuilt bundle
staging and rollback, symlinked-parent/owner-only path refusal, edit preservation, parsed
plist/desktop/systemd/CLI verification, shell packaging and staging scripts, raw `handle` payloads,
native extension SOCKS5 framing/control-rule/typed-IPC/activation-state pure tests.

Not yet verified here (explicit missing acceptance evidence): real macOS/Linux VM OS changes (proxy
persistence across reboot, port busy, DNS restore, TUN/sleep/wake, permission denial, uninstall
restoration), real DNS resolution checks, real Apple extension approval/traffic capture (the native
`singctl-netext` target is compile-only and unsigned; UDP relay is loopback-mock tested in core
but not exercised through a live NetworkExtension), signing and embedded signed extension
packaging, real network-change event latency,
Linux non-GNOME desktops and Linux empty-resolver DNS restore, real TUN packet transfer, and Linux
target cross-compilation (only the host macOS target was built here).
