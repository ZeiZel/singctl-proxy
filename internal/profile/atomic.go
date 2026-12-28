package profile

import (
	"os"
	"path/filepath"
	"runtime"
)

// WriteFileAtomic implements AtomicFileFS for the real filesystem. It creates
// a fresh 0600 temp file in the destination's own directory, writes/chowns it
// through the open descriptor (fchown, never os.Chown/symlink path), fsyncs,
// closes and atomically renames it over name. The target is never followed if
// it is a symlink; the rename replaces the symlink entry itself. Temp files
// are always removed on failure.
func (OSFS) Rename(oldpath, newpath string) error       { return os.Rename(oldpath, newpath) }
func (OSFS) RemoveAll(path string) error                { return os.RemoveAll(path) }
func (OSFS) ReadDir(name string) ([]os.DirEntry, error) { return os.ReadDir(name) }

func (OSFS) WriteFileAtomic(name string, data []byte, perm os.FileMode, uid, gid int) (err error) {
	dir := filepath.Dir(name)
	f, err := os.CreateTemp(dir, ".proxy-pin-*")
	if err != nil {
		return err
	}
	tmp := f.Name()
	open := true
	committed := false
	defer func() {
		if open {
			_ = f.Close()
		}
		if !committed {
			_ = os.Remove(tmp)
		}
	}()
	if err = f.Chmod(perm); err != nil {
		return err
	}
	if _, err = f.Write(data); err != nil {
		return err
	}
	if err = f.Sync(); err != nil {
		return err
	}
	if uid >= 0 && gid >= 0 {
		if chownErr := f.Chown(uid, gid); chownErr != nil {
			// On Windows os.File.Chown is always unsupported; keep the other
			// platforms strict so root->user ownership cannot be silently
			// skipped on Unix.
			if runtime.GOOS != "windows" {
				err = chownErr
				return err
			}
		}
	}
	if err = f.Close(); err != nil {
		open = false
		return err
	}
	open = false
	if err = os.Rename(tmp, name); err != nil {
		return err
	}
	committed = true
	return nil
}
