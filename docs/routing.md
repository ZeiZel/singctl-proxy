# Happ routing profiles (1.17.3)

Singctl 1.17.3 can import Happ-compatible routing profiles and apply them to
**both** generated sing-box configs:

- the persistent PROXY instance (SOCKS 1080 / HTTP 2080, used by apps and PAC);
- the VPN TUN-FORWARDER instance (all system traffic in VPN mode).

The macOS app exposes this in **Routing**; the same operations are available as
CLI/control commands below. Everything here is per-user state under
`~/.config/singctl/routing`; nothing is activated for other macOS users.

## One-click preset

The mandatory RoscomVPN Happ preset is pinned in code (`routing.PresetURL`):

```
https://raw.githubusercontent.com/hydraponique/roscomvpn-routing/main/HAPP/DEFAULT.JSON
```

The app's **Routing → Enable preset** button, `singctl --routing-import preset`,
or the control command `ROUTING-IMPORT preset` imports this profile and all of
its actual routing groups:

- `BlockSites` / `BlockIp` → `block`
- `ProxySites` / `ProxyIp` → `proxy`
- `DirectSites` / `DirectIp` → `direct`
- custom `Geositeurl` `geosite.dat` and `Geoipurl` `geoip.dat`
- `DnsHosts` DNS pins
- `RouteOrder: block-proxy-direct`, `DomainStrategy: IPIfNonMatch`,
  `GlobalProxy: true` (default `proxy`)

`block`, `proxy`/`socks-out`, and `direct` are emitted in that order. Domain
rules run first; if none match, an explicit sing-box `resolve` rule resolves the
destination and the IP rules run in `block → proxy → direct` order. This mirrors
Happ/Xray `IPIfNonMatch` without changing the existing `final: proxy` (proxy
mode) or `final: socks-out` (VPN forwarder mode).

## Precedence and preserved local rules

Both generated configs use this order:

1. `sniff` (and `hijack-dns` in the VPN TUN config).
2. VPN loop-guard direct routes for literal-IP proxy servers (VPN only).
3. Local **firewall** rules (`block`/`allow`) — always win.
4. Imported profile **block → proxy → direct** domain rules / custom geosite
   rule-sets.
5. Existing local `.ru` / IDN domain direct rule.
6. `resolve` action (only when the profile has IP rules).
7. Imported profile **block → proxy → direct** IP rules / custom geoip
   rule-sets.
8. Existing local private-IP direct rule (`ip_is_private`).
9. Default outbound: `proxy` / `socks-out` (default proxy).

Firewall rules are also rendered into the VPN forwarder now, so a VPN session
does not bypass the local firewall. With no routing profile and no firewall,
generated configs remain byte-identical to the previous release.

## Custom `geosite.dat` / `geoip.dat`

The importer fetches the profile's `Geositeurl` and `Geoipurl` using a bounded
standard-library protobuf wire decoder (no new dependency):

- v2ray `GeoSiteList` / `GeoSite` / `Domain` entries: `plain`→`domain_keyword`,
  `regexp`→`domain_regex`, `domain`→`domain_suffix`, `full`→`domain`;
- v2ray `GeoIPList` / `GeoIP` / `CIDR` entries: IPv4/IPv6 CIDRs (prefix bounds
  checked; reverse-match groups rejected);
- unknown fields are skipped, while malformed wire types, truncated messages,
  invalid addresses/regexps/CIDRs, >16 MiB files, >4096 groups, >1,000,000
  entries, or nesting deeper than 8 fail closed;
- every `geosite:` / `geoip:` reference in the profile must exist and be
  non-empty in the downloaded data;
- each referenced group becomes a source-format (`version: 3`) local sing-box
  rule-set file in the snapshot directory. The route references them through
  `route.rule_set`; only referenced groups are written.

## DNS host pins

`DnsHosts` entries become a sing-box `hosts` DNS server with `predefined`
addresses and a DNS rule placed before bootstrap/DoH rules. The preset pins
`lkfl2.nalog.ru → 213.24.64.175` and `lknpd.nalog.ru → 213.24.64.181`.
Bootstrap resolution for pinned proxy/probe hostnames is skipped so the pin
wins. At compile time each pin is also resolved through the profile/local
policy and emitted as a route pin (`domain` + `override_address` + block/proxy/
direct outbound) after firewall and before profile domain rules; direct outbound
therefore connects to the pinned IP instead of asking the system resolver. The
existing proxied DoH resolver stays in place; Happ's `RemoteDns` /
`DomesticDns*` display fields do not replace it.

