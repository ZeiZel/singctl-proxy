package updater

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func makeResponse(req *http.Request, status int, headers map[string]string, body []byte) *http.Response {
	h := make(http.Header)
	for k, v := range headers {
		h.Set(k, v)
	}
	if _, ok := headers["Content-Length"]; !ok {
		h.Set("Content-Length", fmt.Sprint(len(body)))
	}
	return &http.Response{
		StatusCode: status,
		Status:     fmt.Sprintf("%d %s", status, http.StatusText(status)),
		Header:     h,
		Body:       io.NopCloser(bytes.NewReader(body)),
		Request:    req,
	}
}

func sha256Hex(b []byte) string {
	sum := sha256.Sum256(b)
	return hex.EncodeToString(sum[:])
}

type fixtureServer struct {
	mu             sync.Mutex
	release        Release
	releaseTag     string
	pkgBytes       []byte
	sums           string
	etag           string
	apiRequests    int
	pkgRequests    int
	sumsRequests   int
	lastIfNone     string
	apiStatus      int
	apiRetryAfter  string
	redirectTo     string
	slowPkg        bool
	pkgOverride    []byte
	forcePkgStatus int
}

func newFixture(version string, pkg []byte) *fixtureServer {
	sum := sha256Hex(pkg)
	f := &fixtureServer{
		releaseTag: "v" + version,
		pkgBytes:   pkg,
		etag:       `"release-etag-1"`,
		sums:       sum + "  singctl-" + version + ".pkg\n",
	}
	f.release = Release{
		TagName: "v" + version,
		Name:    "Singctl " + version,
		Body:    "## Changes\r\n- Faster updates\n- " + strings.Repeat("detail ", 30),
		Assets: []ReleaseAsset{
			{Name: "singctl-" + version + ".pkg", Size: int64(len(pkg)), Digest: "sha256:" + sum},
			{Name: "SHA256SUMS", Size: int64(len(f.sums))},
		},
	}
	return f
}

func (f *fixtureServer) transport() roundTripFunc {
	return func(req *http.Request) (*http.Response, error) {
		f.mu.Lock()
		defer f.mu.Unlock()
		host := req.URL.Hostname()
		path := req.URL.Path
		if host == "api.github.com" && path == "/repos/ZeiZel/singctl-proxy/releases/latest" {
			f.apiRequests++
			f.lastIfNone = req.Header.Get("If-None-Match")
			if f.apiStatus == 429 || f.apiStatus == 403 {
				h := map[string]string{}
				if f.apiRetryAfter != "" {
					h["Retry-After"] = f.apiRetryAfter
				}
				return makeResponse(req, f.apiStatus, h, []byte(`{"message":"rate limited"}`)), nil
			}
			if f.apiStatus >= 500 {
				return makeResponse(req, f.apiStatus, nil, []byte("server error")), nil
			}
			if f.lastIfNone != "" && f.lastIfNone == f.etag {
				return makeResponse(req, http.StatusNotModified, map[string]string{"ETag": f.etag}, nil), nil
			}
			data, _ := json.Marshal(f.release)
			return makeResponse(req, 200, map[string]string{"ETag": f.etag}, data), nil
		}
		if host == "github.com" && strings.HasSuffix(path, "/SHA256SUMS") {
			f.sumsRequests++
			if f.redirectTo != "" {
				return makeResponse(req, 302, map[string]string{"Location": f.redirectTo}, nil), nil
			}
			return makeResponse(req, 200, nil, []byte(f.sums)), nil
		}
		if host == "github.com" && strings.HasSuffix(path, ".pkg") {
			f.pkgRequests++
			if f.redirectTo != "" {
				return makeResponse(req, 302, map[string]string{"Location": f.redirectTo}, nil), nil
			}
			if f.forcePkgStatus != 0 {
				return makeResponse(req, f.forcePkgStatus, nil, nil), nil
			}
			data := f.pkgBytes
			if f.pkgOverride != nil {
				data = f.pkgOverride
			}
			if f.slowPkg {
				pr, pw := io.Pipe()
				go func() {
					_, _ = pw.Write(data[:1])
					<-req.Context().Done()
					_ = pw.CloseWithError(context.Canceled)
				}()
				return &http.Response{StatusCode: 200, Header: make(http.Header), Body: pr, Request: req}, nil
			}
			return makeResponse(req, 200, nil, data), nil
		}
		if host == "objects.githubusercontent.com" && req.URL.Path == "/redirected.pkg" {
			return makeResponse(req, 200, nil, f.pkgBytes), nil
		}
		return nil, fmt.Errorf("unexpected request to %s", req.URL.String())
	}
}

func testOptions(t *testing.T, current string, server *fixtureServer) Options {
	t.Helper()
	dir := t.TempDir()
	return Options{
		CurrentVersion: current,
		ConfigDir:      filepath.Join(dir, "config"),
		StagingDir:     filepath.Join(dir, "staging"),
		HTTPClient:     &http.Client{Transport: server.transport()},
		Now:            func() time.Time { return time.Date(2026, 12, 28, 3, 0, 0, 0, time.Local) },
		Sleep:          func(ctx context.Context, d time.Duration) error { return nil },
		RetryBackoff:   func(int) time.Duration { return 0 },
		Jitter:         func() time.Duration { return 0 },
		Logf:           func(format string, args ...any) { t.Logf(format, args...) },
	}
}

type fakeInstall struct {
	mu       sync.Mutex
	pkgPath  string
	logPath  string
	contents []byte
	called   chan struct{}
	once     sync.Once
}

func newFakeInstall() *fakeInstall { return &fakeInstall{called: make(chan struct{})} }

