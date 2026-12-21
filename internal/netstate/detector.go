package netstate

import (
	"context"

	"singctl/internal/types"
)

// OurTunAddrPrefix is the IPv4 prefix of our own forwarder TUN (198.18.0.0/30,
// decision D7). A tunnel carrying the exact configured address is ours, not
// Cisco; sharing the prefix alone is not sufficient.
const OurTunAddrPrefix = "198.18.0."

// Exact addresses configured on sing-box's TUN inbound (see
// internal/singbox/generate.go tunAddress). Cleanup requires both the exact
// IPv4 and this IPv6 as corroboration before treating an interface as ours.
const (
	OurTunIPv4 = "198.18.0.1"
	OurTunIPv6 = "fdfe:dcba:9876::1"
)

// Detector produces a passive NetState snapshot from a read-only source.
type Detector struct {
	run           CommandRunner
	ourAddrPrefix string
}

// New returns a Detector using the given command runner.
func New(run CommandRunner) *Detector {
	return &Detector{run: run, ourAddrPrefix: OurTunAddrPrefix}
}

// Observe gathers interface and route state and derives a NetState. It is
// strictly read-only and never touches Cisco. A missing default route (route
// command failing) is tolerated — it just yields an empty DefaultRouteIface.
func (d *Detector) Observe(ctx context.Context) (types.NetState, error) {
	ifOut, err := d.run.Run(ctx, "ifconfig")
	if err != nil {
		return types.NetState{}, err
	}
	nsOut, err := d.run.Run(ctx, "netstat", "-rn", "-f", "inet")
	if err != nil {
		return types.NetState{}, err
	}
	// The route command is best-effort for the legacy command-backed detector;
	// production Darwin wiring uses NewKernel and does not execute it.
	rtOut, _ := d.run.Run(ctx, "route", "-n", "get", "default")

	ifaces := ParseIfconfig(ifOut)
	defIface := netstatEffectiveDefault(nsOut, ParseRouteGetDefault(rtOut))
	defaults := ParseNetstatDefaults(nsOut)
	tunnels := classifyTunnels(ifaces, defIface, d.ourAddrPrefix)

	ciscoActive := false
	ciscoOwnsDefault := false
	for _, t := range tunnels {
		if t.IsOurs {
			continue
		}
		// A foreign tunnel with an IPv4 that either carries the Cisco NOARP
		// signature or owns the default route = Cisco is connected.
		if t.HasIPv4 && (t.NoARP || t.OwnsDefault) {
			ciscoActive = true
		}
		// Full-tunnel: a foreign tunnel holds the default route. Split-tunnel
		// leaves the default on the physical NIC, so this stays false there.
		if t.OwnsDefault {
			ciscoOwnsDefault = true
		}
	}

	return types.NetState{
		DefaultRouteIface: defIface,
		PhysicalIface:     pickPhysical(defaults),
		Tunnels:           tunnels,
		CiscoActive:       ciscoActive,
		CiscoOwnsDefault:  ciscoOwnsDefault,
	}, nil
}
