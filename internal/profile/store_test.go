package profile

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

type chownCall struct {
	name     string
	uid, gid int
}

type fakeFS struct {
	files  map[string][]byte
	chowns []chownCall
}

func newFakeFS() *fakeFS { return &fakeFS{files: map[string][]byte{}} }

func (f *fakeFS) MkdirAll(string, os.FileMode) error { return nil }
func (f *fakeFS) WriteFile(n string, d []byte, _ os.FileMode) error {
	f.files[n] = append([]byte(nil), d...)
	return nil
}
func (f *fakeFS) ReadFile(n string) ([]byte, error) {
	d, ok := f.files[n]
	if !ok {
		return nil, os.ErrNotExist
	}
	return d, nil
}
func (f *fakeFS) Chown(n string, uid, gid int) error {
	f.chowns = append(f.chowns, chownCall{n, uid, gid})
	return nil
}
func (f *fakeFS) Remove(n string) error {
	if _, ok := f.files[n]; !ok {
		return os.ErrNotExist
	}
	delete(f.files, n)
	return nil
}

func TestStore_Save_WritesUnderRealUserHome_AndChowns(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/Users/mikhail", 501, 20)
	if err := s.Save("vless://uuid@host:443"); err != nil {
		t.Fatal(err)
	}

	wantPath := filepath.Join("/Users/mikhail", ".config", "singctl", "profile.txt")
	if got, ok := fs.files[wantPath]; !ok || string(got) != "vless://uuid@host:443" {
		t.Fatalf("profile not written to %s (files: %v)", wantPath, fs.files)
	}
	// Both the dir and the file must be chowned back to the real user.
	var fileChowned bool
	for _, c := range fs.chowns {
		if c.uid != 501 || c.gid != 20 {
			t.Errorf("chown to %d:%d, want 501:20", c.uid, c.gid)
		}
		if c.name == wantPath {
			fileChowned = true
		}
	}
	if !fileChowned {
		t.Error("profile file was not chowned back to the real user")
	}
	if !strings.Contains(wantPath, "/Users/mikhail/") {
		t.Error("must write under the real user's home")
	}
}

func TestStore_Load_RoundTrip_AndMissing(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/home/u", 1000, 1000)

	if got, err := s.Load(); err != nil || got != "" {
		t.Fatalf("empty load = (%q,%v), want (\"\",nil)", got, err)
	}
	if err := s.Save("  vless://x@y:1  "); err != nil {
		t.Fatal(err)
	}
	got, err := s.Load()
	if err != nil {
		t.Fatal(err)
	}
	if got != "vless://x@y:1" {
		t.Errorf("loaded %q, want trimmed link", got)
	}
}

func TestAutostartMode_DefaultsToOffAndRoundTrips(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/home/u", 1000, 1000)

	// F2 item 2: a fresh install (nothing ever saved) must default to "off",
	// never re-derive an old --vpn flag or any other implicit mode.
	got, err := s.LoadAutostartMode()
	if err != nil || got != "off" {
		t.Fatalf("fresh LoadAutostartMode = (%q,%v), want (\"off\",nil)", got, err)
	}

	if err := s.SaveAutostartMode("vpn"); err != nil {
		t.Fatalf("SaveAutostartMode: %v", err)
	}
	got, err = s.LoadAutostartMode()
	if err != nil || got != "vpn" {
		t.Fatalf("LoadAutostartMode after save = (%q,%v), want (\"vpn\",nil)", got, err)
	}
}

func TestIntroMarker(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/home/u", 1000, 1000)
	if s.HasSeenIntro() {
		t.Fatal("fresh store should not have seen the intro")
	}
	if err := s.MarkIntroSeen(); err != nil {
		t.Fatalf("MarkIntroSeen: %v", err)
	}
	if !s.HasSeenIntro() {
		t.Error("after MarkIntroSeen, HasSeenIntro should be true")
	}
}

