// Package sysproxy owns the macOS system-proxy (PAC — Proxy Auto-Config)
// toggle, closing the gap with the neighbouring mac-proxy Makefile/scripts
// (`proxy-on`, `proxy-pac`, `proxy-off`, `proxy-status`, `gen-pac.sh`,
// `gen-exclude-pac.sh`) so singctl is a full replacement for it — including
// the bypass-domain list and secure-web-proxy status those scripts also
// drove, which this package now covers too (see networksetup.go).
//
// Four pieces:
//
//   - PAC generation (pac.go): GeneratePAC renders the include-mode
//     (allowlist-only) or exclude-mode (proxy-everything-except) PAC script
//     from a Config, semantically identical to the original shell
//     generators — same corporate/RFC1918/CGNAT/link-local/.ru/.xn--p1ai/
//     simple-hostname carve-outs, same domain+subdomain suffix matching —
//     except those carve-outs are now DATA (Config.Direct), not code; see
//     DefaultDirectRules. It stays human-readable, since the .pac file it
//     produces is user-inspectable.
//
//   - Config (config.go) + the INI rules format (ini.go): the mode
//     (off/exclude/include), the local proxy the PAC points at, the [proxy]
//     (force-through) and [direct] (never-proxy) rule lists — each a mix of
//     bare domains, glob patterns, and CIDRs — the bypass_plain_hostnames
//     toggle, the macOS network service name, and the localhost PAC-server
//     port. INI (ini.go's doc comment has the full grammar) is the primary
//     serialization SYSPROXY-CONFIG returns and SYSPROXY-IMPORT prefers;
//     legacy YAML and a plain newline-separated domain list (what
//     packaging/macos/proxy-domains.txt is, and what a user will paste) are
//     still accepted on import — see DecodeImport.
//
//   - System application: the macOS daemon reads proxy settings with
//     networksetup and writes just the Proxies dictionary using
//     SystemConfiguration. Reapplying all network preferences would also
//     replace temporary DNS set by another VPN. Non-cgo builds retain the
//     networksetup command adapter.
//
//   - PAC server (pacserver.go): a tiny in-process localhost HTTP server
//     replacing the Makefile's separate LaunchAgent.
//
// A fresh Manager is inert. Restore stages saved rules while stopped and
// may release a verified stale fixed-port PAC or conservatively disable an
// unmarked legacy ephemeral PAC while preserving its URL and bypass list.
// Ownership of an unmarked URL is inferred, so ambiguous settings are left
// untouched. Resume installs the PAC only after the local proxy starts.
// Suspend restores the pre-activation settings without forgetting the rules.
// No background process watches preferences.
package sysproxy
