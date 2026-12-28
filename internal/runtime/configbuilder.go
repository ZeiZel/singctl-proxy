package runtime

import (
	"singctl/internal/protocol"
	"singctl/internal/routing"
	"singctl/internal/singbox"
)

// ProfileConfigBuilder builds the two sing-box configs from one or more parsed
// parsed profiles. It implements ConfigBuilder. Registry is the protocol
// registry every profile is rendered through — injected, not a package-level
// singleton (see docs/protocol-modules.md). LogPath, if set, redirects
// sing-box logs to a file so they don't corrupt the TUI. Ports overrides the
// local listen ports; its zero value means the defaults (socks 1080, http 2080).
// ClashAPI, if set, enables sing-box's Clash API (connection observability +
// per-server latency). URLTest tunes the multi-server failover group.
type ProfileConfigBuilder struct {
	Registry   *protocol.Registry
	Profiles   []protocol.Profile
	LogPath    string
	LogLevel   string // sing-box log level; "" means "warn" (quiet — avoids the per-connection info firehose)
	Ports      singbox.Ports
	ClashAPI   *singbox.ClashAPI
	URLTest    singbox.URLTestParams
	PinTag     string
	ForceGroup bool
	Routing    *routing.Compiled
}

func (b ProfileConfigBuilder) ProxyConfig(physIface string) ([]byte, error) {
	cfg, err := singbox.GenerateProxyConfigOpts(b.Registry, b.Profiles, singbox.ProxyOpts{
		PhysIface:  physIface,
		Ports:      b.Ports,
		ClashAPI:   b.ClashAPI,
		URLTest:    b.URLTest,
		PinTag:     b.PinTag,
		ForceGroup: b.ForceGroup,
		Routing:    b.Routing,
	})
	if err != nil {
		return nil, err
	}
	b.applyLog(&cfg)
	return singbox.MarshalIndented(cfg)
}

func (b ProfileConfigBuilder) ForwarderConfig() ([]byte, error) {
	cfg, err := singbox.GenerateForwarderConfigOpts(b.Registry, b.Profiles, singbox.ForwarderOpts{Ports: b.Ports, Routing: b.Routing})
	if err != nil {
		return nil, err
	}
	b.applyLog(&cfg)
	return singbox.MarshalIndented(cfg)
}

// BlockingConfig builds the isolated best-effort blocking TUN config (no
// profiles/outbound routing; only packets sent into this TUN are dropped,
// including DNS packets that reach it — no global/all-traffic guarantee).
func (b ProfileConfigBuilder) BlockingConfig() ([]byte, error) {
	cfg := singbox.GenerateBlockingConfig()
	b.applyLog(&cfg)
	return singbox.MarshalIndented(cfg)
}

func (b ProfileConfigBuilder) applyLog(cfg *singbox.Config) {
	if cfg.Log == nil {
		return
	}
	if b.LogPath != "" {
		cfg.Log.Output = b.LogPath
	}
	// Quiet by default: the generated configs default to "info", which logs
	// every connection and grew the log to hundreds of MB. "warn" keeps errors
	// (what we actually debug with) while dropping the per-connection firehose.
	level := b.LogLevel
	if level == "" {
		level = "warn"
	}
	cfg.Log.Level = level
}