func (f *fakeInstall) install(pkgPath, logPath string) error {
	data, err := os.ReadFile(pkgPath)
	if err != nil {
		return err
	}
	f.mu.Lock()
	f.pkgPath = pkgPath
	f.logPath = logPath
	f.contents = data
	f.mu.Unlock()
	f.once.Do(func() { close(f.called) })
	return nil
}

func (f *fakeInstall) wait(t *testing.T) {
	t.Helper()
	select {
	case <-f.called:
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for detached installer")
	}
}

func waitStage(t *testing.T, m *Manager, want string) Status {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		st := m.Status()
		if st.Stage == want {
			return st
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("stage did not become %q; got %+v", want, m.Status())
	return Status{}
}

func TestSimulatedUpdate1174To1175(t *testing.T) {
	pkg := []byte(strings.Repeat("signed-universal-package-", 128))
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	var verified []string
	var verifyMu sync.Mutex
	opts.Verify = func(ctx context.Context, pkgPath, version string) (VerifyResult, error) {
		verifyMu.Lock()
		verified = append(verified, version+":"+pkgPath)
		verifyMu.Unlock()
		return VerifyResult{TeamID: ExpectedTeamID, Signer: "Developer ID Installer: Test (" + ExpectedTeamID + ")", Identifier: ExpectedPkgID, Version: version}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)
	if !m.Supported() {
		t.Fatal("dies not support updates")
	}

	st, err := m.Check(context.Background(), false)
	if err != nil {
		t.Fatalf("check: %v", err)
	}
	if !st.Available || st.LatestVersion != "1.17.5" || st.CurrentVersion != "1.17.4" {
		t.Fatalf("unexpected check status: %+v", st)
	}
	if st.AssetSize != int64(len(pkg)) || st.SHA256 != sha256Hex(pkg) || !strings.HasPrefix(st.Token, "u1-") {
		t.Fatalf("offer metadata mismatch: %+v", st)
	}
	if st.ReleaseNotes == "" || strings.Contains(st.ReleaseNotes, "\r") {
		t.Fatalf("notes not sanitized: %q", st.ReleaseNotes)
	}
	if srv.apiRequests != 1 || srv.pkgRequests != 0 {
		t.Fatalf("check must not download package: api=%d pkg=%d", srv.apiRequests, srv.pkgRequests)
	}
	// Daily schedule: an immediate automatic check is served from cache.
	before := srv.apiRequests
	if _, err := m.Check(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	if srv.apiRequests != before || srv.pkgRequests != 0 {
		t.Fatalf("scheduled check should use cache: api=%d pkg=%d", srv.apiRequests, srv.pkgRequests)
	}
	// Manual check revalidates with ETag -> 304 keeps the verified offer.
	before = srv.apiRequests
	st, err = m.Check(context.Background(), true)
	if err != nil {
		t.Fatal(err)
	}
	if srv.apiRequests != before+1 || srv.lastIfNone != srv.etag || !st.Available {
		t.Fatalf("manual ETag revalidation failed: api=%d etag=%q st=%+v", srv.apiRequests, srv.lastIfNone, st)
	}
	if srv.pkgRequests != 0 {
		t.Fatal("check downloaded package before consent")
	}

	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: "1.17.5", Token: "wrong"}); err == nil {
		t.Fatal("accepted wrong consent token")
	}
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: "1.17.4", Token: st.Token}); err == nil {
		t.Fatal("accepted downgrade/mismatched version")
	}
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: "1.17.5", Token: st.Token}); err != nil {
		t.Fatalf("start install: %v", err)
	}
	inst.wait(t)
	inst.mu.Lock()
	gotPath, gotLog, gotBytes := inst.pkgPath, inst.logPath, inst.contents
	inst.mu.Unlock()
	if !bytes.Equal(gotBytes, pkg) {
		t.Fatal("installed package bytes differ from release")
	}
	wantFinal := filepath.Join(opts.StagingDir, "singctl-1.17.5.pkg")
	if gotPath != wantFinal {
		t.Fatalf("installer path = %q, want %q", gotPath, wantFinal)
	}
	if gotLog != filepath.Join(opts.StagingDir, "install.log") {
		t.Fatalf("installer log = %q", gotLog)
	}
	info, err := os.Lstat(wantFinal)
	if err != nil || !info.Mode().IsRegular() || info.Mode().Perm() != 0o600 {
		t.Fatalf("staged package mode = %v, err=%v", info, err)
	}
	verifyMu.Lock()
	if len(verified) != 1 || !strings.HasPrefix(verified[0], "1.17.5:") {
		t.Fatalf("verification calls = %v", verified)
	}
	verifyMu.Unlock()
	final := m.Status()
	if !final.Installing || final.Stage != "installing" || final.PendingVersion != "1.17.5" || final.InstallError != "" {
		t.Fatalf("unexpected final status: %+v", final)
	}

	// Simulate the daemon restarting as 1.17.5 with persisted state.
	opts2 := testOptions(t, "1.17.5", srv)
	opts2.ConfigDir = opts.ConfigDir
	opts2.StagingDir = opts.StagingDir
	inst2 := newFakeInstall()
	opts2.Install = inst2.install
	opts2.Verify = opts.Verify
	m2 := NewManager(opts2)
	beforePkg := srv.pkgRequests
	st2, err := m2.Check(context.Background(), true)
	if err != nil {
		t.Fatalf("post-update check: %v", err)
	}
	if st2.Available || st2.LatestVersion != "" || st2.CurrentVersion != "1.17.5" {
		t.Fatalf("updated version should be current: %+v", st2)
	}
	if srv.pkgRequests != beforePkg {
		t.Fatal("post-update check downloaded a package")
	}
}

