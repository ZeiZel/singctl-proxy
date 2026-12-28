//go:build darwin

package updater

import (
	"fmt"
	"os"
	"os/exec"
	"strings"
	"syscall"
)

// SpawnDetachedInstaller starts Apple's system installer in a new session so
// it survives the preinstall script booting out and terminating this daemon.
// It receives only the root-owned staged package path and fixed flags: no
// shell, no user-controlled URL or command. Gatekeeper is not bypassed and no
// quarantine attributes are touched.
func SpawnDetachedInstaller(pkgPath, logPath string) error {
	// Only a *.pkg regular file at the staging path is acceptable. Anything else
	// (a directory, a dmg, a script) is refused before it reaches Apple code.
	if !strings.HasSuffix(pkgPath, ".pkg") {
		return fmt.Errorf("staged package must have a .pkg extension")
	}
	info, err := os.Lstat(pkgPath)
	if err != nil {
		return fmt.Errorf("staged package missing: %w", err)
	}
	if !info.Mode().IsRegular() || info.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("staged package is not a regular file")
	}
	// Root-owned, not group/world writable, and never group/world readable: the
	// detached installer reads it as root, no other user needs it.
	if info.Mode().Perm()&0o077 != 0 {
		return fmt.Errorf("staged package permissions are too broad (want 0600)")
	}
	devnull, err := os.Open(os.DevNull)
	if err != nil {
		return err
	}
	defer devnull.Close()
	// O_NOFOLLOW + create-only: the installer never truncates an existing file,
	// and a symlink planted at the log path is refused.
	logFile, err := os.OpenFile(logPath, os.O_CREATE|os.O_WRONLY|os.O_EXCL|syscall.O_NOFOLLOW, 0o600)
	if err != nil {
		return fmt.Errorf("open installer log: %w", err)
	}
	defer logFile.Close()
	cmd := exec.Command("/usr/sbin/installer", "-pkg", pkgPath, "-target", "/")
	cmd.Stdin = devnull
	cmd.Stdout = logFile
	cmd.Stderr = logFile
	cmd.Env = []string{
		"PATH=/usr/bin:/bin:/usr/sbin:/sbin",
		"HOME=/var/root",
		"LC_ALL=C",
	}
	cmd.Dir = "/"
	// Setsid detaches the installer from the daemon's session and process
	// group. A package preinstall boots out the LaunchDaemon and kills
	// /usr/local/bin/singctl; the detached installer is reparented to launchd
	// and continues to completion.
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	if err := cmd.Start(); err != nil {
		return fmt.Errorf("start system installer: %w", err)
	}
	_ = cmd.Process.Release()
	return nil
}
