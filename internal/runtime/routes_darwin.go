//go:build darwin

package runtime

import (
	"context"
	"os/exec"
	"time"

	"singctl/internal/netstate"
)

// OSRouteController cleans up orphan forwarder TUN devices left by a crashed
// previous run. It destroys ONLY a single numeric utun device carrying BOTH the
// exact configured IPv4 and IPv6 addresses (see OrphanTunDevices) — never Cisco
// or prefix-sharing foreign tunnels. No global route deletes / pf. Requires
// root; best-effort (never blocks startup on failure).
type OSRouteController struct{}

func NewOSRouteController() OSRouteController { return OSRouteController{} }

func (OSRouteController) CleanupOrphans() error {
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, "/sbin/ifconfig").Output()
	if err != nil {
		return nil
	}
	// Destroy our leaked TUN device only when ownership is unambiguous
	// (cleanupCommands returns nil otherwise); attached routes are left to the
	// kernel when the app-owned interface is destroyed.
	for _, argv := range cleanupCommands(netstate.ParseIfconfig(out), netstate.OurTunAddrPrefix) {
		_ = exec.CommandContext(ctx, argv[0], argv[1:]...).Run()
	}
	return nil
}
