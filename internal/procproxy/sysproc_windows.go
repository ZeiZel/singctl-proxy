//go:build windows

package procproxy

import (
	"os"
	"syscall"
)

// terminateProcess terminates the process on Windows (no SIGTERM for arbitrary
// non-console processes).
func terminateProcess(p *os.Process) error { return p.Kill() }

// userSysProcAttr is a no-op on Windows: there is no sudo/root model here, so
// launched children already run as the invoking user.
func userSysProcAttr(int, int) *syscall.SysProcAttr { return nil }