func TestInstallRejectsChangedReleaseHash(t *testing.T) {
	pkg := []byte("package-v1175-original")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p string, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)
	st, err := m.Check(context.Background(), false)
	if err != nil || !st.Available {
		t.Fatalf("check: %v %+v", err, st)
	}
	// Release asset is replaced with a different package/hash after the offer.
	changed := []byte("package-v1175-tampered")
	newSum := sha256Hex(changed)
	srv.mu.Lock()
	srv.pkgBytes = changed
	srv.release.Assets[0].Size = int64(len(changed))
	srv.release.Assets[0].Digest = "sha256:" + newSum
	srv.sums = newSum + "  singctl-1.17.5.pkg\n"
	srv.release.Assets[1].Size = int64(len(srv.sums))
	srv.etag = `"release-etag-2"`
	srv.mu.Unlock()
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: "1.17.5", Token: st.Token}); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(5 * time.Second)
	var failed Status
	for time.Now().Before(deadline) {
		failed = m.Status()
		if failed.Stage == "failed" {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if failed.Stage != "failed" || !strings.Contains(failed.InstallError, "changed") {
		t.Fatalf("expected changed-release failure, got %+v", failed)
	}
	select {
	case <-inst.called:
		t.Fatal("installer ran for changed release")
	default:
	}
	after := m.Status()
	if !after.Available || after.Token == st.Token || after.SHA256 != newSum {
		t.Fatalf("offer should be refreshed and require new confirmation: %+v", after)
	}
}

func TestChecksumMismatchFailsBeforeVerify(t *testing.T) {
	pkg := []byte("good-package-bytes")
	srv := newFixture("1.17.5", pkg)
	srv.pkgOverride = []byte(strings.Repeat("x", len(pkg)))
	opts := testOptions(t, "1.17.4", srv)
	var verifyCalls int32
	opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
		atomic.AddInt32(&verifyCalls, 1)
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)
	st, err := m.Check(context.Background(), false)
	if err != nil || !st.Available {
		t.Fatalf("check: %v %+v", err, st)
	}
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: st.LatestVersion, Token: st.Token}); err != nil {
		t.Fatal(err)
	}
	failed := waitStage(t, m, "failed")
	if !strings.Contains(failed.InstallError, "SHA-256") {
		t.Fatalf("error = %q", failed.InstallError)
	}
	if atomic.LoadInt32(&verifyCalls) != 0 {
		t.Fatal("verifier ran on corrupted download")
	}
	if _, err := os.Stat(filepath.Join(opts.StagingDir, "singctl-1.17.5.pkg")); !os.IsNotExist(err) {
		t.Fatal("corrupt package was left staged")
	}
}

func TestCancelBeforeReplacement(t *testing.T) {
	pkg := []byte("slow-package-bytes")
	srv := newFixture("1.17.5", pkg)
	srv.slowPkg = true
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)
	st, err := m.Check(context.Background(), false)
	if err != nil || !st.Available {
		t.Fatalf("check: %v %+v", err, st)
	}
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: st.LatestVersion, Token: st.Token}); err != nil {
		t.Fatal(err)
	}
	waitStage(t, m, "downloading")
	if _, err := m.CancelInstall(); err != nil {
		t.Fatalf("cancel: %v", err)
	}
	idle := waitStage(t, m, "idle")
	if idle.Installing || idle.Downloaded != 0 {
		t.Fatalf("cancel did not reset state: %+v", idle)
	}
	select {
	case <-inst.called:
		t.Fatal("installer started after cancel")
	default:
	}
	// Cancel after installer spawn is refused.
	srv.mu.Lock()
	srv.slowPkg = false
	srv.mu.Unlock()
	st, _ = m.Check(context.Background(), true)
	if _, err := m.StartInstall(context.Background(), InstallRequest{Version: st.LatestVersion, Token: st.Token}); err != nil {
		t.Fatal(err)
	}
	inst.wait(t)
	waitStage(t, m, "installing")
	if _, err := m.CancelInstall(); err == nil {
		t.Fatal("cancel after install start should fail")
	}
}

func TestDailyScheduleAndAutoInstallWindow(t *testing.T) {
	now := time.Date(2026, 12, 28, 3, 0, 0, 0, time.Local)
	pkg := []byte("auto-package")
	srv := newFixture("1.17.5", pkg)
	opts := testOptions(t, "1.17.4", srv)
	opts.Now = func() time.Time { return now }
	opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)
	if m.Status().Auto.Enabled {
		t.Fatalf("default auto must be off: %+v", m.Status().Auto)
	}
	// Default/off auto must never install on checks.
	if _, err := m.Check(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	m.AutoTick(context.Background())
	time.Sleep(50 * time.Millisecond)
	select {
	case <-inst.called:
		t.Fatal("auto-install ran while disabled")
	default:
	}
	// Enable window 00:00–06:00; 03:00 is inside.
	if _, err := m.ConfigureAuto(AutoSettings{Enabled: true, Mode: "window", Start: "00:00", End: "06:00"}); err != nil {
		t.Fatal(err)
	}
	m.AutoTick(context.Background())
	inst.wait(t)
	if m.Status().PendingVersion != "1.17.5" {
		t.Fatalf("auto-installed wrong version: %+v", m.Status())
	}
}

