//go:build windows

package main

import (
	"fmt"
	"os"
)

// stopOrphanPID terminates a stale singctl process holding our local ports.
// Windows has no SIGTERM for arbitrary processes; only signal our own binary.
func stopOrphanPID(pid int) error {
	if pid <= 0 {
		return fmt.Errorf("invalid pid %d", pid)
	}
	p, err := os.FindProcess(pid)
	if err != nil {
		return err
	}
	return p.Kill()
}
