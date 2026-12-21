//go:build !windows

package main

import "syscall"

// stopOrphanPID asks a stale singctl process holding our local ports to exit.
func stopOrphanPID(pid int) error {
	return syscall.Kill(pid, syscall.SIGTERM)
}