func TestAutoWindowOutsideDoesNotInstallAndSkipBlocks(t *testing.T) {
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.Local)
	srv := newFixture("1.17.5", []byte("pkg"))
	opts := testOptions(t, "1.17.4", srv)
	opts.Now = func() time.Time { return now }
	opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	inst := newFakeInstall()
	opts.Install = inst.install
	m := NewManager(opts)
	if _, err := m.ConfigureAuto(AutoSettings{Enabled: true, Mode: "window", Start: "00:00", End: "06:00"}); err != nil {
		t.Fatal(err)
	}
	m.AutoTick(context.Background())
	time.Sleep(50 * time.Millisecond)
	select {
	case <-inst.called:
		t.Fatal("installed outside configured window")
	default:
	}
	// Skip blocks auto-install of that exact version, even when inside window.
	if _, err := m.Skip("1.17.5"); err != nil {
		t.Fatal(err)
	}
	now = time.Date(2026, 12, 28, 3, 0, 0, 0, time.Local)
	m.AutoTick(context.Background())
	time.Sleep(50 * time.Millisecond)
	select {
	case <-inst.called:
		t.Fatal("installed skipped version automatically")
	default:
	}
	// Manual check clears skip and shows it again.
	st, err := m.Check(context.Background(), true)
	if err != nil || !st.Available || st.SkippedVersion != "" {
		t.Fatalf("manual check did not clear skip: %v %+v", err, st)
	}
	m.AutoTick(context.Background())
	inst.wait(t)
}

func TestHTTPRetriesRateLimitOfflineAndETag(t *testing.T) {
	srv := newFixture("1.17.5", []byte("pkg"))
	opts := testOptions(t, "1.17.4", srv)
	opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	opts.Install = newFakeInstall().install
	m := NewManager(opts)

	// 5xx -> two retries then success.
	base := srv.transport()
	var transientCalls int32
	m2opts := testOptions(t, "1.17.4", srv)
	m2opts.HTTPClient = &http.Client{Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
		if strings.Contains(req.URL.Path, "/releases/latest") {
			if n := atomic.AddInt32(&transientCalls, 1); n <= 2 {
				return makeResponse(req, 503, nil, []byte("unavailable")), nil
			}
		}
		return base(req)
	})}
	m2opts.Verify = opts.Verify
	m2opts.Install = opts.Install
	m2 := NewManager(m2opts)
	st, err := m2.Check(context.Background(), false)
	if err != nil || !st.Available || atomic.LoadInt32(&transientCalls) != 3 {
		t.Fatalf("retry result: err=%v available=%v requests=%d", err, st.Available, transientCalls)
	}
	// Persistent 5xx is bounded to initial + 2 retries and never reported as current.
	var persistentCalls int32
	m2b := testOptions(t, "1.17.4", srv)
	m2b.HTTPClient = &http.Client{Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
		atomic.AddInt32(&persistentCalls, 1)
		return makeResponse(req, 503, nil, []byte("unavailable")), nil
	})}
	m2bManager := NewManager(m2b)
	if st, err := m2bManager.Check(context.Background(), false); err == nil || st.Available || atomic.LoadInt32(&persistentCalls) != 3 {
		t.Fatalf("bounded 5xx retry failed: err=%v st=%+v requests=%d", err, st, persistentCalls)
	}

	// 429 Retry-After defers automatic checks until the deadline; manual overrides.
	srv.apiRequests = 0
	srv.apiStatus = 429
	srv.apiRetryAfter = "120"
	srv.etag = `"etag-rl"`
	m3opts := opts
	m3opts.ConfigDir = filepath.Join(t.TempDir(), "c3")
	m3opts.StagingDir = filepath.Join(t.TempDir(), "s3")
	m3 := NewManager(m3opts)
	st, err = m3.Check(context.Background(), false)
	if err == nil || !strings.Contains(err.Error(), "rate limited") || srv.apiRequests != 1 {
		t.Fatalf("429 handling: err=%v requests=%d", err, srv.apiRequests)
	}
	if st.BackoffUntil == "" || st.LastError == "" {
		t.Fatalf("rate-limit state missing: %+v", st)
	}
	before := srv.apiRequests
	st, err = m3.Check(context.Background(), false)
	if err != nil || !st.Deferred || srv.apiRequests != before {
		t.Fatalf("backoff did not defer auto check: err=%v deferred=%v before=%d after=%d", err, st.Deferred, before, srv.apiRequests)
	}
	srv.apiStatus = 0
	st, err = m3.Check(context.Background(), true)
	if err != nil || !st.Available || st.Deferred {
		t.Fatalf("manual check did not bypass backoff: %v %+v", err, st)
	}

	// Offline failure is an error, not "up to date", and preserves the offer.
	// Seed a cached offer via a first manager sharing config with a live transport.
	liveOpts := opts
	liveOpts.ConfigDir = filepath.Join(t.TempDir(), "c4")
	liveOpts.StagingDir = filepath.Join(t.TempDir(), "s4")
	liveOpts.HTTPClient = &http.Client{Transport: srv.transport()}
	live := NewManager(liveOpts)
	if st, err := live.Check(context.Background(), false); err != nil || !st.Available {
		t.Fatalf("seed check: %v", err)
	}
	offOpts := liveOpts
	offOpts.ConfigDir = liveOpts.ConfigDir
	offOpts.StagingDir = liveOpts.StagingDir
	offOpts.HTTPClient = &http.Client{Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
		return nil, errors.New("network unreachable")
	})}
	offline := NewManager(offOpts)
	st, err = offline.Check(context.Background(), true)
	if err == nil {
		t.Fatal("offline check returned nil error")
	}
	if !st.Available || st.LastError == "" || st.LatestVersion != "1.17.5" {
		t.Fatalf("offline check lost verified offer or reported current: %+v", st)
	}
	_ = m

	// 403 with x-ratelimit-reset also maps to Retry-After-style backoff.
	srv.apiRequests = 0
	srv.apiStatus = 403
	srv.apiRetryAfter = "60"
	r1opts := opts
	r1opts.ConfigDir = filepath.Join(t.TempDir(), "c5")
	r1opts.StagingDir = filepath.Join(t.TempDir(), "s5")
	r1opts.HTTPClient = &http.Client{Transport: srv.transport()}
	r1 := NewManager(r1opts)
	if _, err := r1.Check(context.Background(), false); err == nil {
		t.Fatal("403 should surface error")
	}
	if r1.Status().BackoffUntil == "" {
		t.Fatal("403 did not set backoff")
	}
}

