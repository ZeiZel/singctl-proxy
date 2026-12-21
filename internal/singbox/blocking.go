package singbox

// GenerateBlockingConfig builds the isolated, app-owned best-effort emergency
// blocking TUN used only after an unexpected VPN tunnel loss and only when the
// user explicitly opted in. It installs strict IPv4+IPv6 default routes via the
// ordinary sing-box tun inbound (no pf, no global firewall edits, no rules in
// any other interface), has NO direct/proxy/DNS outbound, and sends packets
// that reach this TUN (including DNS) to the built-in block outbound. No server
// or proxy configuration is referenced, so it cannot fall back to DIRECT;
// coverage is best effort and ends if singctl itself stops.
func GenerateBlockingConfig() Config {
	return Config{
		Log: ptrLog(),
		Inbounds: []any{
			TunInbound{
				Type:        "tun",
				Tag:         tunTag,
				Address:     tunAddress,
				AutoRoute:   true,
				StrictRoute: true,
				Stack:       "system",
			},
		},
		Outbounds: []any{
			BlockOutbound{Type: "block", Tag: blockTag},
		},
		Route: &Route{
			Final: blockTag,
		},
	}
}