## PAC integration (no GeoIP bloat)

When a routing profile is active, the system PAC gets a compact **domain-only**
overlay:

- profile **block and proxy** domain rules (including geosite groups), local
  **firewall block domains**, and **`DnsHosts` pin domains** are evaluated
  **before** every PAC `[direct]` rule, including a `*` or `*.ru` wildcard and
  profile DIRECT rules, and return `PROXY 127.0.0.1:2080`. The daemon then
  applies the real firewall/block/proxy/direct decision (and the pin route).
- profile **direct** domain rules and ordinary PAC `[direct]` rules return
  `DIRECT` for other matches, but can never bypass a firewall block or DNS pin.
- exact, suffix, keyword, and regex domain predicates are supported;
- **IP CIDRs and `geoip.dat` groups are never put into the PAC** — they stay in
  the daemon/routing config. On the real preset the PAC override is roughly
  2,000 domain predicates; the 36k+ GeoIP CIDRs are not copied.
- while the overlay is active the macOS per-service bypass-domain list is
  emptied, because OS bypass matching happens outside the PAC and a wildcard
  like `*.ru` would otherwise skip a profile/firewall/pin override. The PAC
  still returns `DIRECT` for every direct rule. On restart, an empty bypass list
  is recognized as singctl's own suppressed list together with the canonical
  ephemeral PAC URL, so a dead PAC left by a crash is still disabled safely.
- routing changes regenerate the served PAC and bypass list immediately; a
  profile import/refresh also reloads the running proxy/VPN without changing the
  active mode.

System-proxy **Exclude** mode is the recommended mode with a routing profile
(default proxy). **Include** mode keeps its explicit allowlist semantics; it
still sends routing block/proxy overrides to the daemon, but unrelated hosts
remain `DIRECT` per Include mode.

## Import sources and safety

Accepted sources:

- `preset` (aliases: `preset:roscom`, `preset:roscomvpn`, `roscomvpn-preset`, or
  the exact preset URL);