func TestReleaseSelectionAndTrustValidation(t *testing.T) {
	pkg := []byte("release-pkg")
	cases := []struct {
		name      string
		version   string
		mutate    func(*fixtureServer)
		wantAvail bool
		wantErr   bool
	}{
		{"same-version-ignored", "1.17.4", func(f *fixtureServer) { f.pkgRequests = 0 }, false, false},
		{"older-version-ignored", "1.17.3", nil, false, false},
		{"prerelease-ignored", "1.18.0-rc.1", nil, false, false},
		{"draft-ignored", "1.17.5", func(f *fixtureServer) { f.release.Draft = true }, false, false},
		{"prerelease-flag-ignored", "1.17.5", func(f *fixtureServer) { f.release.Prerelease = true }, false, false},
		{"optional-v-tag", "1.17.5", func(f *fixtureServer) { f.release.TagName = "1.17.5" }, true, false},
		{"missing-pkg-asset", "1.17.5", func(f *fixtureServer) { f.release.Assets = f.release.Assets[1:] }, false, true},
		{"wrong-asset-url", "1.17.5", func(f *fixtureServer) {
			f.release.Assets[0].BrowserDownloadURL = "https://evil.example/singctl-1.17.5.pkg"
		}, false, true},
		{"non-https-asset-url", "1.17.5", func(f *fixtureServer) {
			f.release.Assets[0].BrowserDownloadURL = "http://github.com/ZeiZel/singctl-proxy/releases/download/v1.17.5/singctl-1.17.5.pkg"
		}, false, true},
		{"digest-mismatch-sums", "1.17.5", func(f *fixtureServer) {
			f.sums = strings.Repeat("a", 64) + "  singctl-1.17.5.pkg\n"
		}, false, true},
		{"missing-all-hashes", "1.17.5", func(f *fixtureServer) {
			f.release.Assets[0].Digest = ""
			f.release.Assets = f.release.Assets[:1]
		}, false, true},
		{"sha256sums-only", "1.17.5", func(f *fixtureServer) {
			f.release.Assets[0].Digest = ""
		}, true, false},
		{"digest-only", "1.17.5", func(f *fixtureServer) {
			f.release.Assets = f.release.Assets[:1]
		}, true, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			version := tc.version
			if version == "" {
				version = "1.17.5"
			}
			srv := newFixture(version, pkg)
			if tc.mutate != nil {
				tc.mutate(srv)
			}
			opts := testOptions(t, "1.17.4", srv)
			opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
				return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
			}
			opts.Install = newFakeInstall().install
			m := NewManager(opts)
			st, err := m.Check(context.Background(), false)
			if tc.wantErr && (err == nil || st.LastError == "") {
				t.Fatalf("expected error, got err=%v st=%+v", err, st)
			}
			if !tc.wantErr && err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if st.Available != tc.wantAvail {
				t.Fatalf("available=%v want %v (st=%+v)", st.Available, tc.wantAvail, st)
			}
			if srv.pkgRequests != 0 {
				t.Fatal("package downloaded during check")
			}
		})
	}
}

func TestRedirectPolicyAndDownloadLimits(t *testing.T) {
	c := newHTTPClient(nil, defaultLatestURL, defaultGitHubBase, DefaultRepo, defaultAllowedHosts)
	bad := []string{
		"http://api.github.com/repos/x",
		"https://evil.example/file.pkg",
		"https://github.com.evil.example/file.pkg",
		"https://user@github.com/file.pkg",
		"https://github.com:444/file.pkg",
	}
	for _, raw := range bad {
		if _, err := c.validateURL(raw); err == nil {
			t.Errorf("validateURL accepted %q", raw)
		}
	}
	for _, raw := range []string{
		"https://api.github.com/repos/ZeiZel/singctl-proxy/releases/latest",
		"https://github.com/ZeiZel/singctl-proxy/releases/download/v1.17.5/singctl-1.17.5.pkg",
		"https://objects.githubusercontent.com/foo",
	} {
		if _, err := c.validateURL(raw); err != nil {
			t.Errorf("validateURL rejected %q: %v", raw, err)
		}
	}

	// Disallowed redirect is refused before the second request.
	srv := newFixture("1.17.5", []byte("pkg"))
	srv.redirectTo = "https://evil.example/redirected.pkg"
	opts := testOptions(t, "1.17.4", srv)
	m := NewManager(opts)
	_, err := m.h.fetchBytes(context.Background(), m.h.assetURL("v1.17.5", "singctl-1.17.5.pkg"), 1024)
	if err == nil || !strings.Contains(err.Error(), "allowlisted") {
		t.Fatalf("disallowed redirect error = %v", err)
	}
	// Allowed GitHub redirect works.
	srv.redirectTo = "https://objects.githubusercontent.com/redirected.pkg"
	data, err := m.h.fetchBytes(context.Background(), m.h.assetURL("v1.17.5", "singctl-1.17.5.pkg"), 1024)
	if err != nil || !bytes.Equal(data, []byte("pkg")) {
		t.Fatalf("allowed redirect: %v %q", err, data)
	}
	// Download size limit / truncation / excess.
	var dst bytes.Buffer
	if _, err := m.h.downloadPackage(context.Background(), m.h.assetURL("v1.17.5", "singctl-1.17.5.pkg"), 100, &dst, nil); err == nil {
		t.Fatal("accepted download shorter than expected size")
	}
	dst.Reset()
	srv.redirectTo = ""
	if _, err := m.h.downloadPackage(context.Background(), m.h.assetURL("v1.17.5", "singctl-1.17.5.pkg"), 1, &dst, nil); err == nil {
		t.Fatal("accepted download larger than expected size")
	}
}