func TestVPNFailClosed_DefaultsFalseAndRoundTrips(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/home/u", 1000, 1000)

	got, err := s.LoadVPNFailClosed()
	if err != nil || got {
		t.Fatalf("fresh LoadVPNFailClosed = (%v,%v), want (false,nil)", got, err)
	}
	if err := s.SaveVPNFailClosed(true); err != nil {
		t.Fatalf("SaveVPNFailClosed(true): %v", err)
	}
	got, err = s.LoadVPNFailClosed()
	if err != nil || !got {
		t.Fatalf("LoadVPNFailClosed after true = (%v,%v), want (true,nil)", got, err)
	}
	if err := s.SaveVPNFailClosed(false); err != nil {
		t.Fatalf("SaveVPNFailClosed(false): %v", err)
	}
	got, err = s.LoadVPNFailClosed()
	if err != nil || got {
		t.Fatalf("LoadVPNFailClosed after false = (%v,%v), want (false,nil)", got, err)
	}
}

func TestProxyPin_RoundTripClearAndChown(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/Users/mikhail", 501, 20)
	// Fresh install: no pin means automatic selection.
	if got, err := s.LoadProxyPin(); err != nil || got != "" {
		t.Fatalf("fresh LoadProxyPin = (%q,%v), want (\"\",nil)", got, err)
	}
	identity := "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" +
		"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
	if err := s.SaveProxyPin(identity); err != nil {
		t.Fatalf("SaveProxyPin: %v", err)
	}
	got, err := s.LoadProxyPin()
	if err != nil || got != identity {
		t.Fatalf("LoadProxyPin = (%q,%v), want %q", got, err, identity)
	}
	path := filepath.Join("/Users/mikhail", ".config", "singctl", "proxy-pin")
	if data, ok := fs.files[path]; !ok || string(data) != identity {
		t.Fatalf("pin file = (%q,%v), want identity at %s", data, ok, path)
	}
	var fileChowned bool
	for _, c := range fs.chowns {
		if c.uid != 501 || c.gid != 20 {
			t.Errorf("chown to %d:%d, want 501:20", c.uid, c.gid)
		}
		if c.name == path {
			fileChowned = true
		}
	}
	if !fileChowned {
		t.Error("pin file was not chowned back to the real user")
	}
	// Explicit auto clears the pin by removing the file.
	if err := s.SaveProxyPin(""); err != nil {
		t.Fatalf("clear SaveProxyPin: %v", err)
	}
	if got, err := s.LoadProxyPin(); err != nil || got != "" {
		t.Fatalf("after clear LoadProxyPin = (%q,%v), want (\"\",nil)", got, err)
	}
	if _, ok := fs.files[path]; ok {
		t.Error("clear left the pin file behind")
	}
	// Clearing again is a no-op, not an error.
	if err := s.SaveProxyPin(""); err != nil {
		t.Fatalf("repeated clear: %v", err)
	}
}

func TestProxyPin_RejectsNonOpaqueOrCredentialLikeValues(t *testing.T) {
	fs := newFakeFS()
	s := NewStore(fs, "/home/u", 1000, 1000)
	bad := []string{
		"vless://4ce58870-27d3-489b-87a0-3109db4fb919@host:443#name",
		"4ce58870-27d3-489b-87a0-3109db4fb919",
		"password",
		"UPPERCASEHEX0123456789ABCDEF",
		"0123456789abcde",
		strings.Repeat("a", 64), // old coarse format is never accepted
	}
	for _, value := range bad {
		if err := s.SaveProxyPin(value); err == nil {
			t.Errorf("SaveProxyPin(%q) succeeded, want rejection", value)
		}
		if err := s.SaveProxyPin(value); err != nil && strings.Contains(err.Error(), value) {
			t.Errorf("error for invalid pin echoed the rejected value: %v", err)
		}
	}
	path := filepath.Join("/home/u", ".config", "singctl", "proxy-pin")
	if err := fs.WriteFile(path, []byte("trojan://secret@host:443"), 0o600); err != nil {
		t.Fatal(err)
	}
	if got, err := s.LoadProxyPin(); err == nil {
		t.Fatalf("LoadProxyPin accepted malformed file as %q, want error", got)
	} else if strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), "trojan") {
		t.Fatalf("LoadProxyPin error echoed credential-like file content: %v", err)
	}
}

