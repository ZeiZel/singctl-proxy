package updater

import (
	"context"
	"errors"
	"io"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func waitFor(t *testing.T, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("condition not met before timeout")
}

// confirmOffer drives a manager through a successful install hand-off using a
// fake installer and a no-op verifier, so tests can inspect the persisted
// confirmation and the post-restart behaviour without any real package.
func confirmOffer(t *testing.T, m *Manager) Status {
	t.Helper()
	st, err := m.Check(context.Background(), false)
	if err != nil {
		t.Fatalf("check: %v", err)
	}
	if !st.Available || st.Token == "" {
		t.Fatalf("no available update to confirm: %+v", st)
	}
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: st.LatestVersion, Token: st.Token}); err != nil {
		t.Fatalf("start install: %v", err)
	}
	return st
}

// TestConfirmedNotesPersistAcrossRestart verifies that the confirmed release
// version and its sanitized notes survive a restart and are still exposed by
// Status() even though the cached Offer is dropped once the running build
// reaches the confirmed version. This is the daemon half of the GUI "What's
// new" note, which Swift consumes as update_confirmed_version + confirmed_*.
func TestConfirmedNotesPersistAcrossRestart(t *testing.T) {
	pkg := []byte("signed-package-for-notes")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)

	confirmed := confirmOffer(t, m)
	inst.wait(t)
	final := m.Status()
	if final.UpdateConfirmedVersion != "1.17.5" {
		t.Fatalf("confirmed version not reported mid-install: %+v", final)
	}
	if final.ConfirmedNotes == "" || final.ConfirmedName == "" {
		t.Fatalf("confirmed notes not reported mid-install: %+v", final)
	}

	// Restart as the new version against the same config/staging. The offer is
	// for the now-current release and must be dropped, but the confirmation and
	// its notes stay so the GUI can persist the "What's new" note.
	opts2 := testOptions(t, "1.17.5", srv)
	opts2.ConfigDir = opts.ConfigDir
	opts2.StagingDir = opts.StagingDir
	m2 := NewManager(opts2)
	st2 := m2.Status()
	if st2.UpgradePending || st2.Available {
		t.Fatalf("post-restart status should settle the offer: %+v", st2)
	}
	if st2.UpdateConfirmedVersion != confirmed.LatestVersion {
		t.Fatalf("confirmed version lost across restart: got %q want %q", st2.UpdateConfirmedVersion, confirmed.LatestVersion)
	}
	if strings.TrimSpace(st2.ConfirmedNotes) == "" || st2.ConfirmedName == "" || st2.ConfirmedURL == "" {
		t.Fatalf("confirmed notes lost across restart: %+v", st2)
	}
}

// TestPreUpgradeModeRestoredOnce verifies the mode that was active when an
// install was confirmed is restored exactly once after the upgraded daemon
// starts, through the injected executor path, and the one-shot marker is
// cleared. It also verifies the recorded mode is never acted on before the
// upgrade actually lands.
func TestPreUpgradeModeRestoredOnce(t *testing.T) {
	pkg := []byte("signed-package-for-mode")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	// The daemon was running VPN when the update was confirmed.
	opts.ActiveMode = func() string { return "vpn" }
	m := NewManager(opts)
	confirmOffer(t, m)
	inst.wait(t)

	// Before the upgrade lands (still running the old version), restore must not
	// act: the hand-off is pending, not complete.
	optsOld := testOptions(t, "1.17.4", srv)
	optsOld.ConfigDir = opts.ConfigDir
	optsOld.StagingDir = opts.StagingDir
	mOld := NewManager(optsOld)
	var called atomic.Int32
	mOld.RestorePreUpgradeMode(context.Background(), func(context.Context, string) error {
		called.Add(1)
		return nil
	})
	if called.Load() != 0 {
		t.Fatal("restored a mode before the upgrade landed")
	}

	// Now restart as 1.17.5 with autostart off. The restore path must be invoked
	// once with "vpn" and then be a no-op on any later call.
	opts2 := testOptions(t, "1.17.5", srv)
	opts2.ConfigDir = opts.ConfigDir
	opts2.StagingDir = opts.StagingDir
	m2 := NewManager(opts2)
	var gotMode string
	var calls atomic.Int32
	restore := func(ctx context.Context, mode string) error {
		calls.Add(1)
		gotMode = mode
		return nil
	}
	m2.RestorePreUpgradeMode(context.Background(), restore)
	if calls.Load() != 1 || gotMode != "vpn" {
		t.Fatalf("restore calls=%d mode=%q, want 1 and vpn", calls.Load(), gotMode)
	}
	if got := m2.Status().RestoredMode; got != "vpn" {
		t.Fatalf("status RestoredMode=%q, want vpn", got)
	}
	// Second call (e.g. another restart) must not restore again.
	m2.RestorePreUpgradeMode(context.Background(), restore)
	if calls.Load() != 1 {
		t.Fatalf("marker was replayed: %d calls", calls.Load())
	}
}

