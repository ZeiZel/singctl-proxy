//go:build !windows

package control

import (
	"errors"
	"os"
	"syscall"
)

// isProcessAlive probes existence with signal 0: nil means alive and ours,
// EPERM means alive but owned by another user (e.g. root LaunchDaemon probed by
// the per-user CLI); only ESRCH/process-done means gone.
func isProcessAlive(pid int) bool {
	p, err := os.FindProcess(pid)
	if err != nil {
		return false
	}
	err = p.Signal(syscall.Signal(0))
	return err == nil || errors.Is(err, syscall.EPERM)
}
