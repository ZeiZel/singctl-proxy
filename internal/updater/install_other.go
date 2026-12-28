//go:build !darwin

package updater

import "fmt"

func SpawnDetachedInstaller(pkgPath, logPath string) error {
	return fmt.Errorf("signed pkg updates are supported only on macOS")
}