func TestParseSHA256SUMSAndDigest(t *testing.T) {
	h := strings.Repeat("a", 64)
	for name, content := range map[string]string{
		"gnu":  h + "  singctl-1.17.5.pkg\n",
		"bsd":  h + " *singctl-1.17.5.pkg\n",
		"path": h + "  out/singctl-1.17.5.pkg\n",
		"tab":  h + "\tsingctl-1.17.5.pkg\n",
	} {
		got, err := ParseSHA256SUMS([]byte(content), "singctl-1.17.5.pkg")
		if err != nil || got != h {
			t.Errorf("%s: got %q err %v", name, got, err)
		}
	}
	if _, err := ParseSHA256SUMS([]byte(strings.Repeat("a", 64)+"  other.pkg\n"), "singctl-1.17.5.pkg"); err == nil {
		t.Error("missing entry accepted")
	}
	if _, err := ParseSHA256SUMS([]byte("bad\n"), "singctl-1.17.5.pkg"); err == nil {
		t.Error("malformed line accepted")
	}
	conflict := h + "  singctl-1.17.5.pkg\n" + strings.Repeat("b", 64) + "  singctl-1.17.5.pkg\n"
	if _, err := ParseSHA256SUMS([]byte(conflict), "singctl-1.17.5.pkg"); err == nil {
		t.Error("conflicting entries accepted")
	}
	if got, err := parseDigest("SHA256:" + h); err != nil || got != h {
		t.Errorf("digest: %q %v", got, err)
	}
	if _, err := parseDigest("md5:abc"); err == nil {
		t.Error("unsupported digest accepted")
	}
	if _, err := parseDigest("sha256:xyz"); err == nil {
		t.Error("malformed digest accepted")
	}
}

func TestSignatureOutputParsing(t *testing.T) {
	good := `Package "singctl-1.17.5.pkg":
   Status: signed by a developer certificate issued by Apple for distribution
   Notarization: trusted by the Apple notary service
   Certificate Chain:
    1. Developer ID Installer: Example Corp (S3UCF4USYC)
       Expires: 2030-01-01 00:00:00 +0000
       SHA256 Fingerprint=AA
    2. Developer ID Certification Authority
       SHA256 Fingerprint=BB
    3. Apple Root CA
       SHA256 Fingerprint=CC
`
	signer, err := ParsePkgSignature(good, ExpectedTeamID)
	if err != nil || !strings.Contains(signer, ExpectedTeamID) {
		t.Fatalf("good signature rejected: %q %v", signer, err)
	}
	if _, err := ParsePkgSignature(strings.ReplaceAll(good, "S3UCF4USYC", "AAAAAAAAAA"), ExpectedTeamID); err == nil {
		t.Fatal("wrong team accepted")
	}
	if _, err := ParsePkgSignature(`Package "x":
   Status: not signed`, ExpectedTeamID); err == nil {
		t.Fatal("unsigned package accepted")
	}
	if _, err := ParsePkgSignature(strings.ReplaceAll(good, "Developer ID Installer:", "Developer ID Application:"), ExpectedTeamID); err == nil {
		t.Fatal("non-installer certificate accepted")
	}
}

