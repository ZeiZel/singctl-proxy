//go:build windows

package updater

import (
	"fmt"
	"os"
)

const osNoFollow = 0

func fileOwnerUID(info os.FileInfo) (uint32, bool) { return 0, false }

func freeSpace(path string) (uint64, error) { return 1 << 40, nil }

func lockFileExclusive(path string) (func(), error) {
	return nil, fmt.Errorf("the singctl updater is supported only on macOS")
}
