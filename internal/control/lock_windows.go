//go:build windows

package control

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"

	"golang.org/x/sys/windows"
)

// InstanceLock is held for the complete lifetime of a daemon process. The
// Windows implementation uses an exclusive byte-range lock (LockFileEx) on the
// persistent instance.lock file so a second instance cannot silently bypass
// single-instance ownership.
type InstanceLock struct {
	f *os.File
}

func (l *InstanceLock) FD() uintptr {
	if l == nil || l.f == nil {
		return 0
	}
	return l.f.Fd()
}

func (l *InstanceLock) File() *os.File {
	if l == nil {
		return nil
	}
	return l.f
}

func lockFileExclusive(f *os.File) error {
	if f == nil {
		return errors.New("invalid lock file")
	}
	var overlapped windows.Overlapped
	err := windows.LockFileEx(
		windows.Handle(f.Fd()),
		windows.LOCKFILE_EXCLUSIVE_LOCK|windows.LOCKFILE_FAIL_IMMEDIATELY,
		0, 1, 0, &overlapped,
	)
	if err != nil {
		return fmt.Errorf("instance already locked: %w", err)
	}
	return nil
}

func AdoptInstanceLock(dir string, fd uintptr) (*InstanceLock, error) {
	if fd == 0 {
		return nil, errors.New("invalid inherited lock descriptor")
	}
	f := os.NewFile(fd, "singctl-instance-lock")
	if f == nil {
		return nil, errors.New("invalid inherited lock descriptor")
	}
	actual, err := f.Stat()
	if err != nil {
		_ = f.Close()
		return nil, err
	}
	expected, err := os.Stat(LockPath(dir))
	if err != nil || !os.SameFile(actual, expected) || !actual.Mode().IsRegular() {
		_ = f.Close()
		return nil, errors.New("inherited descriptor is not the instance lock")
	}
	if err := lockFileExclusive(f); err != nil {
		_ = f.Close()
		return nil, err
	}
	return &InstanceLock{f: f}, nil
}

func AcquireInstanceLock(dir string) (*InstanceLock, error) {
	if dir == "" {
		return nil, errors.New("empty config directory")
	}
	return acquireLock(LockPath(dir))
}

func acquireLock(path string) (*InstanceLock, error) {
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return nil, err
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, fmt.Errorf("open instance lock: %w", err)
	}
	if err := lockFileExclusive(f); err != nil {
		_ = f.Close()
		return nil, err
	}
	return &InstanceLock{f: f}, nil
}

func (l *InstanceLock) Close() error {
	if l == nil || l.f == nil {
		return nil
	}
	// Closing the last handle releases the LockFileEx byte-range lock.
	return l.f.Close()
}