type atomicFakeFS struct {
	*fakeFS
	atomicCalls int
	atomicName  string
}

func (f *atomicFakeFS) WriteFileAtomic(name string, data []byte, perm os.FileMode, uid, gid int) error {
	f.atomicCalls++
	f.atomicName = name
	f.files[name] = append([]byte(nil), data...)
	return nil
}

func TestProxyPin_UsesAtomicFSWhenAvailable(t *testing.T) {
	fs := &atomicFakeFS{fakeFS: newFakeFS()}
	s := NewStore(fs, "/home/u", 1000, 1000)
	identity := strings.Repeat("0123456789abcdef", 8)
	if err := s.SaveProxyPin(identity); err != nil {
		t.Fatalf("SaveProxyPin: %v", err)
	}
	if fs.atomicCalls != 1 {
		t.Fatalf("atomic write calls = %d, want 1", fs.atomicCalls)
	}
	if got := string(fs.files[fs.atomicName]); got != identity {
		t.Fatalf("atomic marker content = %q, want identity", got)
	}
	if len(fs.chowns) != 0 {
		t.Fatalf("path-based chown called alongside atomic descriptor chown: %+v", fs.chowns)
	}
}

func TestOSFS_ProxyPinWriteAtomicNoSymlinkFollowAndCleanup(t *testing.T) {
	home := t.TempDir()
	dir := filepath.Join(home, ".config", "singctl")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	victim := filepath.Join(home, "victim.txt")
	if err := os.WriteFile(victim, []byte("victim-untouched"), 0o600); err != nil {
		t.Fatal(err)
	}
	marker := filepath.Join(dir, "proxy-pin")
	if err := os.Symlink(victim, marker); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}
	s := NewStore(OSFS{}, home, os.Getuid(), os.Getgid())
	identity := strings.Repeat("0123456789abcdef", 8)
	if err := s.SaveProxyPin(identity); err != nil {
		t.Fatalf("SaveProxyPin over symlink: %v", err)
	}
	if data, err := os.ReadFile(victim); err != nil || string(data) != "victim-untouched" {
		t.Fatalf("symlink target modified: data=%q err=%v", data, err)
	}
	fi, err := os.Lstat(marker)
	if err != nil {
		t.Fatal(err)
	}
	if fi.Mode()&os.ModeSymlink != 0 {
		t.Fatal("proxy-pin is still a symlink after atomic rename")
	}
	if fi.Mode().Perm() != 0o600 {
		t.Fatalf("proxy-pin mode = %o, want 600", fi.Mode().Perm())
	}
	if data, err := os.ReadFile(marker); err != nil || string(data) != identity {
		t.Fatalf("proxy-pin content = %q err=%v, want identity", data, err)
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if entry.Name() != "proxy-pin" {
			t.Fatalf("unexpected leftover temp/extra file after successful write: %q", entry.Name())
		}
	}

	// Force rename failure (target is a directory) and verify temp cleanup.
	if err := os.Remove(marker); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(marker, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := s.SaveProxyPin(identity); err == nil {
		t.Fatal("SaveProxyPin succeeded replacing a directory, want atomic rename error")
	}
	entries, err = os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if strings.HasPrefix(entry.Name(), ".proxy-pin-") {
			t.Fatalf("temp file leaked after failed atomic rename: %q", entry.Name())
		}
	}
	if fi, err := os.Lstat(marker); err != nil || !fi.IsDir() {
		t.Fatalf("existing failed target changed: fi=%v err=%v", fi, err)
	}
}
