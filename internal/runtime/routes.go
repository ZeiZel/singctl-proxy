package runtime

import (
	"strings"

	"singctl/internal/netstate"
)

// OrphanTunDevices returns at most one tunnel-interface name that is
// unambiguously our crashed forwarder/blocker TUN: a numeric utunN carrying
// BOTH the exact configured IPv4 (derived from ourPrefix, normally 198.18.0.1)
// and the exact configured IPv6 (netstate.OurTunIPv6) as corroboration in
// ifconfig. Prefix-sharing (e.g. 198.18.0.2), missing/conflicting IPv6, multiple
// matching devices, or non-numeric names are all skipped. It NEVER selects a
// foreign (Cisco) tunnel.
func OrphanTunDevices(ifaces []netstate.IfaceInfo, ourPrefix string) []string {
	exactIPv4 := ourPrefix
	if strings.HasSuffix(exactIPv4, ".") {
		exactIPv4 += "1"
	}
	return netstate.AppOwnedTunDevices(ifaces, exactIPv4, netstate.OurTunIPv6)
}

// cleanupCommands returns the argv lists that destroy an unambiguously
// app-owned leaked TUN device. It intentionally emits ONLY `ifconfig <dev>
// destroy`: no global/scoped route deletes, no pf commands, and no blanket
// cleanup. Destroying the app-owned interface is best effort and lets the
// kernel remove routes attached to that interface; ownership is never inferred
// from a shared address prefix, and any uncertainty yields no commands at all.
func cleanupCommands(ifaces []netstate.IfaceInfo, ourPrefix string) [][]string {
	devs := OrphanTunDevices(ifaces, ourPrefix)
	if len(devs) == 0 {
		return nil
	}
	cmds := make([][]string, 0, len(devs))
	for _, dev := range devs {
		cmds = append(cmds, []string{"/sbin/ifconfig", dev, "destroy"})
	}
	return cmds
}