// TestPreUpgradeModeRestoreFailureIsReported verifies a failing restore leaves
// the daemon in off (RestoredMode empty) but records a human note, and still
// clears the one-shot marker.
func TestPreUpgradeModeRestoreFailureIsReported(t *testing.T) {
	pkg := []byte("signed-package-for-mode-fail")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	opts.ActiveMode = func() string { return "proxy" }
	m := NewManager(opts)
	confirmOffer(t, m)
	inst.wait(t)

	opts2 := testOptions(t, "1.17.5", srv)
	opts2.ConfigDir = opts.ConfigDir
	opts2.StagingDir = opts.StagingDir
	m2 := NewManager(opts2)
	m2.RestorePreUpgradeMode(context.Background(), func(context.Context, string) error {
		return errors.New("no physical interface")
	})
	st := m2.Status()
	if st.RestoredMode != "" {
		t.Fatalf("failed restore must not report a restored mode: %+v", st)
	}
	if !strings.Contains(st.RestoredNote, "PROXY") {
		t.Fatalf("failed restore note missing: %q", st.RestoredNote)
	}
	// The marker is consumed even on failure: a later call is a no-op.
	var calls atomic.Int32
	m2.RestorePreUpgradeMode(context.Background(), func(context.Context, string) error {
		calls.Add(1)
		return nil
	})
	if calls.Load() != 0 {
		t.Fatal("marker was replayed after a failed restore")
	}
}