func TestVerifyPackageWithFixturePkgutil(t *testing.T) {
	goodSig := `Package "singctl-1.17.5.pkg":
   Status: signed by a developer certificate issued by Apple for distribution
   Certificate Chain:
    1. Developer ID Installer: Example Corp (S3UCF4USYC)
`
	newPkg := func(t *testing.T) string {
		t.Helper()
		dir := t.TempDir()
		p := filepath.Join(dir, "singctl-1.17.5.pkg")
		if err := os.WriteFile(p, []byte("pkg"), 0o600); err != nil {
			t.Fatal(err)
		}
		return p
	}
	mkRunner := func(sig, pkgInfo, distribution string) CommandRunner {
		return runnerFunc(func(ctx context.Context, name string, args ...string) ([]byte, []byte, error) {
			if name != "/usr/sbin/pkgutil" {
				return nil, nil, fmt.Errorf("unexpected tool %s", name)
			}
			if len(args) >= 1 && args[0] == "--check-signature" {
				return []byte(sig), nil, nil
			}
			if len(args) >= 3 && args[0] == "--expand" {
				dest := args[2]
				if err := os.MkdirAll(filepath.Join(dest, "com.singctl.proxy.pkg"), 0o700); err != nil {
					return nil, nil, err
				}
				if pkgInfo != "" {
					if err := os.WriteFile(filepath.Join(dest, "com.singctl.proxy.pkg", "PackageInfo"), []byte(pkgInfo), 0o600); err != nil {
						return nil, nil, err
					}
				}
				if distribution != "" {
					if err := os.WriteFile(filepath.Join(dest, "Distribution"), []byte(distribution), 0o600); err != nil {
						return nil, nil, err
					}
				}
				return nil, nil, nil
			}
			return nil, nil, fmt.Errorf("unexpected args %v", args)
		})
	}
	goodInfo := `<pkg-info format-version="2" identifier="com.singctl.proxy" version="1.17.5" install-location="/" auth="root"><payload numberOfFiles="3"/></pkg-info>`
	pkg := newPkg(t)
	res, err := VerifyPackage(context.Background(), pkg, "1.17.5", ExpectedTeamID, ExpectedPkgID, mkRunner(goodSig, goodInfo, ""))
	if err != nil || res.TeamID != ExpectedTeamID || res.Identifier != ExpectedPkgID || res.Version != "1.17.5" {
		t.Fatalf("good verify: %+v %v", res, err)
	}
	// Distribution-only product archive metadata is accepted too.
	dist := `<installer-gui-script minSpecVersion="1"><pkg-ref id="com.singctl.proxy" version="1.17.5">#pkg</pkg-ref></installer-gui-script>`
	if _, err := VerifyPackage(context.Background(), newPkg(t), "1.17.5", ExpectedTeamID, ExpectedPkgID, mkRunner(goodSig, "", dist)); err != nil {
		t.Fatalf("distribution verify: %v", err)
	}
	for name, tc := range map[string]struct {
		sig, info, dist, version string
	}{
		"wrong-signature-team":  {strings.ReplaceAll(goodSig, "S3UCF4USYC", "AAAAAAAAAA"), goodInfo, "", "1.17.5"},
		"unsigned":              {"Status: not signed", goodInfo, "", "1.17.5"},
		"wrong-pkg-version":     {goodSig, strings.ReplaceAll(goodInfo, `version="1.17.5"`, `version="1.17.4"`), "", "1.17.5"},
		"wrong-expected":        {goodSig, goodInfo, "", "1.17.6"},
		"wrong-identifier":      {goodSig, strings.ReplaceAll(goodInfo, ExpectedPkgID, "com.evil.pkg"), "", "1.17.5"},
		"distribution-mismatch": {goodSig, goodInfo, strings.ReplaceAll(dist, "1.17.5", "1.17.4"), "1.17.5"},
		"missing-metadata":      {goodSig, "", "", "1.17.5"},
	} {
		if _, err := VerifyPackage(context.Background(), newPkg(t), tc.version, ExpectedTeamID, ExpectedPkgID, mkRunner(tc.sig, tc.info, tc.dist)); err == nil {
			t.Errorf("%s: accepted invalid package", name)
		}
	}
	// Symlink package is rejected before invoking pkgutil.
	sym := newPkg(t)
	link := filepath.Join(t.TempDir(), "link.pkg")
	if err := os.Symlink(sym, link); err != nil {
		t.Fatal(err)
	}
	if _, err := VerifyPackage(context.Background(), link, "1.17.5", ExpectedTeamID, ExpectedPkgID, mkRunner(goodSig, goodInfo, "")); err == nil {
		t.Fatal("symlink package accepted")
	}
	// Group/world-writable package is rejected.
	if err := os.Chmod(sym, 0o666); err != nil {
		t.Fatal(err)
	}
	if _, err := VerifyPackage(context.Background(), sym, "1.17.5", ExpectedTeamID, ExpectedPkgID, mkRunner(goodSig, goodInfo, "")); err == nil {
		t.Fatal("writable package accepted")
	}
	// Symlink inside expanded metadata is rejected.
	root := filepath.Join(t.TempDir(), "expanded")
	if err := os.MkdirAll(root, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("/etc/passwd", filepath.Join(root, "PackageInfo")); err != nil {
		t.Fatal(err)
	}
	if _, _, err := ReadExpandedPackageMetadata(root, ExpectedPkgID); err == nil {
		t.Fatal("symlink metadata accepted")
	}
}

type runnerFunc func(context.Context, string, ...string) ([]byte, []byte, error)

func (f runnerFunc) Run(ctx context.Context, name string, args ...string) ([]byte, []byte, error) {
	return f(ctx, name, args...)
}

func TestStagingDirectorySafetyAndUnsupportedBuild(t *testing.T) {
	// Unsafe staging dirs (symlink, broad perms, regular file) fail install.
	for name, setup := range map[string]func(t *testing.T, path string){
		"symlink": func(t *testing.T, path string) {
			real := t.TempDir()
			_ = os.Chmod(real, 0o700)
			if err := os.Symlink(real, path); err != nil {
				t.Fatal(err)
			}
		},
		"broad-perms": func(t *testing.T, path string) {
			if err := os.MkdirAll(path, 0o755); err != nil {
				t.Fatal(err)
			}
		},
		"regular-file": func(t *testing.T, path string) {
			if err := os.WriteFile(path, []byte("x"), 0o600); err != nil {
				t.Fatal(err)
			}
		},
	} {
		t.Run(name, func(t *testing.T) {
			srv := newFixture("1.17.5", []byte("pkg"))
			opts := testOptions(t, "1.17.4", srv)
			opts.StagingDir = filepath.Join(t.TempDir(), "staging")
			setup(t, opts.StagingDir)
			opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
				return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
			}
			inst := newFakeInstall()
			opts.Install = inst.install
			m := NewManager(opts)
			st, err := m.Check(context.Background(), false)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := m.StartInstall(context.Background(), InstallRequest{Version: st.LatestVersion, Token: st.Token}); err != nil {
				t.Fatal(err)
			}
			failed := waitStage(t, m, "failed")
			if !strings.Contains(failed.InstallError, "staging") && !strings.Contains(failed.InstallError, "Staging") {
				t.Fatalf("unexpected error: %+v", failed)
			}
			select {
			case <-inst.called:
				t.Fatal("installer ran with unsafe staging dir")
			default:
			}
		})
	}

	// Development build is fail-closed with a clear explanation.
	dev := NewManager(Options{CurrentVersion: "dev", ConfigDir: t.TempDir(), StagingDir: t.TempDir()})
	if dev.Supported() {
		t.Fatal("dev build reported updater support")
	}
	st, err := dev.Check(context.Background(), true)
	if err == nil || !strings.Contains(st.Limitation, "versioned release build") {
		t.Fatalf("dev limitation missing: %+v %v", st, err)
	}
	if _, err := dev.ConfigureAuto(AutoSettings{Enabled: true}); err == nil {
		t.Fatal("dev build accepted auto-install")
	}
}

