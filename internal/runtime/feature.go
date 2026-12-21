package runtime

import "singctl/internal/feature"

// FeatureDescriptor describes the proxy/VPN mode + run options for the CLI.
func FeatureDescriptor() feature.Descriptor {
	flags := []feature.FlagSpec{
		{Names: []string{"p", "proxy"}, Usage: "enable proxy mode at startup"},
		{Names: []string{"vpn"}, Usage: "enable VPN (TUN) mode at startup"},
	}
	if FailClosedSupported {
		flags = append(flags, feature.FlagSpec{Names: []string{"vpn-fail-closed"},
			Usage: "opt in (macOS only, persistent): after unexpected VPN loss start an isolated best-effort blocking TUN instead of proxy fallback; only packets reaching it are rejected (no all-traffic/DNS guarantee, no protection if singctl stops)"})
	}
	flags = append(flags,
		feature.FlagSpec{Names: []string{"port"}, Placeholder: "<n>", Default: "1080/2080",
			Usage: "local SOCKS port (HTTP listens on port+1)", Env: []string{"SINGCTL_PORT"}},
		feature.FlagSpec{Names: []string{"headless"}, Usage: "run in the foreground (required to actually run the proxy)"},
		feature.FlagSpec{Names: []string{"l", "logs"}, Usage: "stream logs to stdout"},
		feature.FlagSpec{Names: []string{"verbose"}, Usage: "verbose sing-box logs (level=info; quiet warn by default)"},
		feature.FlagSpec{Names: []string{"daemon"}, Usage: "run detached in the background and exit (manage via --status/--stop)"},
	)
	return feature.Descriptor{
		Name:    "proxy",
		Title:   "Mode and startup",
		Summary: "proxy / VPN / ports",
		Doc: "Controls the run mode: local proxy (SOCKS+HTTP) or " +
			"system VPN (TUN). There is no interactive terminal UI: --headless " +
			"runs in the foreground, --daemon detaches to the background.",
		Flags: flags,
	}
}