// TestAutoTickDoesNotRetryConfirmedRelease verifies that once a release has
// been handed to the installer, the unattended loop never re-hands it off — so
// a failing or slow installer cannot become an automatic retry loop.
func TestAutoTickDoesNotRetryConfirmedRelease(t *testing.T) {
	pkg := []byte("signed-package-for-autotick")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	var installs atomic.Int32
	opts.Install = func(pkgPath, logPath string) error {
		installs.Add(1)
		return nil
	}
	auto := DefaultAutoSettings()
	auto.Enabled = true
	m := NewManager(opts)
	// Seed auto settings + an offer through a normal check, then enable auto.
	if _, err := m.Check(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	m.mu.Lock()
	m.state.Auto = auto
	offer := m.state.Offer
	m.mu.Unlock()
	if offer == nil {
		t.Fatal("no offer to install")
	}
	// First auto tick installs once (the download runs in a goroutine, so wait).
	m.AutoTick(context.Background())
	waitFor(t, func() bool { return installs.Load() == 1 })
	// Simulate the detached installer dying without replacing the daemon and the
	// watchdog clearing the in-flight flag: ticks must still not re-hand off the
	// already-confirmed release (ConfirmedVersion guard).
	m.mu.Lock()
	m.inst = installRuntime{}
	m.mu.Unlock()
	for i := 0; i < 3; i++ {
		m.AutoTick(context.Background())
	}
	waitFor(t, func() bool { return installs.Load() >= 1 })
	if got := installs.Load(); got != 1 {
		t.Fatalf("auto ticks re-handed off a confirmed release: installs=%d", got)
	}
}

// TestAutoTickSkipsFailedRelease verifies that a release whose install failed is
// not retried automatically; only a user confirmation may retry it.
func TestAutoTickSkipsFailedRelease(t *testing.T) {
	pkg := []byte("signed-package-for-failed-autotick")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	var installs atomic.Int32
	opts.Install = func(pkgPath, logPath string) error {
		installs.Add(1)
		return nil
	}
	auto := DefaultAutoSettings()
	auto.Enabled = true
	m := NewManager(opts)
	if _, err := m.Check(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	m.mu.Lock()
	m.state.Auto = auto
	m.state.UpgradeFailed = true
	m.state.UpgradeFailedVersion = "1.17.5"
	m.mu.Unlock()
	m.AutoTick(context.Background())
	if got := installs.Load(); got != 0 {
		t.Fatalf("auto tick retried a failed release: installs=%d", got)
	}
	// Also let any (incorrectly spawned) async install surface briefly.
	time.Sleep(100 * time.Millisecond)
	if got := installs.Load(); got != 0 {
		t.Fatalf("auto tick retried a failed release asynchronously: installs=%d", got)
	}
}

// gatedBody streams the whole package but blocks after the first byte until
// released, so a test can flip the auto-install policy while the download is
// genuinely in flight and then let it finish with a correct checksum.
type gatedBody struct {
	r        io.Reader
	started  chan struct{}
	release  chan struct{}
	startOne sync.Once
}

func (g *gatedBody) Read(p []byte) (int, error) {
	if len(p) > 1 {
		p = p[:1]
	}
	n, err := g.r.Read(p)
	if n > 0 {
		g.startOne.Do(func() { close(g.started) })
		<-g.release
	}
	return n, err
}

func (g *gatedBody) Close() error { return nil }

// TestAutoTickPolicyChangedMidDownloadAbortsHandoff proves the auto policy is
// rechecked under the lock right before the installer hand-off: if auto-install
// is disabled while the download is still running, the confirmed install is
// abandoned (nothing is installed, no confirmation recorded) instead of the
// in-flight download overriding the user's new choice.
func TestAutoTickPolicyChangedMidDownloadAbortsHandoff(t *testing.T) {
	pkg := []byte("signed-package-for-mid-download-policy-change")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)

	started := make(chan struct{})
	release := make(chan struct{})
	base := srv.transport()
	opts.HTTPClient = &http.Client{Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
		resp, err := base(req)
		if err != nil || resp == nil {
			return resp, err
		}
		if req.URL.Hostname() == "github.com" && strings.HasSuffix(req.URL.Path, ".pkg") && resp.StatusCode == 200 && resp.Body != nil {
			resp.Body = &gatedBody{r: resp.Body, started: started, release: release}
		}
		return resp, nil
	})}
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	var installs atomic.Int32
	opts.Install = func(pkgPath, logPath string) error {
		installs.Add(1)
		return nil
	}
	auto := DefaultAutoSettings()
	auto.Enabled = true
	m := NewManager(opts)
	if _, err := m.Check(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	m.mu.Lock()
	m.state.Auto = auto
	offer := m.state.Offer
	m.mu.Unlock()
	if offer == nil {
		t.Fatal("no offer to install")
	}

	// Start the unattended install; it blocks inside the gated download.
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: offer.Version, Token: offer.Token, Auto: true}); err != nil {
		t.Fatalf("start install: %v", err)
	}
	select {
	case <-started:
	case <-time.After(5 * time.Second):
		t.Fatal("download never started")
	}
	// The user disables auto-install while the download is still in flight.
	m.mu.Lock()
	m.state.Auto.Enabled = false
	m.mu.Unlock()

	close(release) // let the download complete with a valid checksum
	waitFor(t, func() bool {
		m.mu.Lock()
		defer m.mu.Unlock()
		return !m.inst.installing
	})
	if got := installs.Load(); got != 0 {
		t.Fatalf("installer was handed off after the policy was disabled mid-download: installs=%d", got)
	}
	m.mu.Lock()
	confirmed := m.state.ConfirmedVersion
	m.mu.Unlock()
	if confirmed != "" {
		t.Fatalf("confirmation was persisted despite the aborted hand-off: %q", confirmed)
	}
}
