//go:build windows

package control

import (
	"errors"

	"golang.org/x/sys/windows"
)

// isProcessAlive queries the process handle instead of os.Process.Signal,
// which does not support signal 0 on Windows. Access denied still means the
// process exists (owned by another/elevated user); a terminated process does
// not report STILL_ACTIVE.
func isProcessAlive(pid int) bool {
	if pid <= 0 {
		return false
	}
	h, err := windows.OpenProcess(
		windows.PROCESS_QUERY_LIMITED_INFORMATION|windows.SYNCHRONIZE,
		false, uint32(pid),
	)
	if err != nil {
		return errors.Is(err, windows.ERROR_ACCESS_DENIED)
	}
	defer windows.CloseHandle(h)
	var code uint32
	if err := windows.GetExitCodeProcess(h, &code); err != nil {
		return false
	}
	return code == 259 // STILL_ACTIVE
}