- a public `https://…` Happ profile URL (Happ's JSON format);
- `happ://routing/onadd/<base64-json>` (standard/URL-safe base64, padded or
  unpadded). `happ://routing/add/...` and `happ://routing/off` are rejected
  because they do not mean "add and enable".

Safety properties:

- only HTTPS on port 443 is allowed; `file://`, `http://`, credentials in URLs,
  localhost/local hostnames, private, loopback, link-local, CGNAT, metadata,
  documentation, multicast/reserved IPs and redirects to any of them are
  rejected;
- hostnames are resolved and only public IPs are dialed; the environment's
  HTTP(S)_PROXY is ignored;
- per-response caps: 1 MiB profile, 16 MiB each geodata file; 45 s attempt
  timeout; at most 5 HTTPS redirects (each revalidated);
- profile semantics are validated before adoption: `GlobalProxy=true`,
  `FakeDNS=false`, `DomainStrategy=IPIfNonMatch`, `RouteOrder=block-proxy-direct`
  (defaults to that when absent), valid DNS pins/CIDRs/domains/regexps, and both
  geodata URLs present;
- the macOS URL handler (`CFBundleURLTypes`, scheme `happ`) only accepts
  `happ://routing/onadd/...`. It shows a native confirmation alert before
  sending anything to the daemon; cancelling changes nothing.

## Persistence, freshness, and failures

```
~/.config/singctl/routing/state.json                         atomic state/source
~/.config/singctl/routing/snapshots/<id>/profile.json        last good profile
~/.config/singctl/routing/snapshots/<id>/compiled.json       compiled route policy
~/.config/singctl/routing/snapshots/<id>/rulesets/*.json     local sing-box rule-sets
```

- A new import/refresh writes a complete versioned snapshot directory and
  renames it into place, then activates the new overlay/runtime **before**
  atomically replacing `state.json` (0600 files, temp-file + fsync + rename,
  chowned to the real `SUDO_USER` user). Old snapshot files are pruned only
  after state commit succeeds.
- Import, refresh and removal are transactional: if PAC activation, runtime
  reload (proxy/VPN), or state commit fails, the previous in-memory state,
  last-good snapshot files, PAC overlay, runtime mode/config and state pointer
  are restored, and the candidate snapshot is pruned. The generated config
  builder always reads the current executor routing policy, never a stale
  snapshot captured when a manager was built.
- A fetch/compile refresh failure retains the last good snapshot and only
  atomically records `last_attempt` and `last_error`, while `snapshot_id`,
  `last_success`, `summary`, and the compiled policy stay unchanged.
- A state/snapshot corruption warning at startup leaves routing inactive rather
  than blocking the daemon.
- Startup restores persisted firewall + routing state before building the
  system-proxy manager, the first proxy manager/config, or LoadLink, so the
  initial PAC overlay and generated config actually use the restored profile.
- Automatic refresh runs daily (24 h cadence anchored to `last_attempt`; a
  failed attempt backs off to the next daily slot). The daemon checks shortly
  after startup and then every 5 minutes, calling
  `RefreshRoutingIfDue`. `fresh` means the last success is younger than 24 h.
- Manual **Refresh now** / `--routing-refresh` refetches immediately; **Remove** /
  `--routing-remove` deactivates PAC/runtime transactionally and only then
  deletes `state.json` and snapshots; on failure everything is restored.

## Control commands (local)

The daemon must be running (or use the macOS app). These commands need no root:

```sh
# Enable the mandatory RoscomVPN preset
singctl --routing-import preset

# Enable a similar public HTTPS Happ profile
singctl --routing-import https://example.com/path/DEFAULT.JSON

# Enable via Happ deep link (single-quoted; asks nothing in CLI because invoking
# the command is the explicit confirmation; the macOS URL handler asks first)
singctl --routing-import 'happ://routing/onadd/<base64>'

# Check active profile, snapshot, freshness, counts and last error (JSON)
singctl --routing-status

# Manual refresh / remove
singctl --routing-refresh
singctl --routing-remove
```

Raw Unix-control-socket verbs (one line per request):

| Command | Argument | Reply |
| --- | --- | --- |
| `ROUTING-STATUS` | — | JSON `RoutingStatus` (`active`, `name`, `source_kind`, `source`, `snapshot_id`, `added_at`, `last_attempt`, `last_success`, `last_error`, `next_refresh`, `fresh`, `domain_strategy`, `route_order`, `default_outbound`, `summary`) |
| `ROUTING-IMPORT` | `preset`, `https://…`, or `happ://routing/onadd/…` | `OK` or `ERR …` |
| `ROUTING-REFRESH` | — | `OK` or `ERR …` (failure keeps last good snapshot) |
| `ROUTING-REMOVE` | — | `OK` or `ERR …` |

Example with `nc` against the daemon socket (path is in `~/.config/singctl/instance.json`):

```sh
printf 'ROUTING-STATUS\n' | nc -U ~/.config/singctl/control.sock
printf 'ROUTING-IMPORT preset\n' | nc -U ~/.config/singctl/control.sock
```

To verify the routing result locally with isolated fixtures (no root, no
network configuration, no live daemon):

```sh
go test ./internal/routing ./internal/profile ./internal/sysproxy ./internal/singbox ./internal/app ./cmd/singctl -run 'Routing|RoutingOverlay|Preset|Geodata|HTTPSURL|Overlay|Freshness|StartupRestores'
```

Real embedded-engine integration (starts the actual sing-box proxy on loopback
with a synthetic profile/geodata, local synthetic VLESS server and loopback HTTP
targets; no real remote; also validates the forwarder config):

```sh
go test -tags "integration singbox with_utls with_clash_api with_quic with_wireguard with_gvisor" \
  ./internal/core -run 'TestDecodeOptions_RoutingProfileProxyAndForwarder|TestRoutingRuntimeIntegration_SyntheticLoopback' -v
```

Opt-in isolated live RoscomVPN fetch/compile smoke (current GitHub
`HAPP/DEFAULT.JSON` + its current custom geosite/geoip, repeated refresh; uses
only temporary directories and never reads/writes user profiles, system proxy,
or live daemon state):

```sh
SINGCTL_ROUTING_LIVE=1 go test -tags integration ./internal/app \
  -run TestRoutingLiveRoscomFetchCompileSmoke -count=1 -v
```

## Limitations

- The sandboxed App Store SKU has no daemon-side Happ importer yet; its Routing
  screen reports the backend error.
- Only Happ `RouteOrder=block-proxy-direct`, `GlobalProxy=true`,
  `DomainStrategy=IPIfNonMatch`, `FakeDNS=false` are accepted; other semantics
  are rejected instead of silently approximated.
- Geodata must be v2ray protobuf `geosite.dat` / `geoip.dat` (not sing-box
  `.srs` or MaxMind `.mmdb`).
- Happ `DnsHosts` pins are applied; `RemoteDNS*`/`DomesticDNS*` metadata does not
  replace the existing DoH resolver.
- Source/geodata downloads require public internet hosts; private mirrors/local
  files are intentionally unsupported.