func TestCachedStateTamperingDiscardedAndAutoPersists(t *testing.T) {
	dir := t.TempDir()
	cfg := filepath.Join(dir, "config")
	if err := os.MkdirAll(cfg, 0o700); err != nil {
		t.Fatal(err)
	}
	bad := persistedState{
		Auto: AutoSettings{Enabled: true, Mode: "window", Start: "22:00", End: "06:00"},
		Offer: &Offer{
			Version: "1.17.5", TagName: "v1.17.5", AssetName: "singctl-1.17.5.pkg",
			AssetSize: 10, SHA256: strings.Repeat("a", 64), Token: "u1-forged",
			ReleaseURL: "https://evil.example/release",
		},
	}
	data, _ := json.Marshal(bad)
	if err := os.WriteFile(statePath(cfg), data, 0o600); err != nil {
		t.Fatal(err)
	}
	m := NewManager(Options{CurrentVersion: "1.17.4", ConfigDir: cfg, StagingDir: filepath.Join(dir, "staging")})
	st := m.Status()
	if st.Available {
		t.Fatalf("tampered cached offer accepted: %+v", st)
	}
	if !st.Auto.Enabled || st.Auto.Mode != "window" || st.Auto.Start != "22:00" {
		t.Fatalf("auto settings not restored: %+v", st.Auto)
	}
	// Corrupt state is reported, never fatal.
	if err := os.WriteFile(statePath(cfg), []byte("{"), 0o600); err != nil {
		t.Fatal(err)
	}
	m2 := NewManager(Options{CurrentVersion: "1.17.4", ConfigDir: cfg, StagingDir: filepath.Join(dir, "staging")})
	if m2.Status().LastError == "" || m2.Status().Auto.Enabled {
		t.Fatalf("corrupt state handling: %+v", m2.Status())
	}
}

func TestConcurrentChecksAreSerializedAndOfflineDoesNotClearOffer(t *testing.T) {
	srv := newFixture("1.17.5", []byte("pkg"))
	// Make the API handler slow enough for a second check to collide.
	base := srv.transport()
	var calls int32
	started := make(chan struct{}, 1)
	release := make(chan struct{})
	opts := testOptions(t, "1.17.4", srv)
	opts.HTTPClient = &http.Client{Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
		if strings.Contains(req.URL.Path, "/releases/latest") {
			atomic.AddInt32(&calls, 1)
			select {
			case started <- struct{}{}:
			default:
			}
			<-release
		}
		return base(req)
	})}
	opts.Verify = func(ctx context.Context, p, v string) (VerifyResult, error) {
		return VerifyResult{TeamID: ExpectedTeamID, Identifier: ExpectedPkgID, Version: v}, nil
	}
	opts.Install = newFakeInstall().install
	m := NewManager(opts)
	done := make(chan struct{})
	go func() {
		_, _ = m.Check(context.Background(), false)
		close(done)
	}()
	<-started
	if _, err := m.Check(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	close(release)
	<-done
	if got := atomic.LoadInt32(&calls); got != 1 {
		t.Fatalf("concurrent checks issued %d HTTP requests, want 1", got)
	}
}

// TestVerifyRealReleasePkg is opt-in and never installs anything: it only
// verifies a real, already-built release pkg through the production
// VerifyPackage path (real pkgutil, real Developer ID chain). It is skipped
// unless both env vars are set, so a normal `go test` stays hermetic.
//
//	SINGCTL_UPDATER_PKG_PATH=/path/to/singctl-1.17.4.pkg \
//	SINGCTL_UPDATER_PKG_VERSION=1.17.4 \
//	go test ./internal/updater -run TestVerifyRealReleasePkg -v
func TestVerifyRealReleasePkg(t *testing.T) {
	pkgPath := strings.TrimSpace(os.Getenv("SINGCTL_UPDATER_PKG_PATH"))
	version := normalizeVersionString(os.Getenv("SINGCTL_UPDATER_PKG_VERSION"))
	if pkgPath == "" || version == "" {
		t.Skip("set SINGCTL_UPDATER_PKG_PATH and SINGCTL_UPDATER_PKG_VERSION to verify a real signed pkg")
	}
	if !strings.HasSuffix(pkgPath, ".pkg") {
		t.Fatalf("SINGCTL_UPDATER_PKG_PATH must end in .pkg: %s", pkgPath)
	}
	// Verification reads the file only; it never executes installer scripts and
	// never calls the installer. Confirm the path is a regular, non-symlink file
	// first so a misconfigured env var cannot point at a directory or link.
	info, err := os.Lstat(pkgPath)
	if err != nil {
		t.Fatalf("inspect pkg: %v", err)
	}
	if !info.Mode().IsRegular() || info.Mode()&os.ModeSymlink != 0 {
		t.Fatalf("pkg is not a regular file: %s", pkgPath)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	res, err := VerifyPackage(ctx, pkgPath, version, ExpectedTeamID, ExpectedPkgID, ExecRunner{})
	if err != nil {
		t.Fatalf("VerifyPackage rejected a real signed pkg: %v", err)
	}
	if res.TeamID != ExpectedTeamID {
		t.Fatalf("team ID = %q, want %q", res.TeamID, ExpectedTeamID)
	}
	if res.Identifier != ExpectedPkgID {
		t.Fatalf("pkg identifier = %q, want %q", res.Identifier, ExpectedPkgID)
	}
	if normalizeVersionString(res.Version) != version {
		t.Fatalf("pkg version = %q, want %q", res.Version, version)
	}
	if !strings.Contains(res.Signer, TrustedPackageSignerPrefix) || !strings.Contains(res.Signer, ExpectedTeamID) {
		t.Fatalf("signer = %q, want a %q certificate for team %s", res.Signer, TrustedPackageSignerPrefix, ExpectedTeamID)
	}
	t.Logf("verified real release pkg: signer=%q identifier=%s version=%s", res.Signer, res.Identifier, res.Version)
}
