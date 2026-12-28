package updater

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

const (
	// DefaultStagingDir is root-owned and on the system volume, the same
	// filesystem as /Applications and /usr/local. It is never derived from a
	// request parameter.
	DefaultStagingDir = "/Library/Application Support/com.singctl.proxy/updates"

	defaultCheckInterval   = 24 * time.Hour
	defaultJitter          = 30 * time.Minute
	defaultAutoTick        = 15 * time.Second
	defaultDownloadTimeout = 15 * time.Minute
	errorRetryDelay        = 15 * time.Minute
	defaultRateLimitDelay  = 15 * time.Minute
	installReserveBytes    = int64(32 << 20)

	// maxInstallConfirmations bounds how many times one release may be handed
	// to the system installer. Beyond it the offer is suppressed so a failing
	// installer cannot loop forever.
	maxInstallConfirmations = 3
	// installWatchdog bounds how long a detached installer may leave the manager
	// reporting "installing" without the daemon being replaced. A real install
	// boots this process out well inside it (preinstall SIGTERM, then SIGKILL).
	installWatchdog = 20 * time.Minute
)

// Options configures a Manager. Production uses ProductionOptions; test-only
// fields allow isolated HTTPS fixtures without ever exposing URL overrides to
// the control socket, CLI or environment.
type Options struct {
	CurrentVersion string
	ConfigDir      string
	StagingDir     string
	RealUID        int
	RealGID        int

	HTTPClient    *http.Client
	LatestURL     string
	GitHubBase    string
	Repo          string
	AllowedHosts  []string
	Runner        CommandRunner
	Verify        VerifyFunc
	Install       func(pkgPath, logPath string) error
	Now           func() time.Time
	Sleep         func(ctx context.Context, d time.Duration) error
	RetryBackoff  func(attempt int) time.Duration
	Jitter        func() time.Duration
	CheckInterval time.Duration
	AutoTick      time.Duration
	MaxPackage    int64
	Logf          func(format string, args ...any)
	// ActiveMode reports the mode the daemon is running right now ("proxy",
	// "vpn" or "" for off). It is read at install confirmation time — never
	// from the control socket — so an upgrade restores what was actually
	// active. Nil means "unknown" and nothing is restored.
	ActiveMode func() string
}

// ProductionOptions returns safe defaults for the installed daemon. Endpoints
// and trust anchors are fixed constants; nothing here comes from the caller
// except the compiled version and daemon-owned config directory.
func ProductionOptions(currentVersion, configDir string, realUID, realGID int) Options {
	return Options{
		CurrentVersion: currentVersion,
		ConfigDir:      configDir,
		StagingDir:     DefaultStagingDir,
		RealUID:        realUID,
		RealGID:        realGID,
	}
}

// Manager owns the shared release-check cache, auto-install policy, verified
// staging and detached installation. All control-socket callers share one
// Manager in the daemon.
type Manager struct {
	opts Options
	h    *httpClient

	checkMu sync.Mutex

	mu         sync.Mutex
	state      persistedState
	checking   bool
	inst       installRuntime
	stateErr   string
	supported  bool
	limitation string
	restored   string
	restoredNo string
}

// NewManager loads persisted state and builds the updater. It performs no
// network or package operations.
func NewManager(opts Options) *Manager {
	if opts.Repo == "" {
		opts.Repo = DefaultRepo
	}
	if opts.LatestURL == "" {
		opts.LatestURL = defaultLatestURL
	}
	if opts.GitHubBase == "" {
		opts.GitHubBase = defaultGitHubBase
	}
	if len(opts.AllowedHosts) == 0 {
		opts.AllowedHosts = defaultAllowedHosts
	}
	if opts.Now == nil {
		opts.Now = time.Now
	}
	if opts.Sleep == nil {
		opts.Sleep = sleepContext
	}
	if opts.StagingDir == "" {
		opts.StagingDir = DefaultStagingDir
	}
	if opts.CheckInterval <= 0 {
		opts.CheckInterval = defaultCheckInterval
	}
	if opts.AutoTick <= 0 {
		opts.AutoTick = defaultAutoTick
	}
	if opts.MaxPackage <= 0 || opts.MaxPackage > maxPackageSize {
		opts.MaxPackage = maxPackageSize
	}
	if opts.RealUID == 0 && opts.RealGID == 0 {
		// Production passes explicit ids; tests often leave zero. Zero encodes
		// no chown (root) which is fine for isolated fixtures.
		opts.RealUID, opts.RealGID = -1, -1
	}
	if opts.Jitter == nil {
		opts.Jitter = func() time.Duration { return randomJitter(defaultJitter) }
	}
	if opts.Runner == nil {
		opts.Runner = ExecRunner{}
	}
	if opts.Verify == nil {
		opts.Verify = func(ctx context.Context, pkgPath, expectedVersion string) (VerifyResult, error) {
			return VerifyPackage(ctx, pkgPath, expectedVersion, ExpectedTeamID, ExpectedPkgID, opts.Runner)
		}
	}
	if opts.Install == nil {
		opts.Install = SpawnDetachedInstaller
	}
	client := opts.HTTPClient
	if client == nil {
		client = &http.Client{
			Timeout: 30 * time.Second,
			Transport: &http.Transport{
				Proxy:                 http.ProxyFromEnvironment,
				TLSHandshakeTimeout:   10 * time.Second,
				ResponseHeaderTimeout: 20 * time.Second,
				IdleConnTimeout:       30 * time.Second,
			},
		}
	}
	m := &Manager{opts: opts}
	h := newHTTPClient(client, opts.LatestURL, opts.GitHubBase, opts.Repo, opts.AllowedHosts)
	h.maxRetries = 2
	if opts.RetryBackoff != nil {
		h.retryBackoff = opts.RetryBackoff
	}
	h.sleep = opts.Sleep
	h.now = opts.Now
	// Attach redirect validation after constructing the client copy.
	if client.CheckRedirect == nil {
		// Clone the client so we don't mutate a caller-owned value.
		cc := *client
		cc.CheckRedirect = h.redirectPolicy
		h.client = &cc
	} else {
		cc := *client
		orig := client.CheckRedirect
		cc.CheckRedirect = func(req *http.Request, via []*http.Request) error {
			if err := h.redirectPolicy(req, via); err != nil {
				return err
			}
			return orig(req, via)
		}
		h.client = &cc
	}
	m.h = h
	m.state = persistedState{Auto: DefaultAutoSettings()}
	if loaded, err := loadPersistedState(opts.ConfigDir); err != nil {
		m.stateErr = err.Error()
	} else {
		m.state = loaded
		// Never trust cached metadata that fails structural validation.
		if m.state.Offer != nil && !m.validCachedOffer(m.state.Offer) {
			m.state.Offer = nil
		}
	}
	if _, err := ParseVersion(opts.CurrentVersion); platformSupported && err == nil {
		m.supported = true
	} else if !platformSupported {
		m.limitation = "Updates are supported only on macOS."
	} else {
		m.limitation = fmt.Sprintf("Update installation requires a versioned release build (current version: %s).", opts.CurrentVersion)
	}
	if m.supported {
		m.reconcileUpgrade()
	}
	return m
}

// reconcileUpgrade runs once at startup. It settles a previously confirmed
// upgrade against the version this process is actually running:
//
//   - the daemon now runs the confirmed version  → the upgrade succeeded: the
//     pending marker is cleared, the cached offer for that (now current) version
//     is dropped, and any stale installer log is removed.
//   - the daemon still runs the old version and the detached installer's log
//     records an outright failure → the upgrade failed; it is recorded so UI
//     can say so and repeated attempts are bounded.
//   - otherwise → the installer is still in flight or never started; a pending
//     hand-off older than installWatchdog is treated as failed so the status
//     never reports "installing" forever.
//
// Nothing here ever launches an installer, so it cannot loop.
func (m *Manager) reconcileUpgrade() {
	now := m.opts.Now()
	m.mu.Lock()
	confirmed := m.state.ConfirmedVersion
	if confirmed == "" || !m.state.UpgradePending {
		m.mu.Unlock()
		return
	}
	cmp, err := CompareVersions(m.opts.CurrentVersion, confirmed)
	if err == nil && cmp >= 0 {
		// The upgrade succeeded. Keep ConfirmedVersion so Status still exposes the
		// confirmed release metadata (the GUI persists it once for the "What's
		// new" note); drop the now-current offer and clear the pending marker.
		// ActiveMode is deliberately kept: runHeadless consumes it once to restore
		// the pre-upgrade running mode (when autostart is off) and then clears it.
		m.state.Offer = nil
		m.state.UpgradePending = false
		m.state.InstallConfirmations = 0
		m.state.UpgradeFailed = false
		m.state.UpgradeFailedVersion = ""
		m.mu.Unlock()
		m.removeStaleInstallerArtifacts()
		m.persistCurrent()
		return
	}
	logPath := filepath.Join(m.opts.StagingDir, "install.log")
	if _, statErr := os.Lstat(logPath); os.IsNotExist(statErr) {
		logPath = filepath.Join(m.opts.StagingDir, "install.log.old")
	}
	failed, reason := inspectInstallerLog(logPath)
	switch {
	case failed:
		m.state.UpgradeFailed = true
		m.state.UpgradeFailedVersion = confirmed
		m.state.UpgradePending = false
		m.state.LastError = "The previous update to " + confirmed + " failed: " + reason
	case now.Sub(installerLogTime(logPath)) > installWatchdog:
		m.state.UpgradeFailed = true
		m.state.UpgradeFailedVersion = confirmed
		m.state.UpgradePending = false
		m.state.LastError = "The previous update to " + confirmed + " did not complete."
	}
	m.mu.Unlock()
	m.persistCurrent()
}

func (m *Manager) persistCurrent() {
	m.mu.Lock()
	m.persistLocked()
	m.mu.Unlock()
}

// removeStaleInstallerArtifacts removes the staged package and installer log of
// a completed upgrade. Only fixed, daemon-derived names are ever touched.
func (m *Manager) removeStaleInstallerArtifacts() {
	dir := m.opts.StagingDir
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	for _, e := range entries {
		name := e.Name()
		if name == "install.log" || name == "install.log.old" ||
			(strings.HasPrefix(name, "singctl-") && strings.HasSuffix(name, ".pkg")) {
			_ = os.Remove(filepath.Join(dir, name))
		}
	}
}

func randomJitter(max time.Duration) time.Duration {
	if max <= 0 {
		return 0
	}
	var b [8]byte
	if _, err := rand.Read(b[:]); err != nil {
		return 0
	}
	n := uint64(b[0])<<56 | uint64(b[1])<<48 | uint64(b[2])<<40 | uint64(b[3])<<32 |
		uint64(b[4])<<24 | uint64(b[5])<<16 | uint64(b[6])<<8 | uint64(b[7])
	// Range [-max, +max]
	return time.Duration(int64(n%uint64(2*max+1))) - max
}

func (m *Manager) logf(format string, args ...any) {
	if m.opts.Logf != nil {
		m.opts.Logf(format, args...)
	}
}

func (m *Manager) validCachedOffer(o *Offer) bool {
	if o == nil || o.Version == "" || o.AssetName == "" || o.AssetSize <= 0 || !isSHA256Hex(o.SHA256) || o.Token == "" {
		return false
	}
	if o.AssetName != "singctl-"+o.Version+".pkg" {
		return false
	}
	v, err := ParseVersion(o.Version)
	if err != nil || !v.Stable() || v.String() != o.Version {
		return false
	}
	tag, err := ParseVersion(o.TagName)
	if err != nil || !tag.Stable() || !validReleaseTag(o.TagName) {
		return false
	}
	if tag.String() != o.Version {
		return false
	}
	expectedURL := m.h.githubBase + "/" + m.opts.Repo + "/releases/tag/" + url.PathEscape(o.TagName)
	if o.ReleaseURL != expectedURL {
		return false
	}
	if o.Token != OfferToken(m.opts.Repo, o.Version, o.AssetName, o.AssetSize, o.SHA256) {
		return false
	}
	return true
}

func validReleaseTag(tag string) bool {
	if tag == "" || len(tag) > 64 || strings.TrimSpace(tag) != tag {
		return false
	}
	for _, r := range tag {
		if !((r >= '0' && r <= '9') || (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || r == '.' || r == '-' || r == '_' || r == '+') {
			return false
		}
	}
	return true
}

// Supported reports whether signed pkg installation is available for this
// build target and version.
func (m *Manager) Supported() bool { return m.supported }

// Limitation returns the human-readable reason updates are unavailable.
func (m *Manager) Limitation() string { return m.limitation }

// Status returns the shared cache / progress snapshot.
func (m *Manager) Status() Status {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.statusLocked()
}

func (m *Manager) statusLocked() Status {
	now := m.opts.Now()
	st := Status{
		Supported:      m.supported,
		CurrentVersion: normalizeVersionString(m.opts.CurrentVersion),
		Limitation:     m.limitation,
		Checking:       m.checking,
		Auto:           m.state.Auto,
		SkippedVersion: m.state.SkippedVersion,
		LaterVersion:   m.state.LaterVersion,
		Stage:          m.inst.stage,
		StageMessage:   m.inst.stageMsg,
		Installing:     m.inst.installing,
		Progress:       m.inst.progress,
		Downloaded:     m.inst.downloaded,
		Total:          m.inst.total,
		PendingVersion: m.inst.pending,
		InstallError:   m.inst.installErr,
		CanCancel:      m.inst.canCancel,
		LastError:      m.state.LastError,
	}
	if st.Stage == "" {
		st.Stage = "idle"
	}
	if m.stateErr != "" && st.LastError == "" {
		st.LastError = m.stateErr
	}
	if !m.state.CheckedAt.IsZero() {
		st.CheckedAt = m.state.CheckedAt.UTC().Format(time.RFC3339)
	}
	if !m.state.NextCheckAt.IsZero() {
		st.NextCheckAt = m.state.NextCheckAt.UTC().Format(time.RFC3339)
	}
	if !m.state.BackoffUntil.IsZero() && m.state.BackoffUntil.After(now) {
		st.BackoffUntil = m.state.BackoffUntil.UTC().Format(time.RFC3339)
		st.Deferred = true
	}
	if !m.state.LaterUntil.IsZero() && m.state.LaterUntil.After(now) {
		st.LaterUntil = m.state.LaterUntil.UTC().Format(time.RFC3339)
	}
	st.UpdateConfirmedVersion = m.state.ConfirmedVersion
	st.UpgradePending = m.state.UpgradePending
	st.UpgradeFailed = m.state.UpgradeFailed
	st.UpgradeFailedVersion = m.state.UpgradeFailedVersion
	st.RestoredMode = m.restored
	st.RestoredNote = m.restoredNo
	if m.inst.active() && m.inst.pending != "" {
		// Mid-install: the pending hand-off carries its own notes so an app that
		// reattaches after a restart can still show them.
		st.UpdateConfirmedVersion = m.inst.pending
		st.ConfirmedName = m.inst.notesName
		st.ConfirmedNotes = m.inst.notesNotes
		st.ConfirmedURL = m.inst.notesURL
	} else if m.state.ConfirmedVersion != "" {
		st.ConfirmedName = m.state.ConfirmedName
		st.ConfirmedNotes = m.state.ConfirmedNotes
		st.ConfirmedURL = m.state.ConfirmedURL
	}
	if o := m.state.Offer; o != nil && m.supported {
		if cmp, err := CompareVersions(o.Version, m.opts.CurrentVersion); err == nil && cmp > 0 {
			st.Available = true
			st.LatestVersion = o.Version
			st.ReleaseName = o.ReleaseName
			st.ReleaseNotes = o.ReleaseNotes
			st.ReleaseURL = o.ReleaseURL
			st.PublishedAt = o.PublishedAt
			st.AssetName = o.AssetName
			st.AssetSize = o.AssetSize
			st.SHA256 = o.SHA256
			st.Token = o.Token
		}
	}
	if m.inst.total > 0 && m.inst.progress > 0 {
		st.Progress = m.inst.progress
	}
	return st
}

func (m *Manager) persistLocked() {
	if err := savePersistedState(m.opts.ConfigDir, m.state, m.opts.RealUID, m.opts.RealGID); err != nil {
		m.logf("updater: persist state: %v", err)
		m.stateErr = "could not persist update state: " + err.Error()
	}
}

// Check performs one release check. manual bypasses schedule/backoff, clears
// later/skip suppression and surfaces the result. Network errors are returned
// as errors and recorded in LastError while preserving any previously verified
// offer (a network failure is never treated as "up to date").
func (m *Manager) Check(ctx context.Context, manual bool) (Status, error) {
	if !m.supported {
		return m.Status(), fmt.Errorf("%s", m.limitation)
	}
	if !m.checkMu.TryLock() {
		if !manual {
			return m.Status(), nil
		}
		m.checkMu.Lock()
		m.checkMu.Unlock()
		return m.Status(), nil
	}
	defer m.checkMu.Unlock()

	now := m.opts.Now()
	if manual {
		// A user-initiated check is an explicit signal to retry the release
		// again, so lift any unattended-retry suppression for it.
		m.clearAutoSuppression()
	}
	m.mu.Lock()
	if m.checking {
		m.mu.Unlock()
		return m.Status(), nil
	}
	if !manual {
		if !m.state.BackoffUntil.IsZero() && now.Before(m.state.BackoffUntil) {
			st := m.statusLocked()
			m.mu.Unlock()
			return st, nil
		}
		if !m.state.NextCheckAt.IsZero() && now.Before(m.state.NextCheckAt) && !m.state.CheckedAt.IsZero() {
			st := m.statusLocked()
			m.mu.Unlock()
			return st, nil
		}
	} else {
		// Manual checks return to skipped/deferred releases and lift backoff.
		m.state.SkippedVersion = ""
		m.state.LaterVersion = ""
		m.state.LaterUntil = time.Time{}
		m.state.BackoffUntil = time.Time{}
	}
	etag := m.state.ETag
	cachedOffer := m.state.Offer
	m.checking = true
	m.mu.Unlock()

	defer func() {
		m.mu.Lock()
		m.checking = false
		m.mu.Unlock()
	}()

	res, err := m.h.fetchLatest(ctx, etag)
	if err != nil {
		nowErr := m.opts.Now()
		m.mu.Lock()
		m.state.LastError = err.Error()
		var he *HTTPError
		if errors.As(err, &he) && (he.Status == http.StatusForbidden || he.Status == http.StatusTooManyRequests) {
			delay := he.RetryAfter
			if delay <= 0 {
				delay = defaultRateLimitDelay
			}
			m.state.BackoffUntil = nowErr.Add(delay)
			m.state.NextCheckAt = m.state.BackoffUntil
		} else {
			m.state.NextCheckAt = nowErr.Add(errorRetryDelay)
		}
		m.persistLocked()
		st := m.statusLocked()
		m.mu.Unlock()
		return st, err
	}
	now = m.opts.Now()
	var newOffer *Offer
	if res.NotModified {
		m.mu.Lock()
		if cachedOffer != nil && m.validCachedOffer(cachedOffer) {
			newOffer = cachedOffer
		}
		m.mu.Unlock()
	} else if res.Release != nil {
		offer, offerErr := m.offerFromRelease(ctx, *res.Release)
		if offerErr != nil {
			m.mu.Lock()
			m.state.LastError = offerErr.Error()
			m.state.NextCheckAt = now.Add(errorRetryDelay)
			m.state.CheckedAt = now
			if res.ETag != "" {
				m.state.ETag = res.ETag
			}
			m.persistLocked()
			st := m.statusLocked()
			m.mu.Unlock()
			return st, offerErr
		}
		newOffer = offer
	}

	m.mu.Lock()
	if !res.NotModified && res.Release != nil {
		if res.ETag != "" {
			m.state.ETag = res.ETag
		} else {
			m.state.ETag = ""
		}
	}
	m.state.Offer = newOffer
	m.state.CheckedAt = now
	m.state.LastError = ""
	m.state.BackoffUntil = time.Time{}
	m.state.NextCheckAt = now.Add(m.opts.CheckInterval + m.opts.Jitter())
	m.persistLocked()
	st := m.statusLocked()
	m.mu.Unlock()
	return st, nil
}

// offerFromRelease validates a GitHub release and returns a verifiable offer.
// It returns (nil, nil) for releases that must be ignored: drafts,
// pre-releases, malformed non-stable tags, or versions not newer than current.
func (m *Manager) offerFromRelease(ctx context.Context, rel Release) (*Offer, error) {
	if rel.Draft || rel.Prerelease {
		return nil, nil
	}
	if !validReleaseTag(rel.TagName) {
		return nil, fmt.Errorf("GitHub release has an invalid tag name")
	}
	v, err := ParseVersion(rel.TagName)
	if err != nil {
		return nil, nil // non-version tags are ignored, never installed
	}
	if !v.Stable() {
		return nil, nil
	}
	cmp, err := CompareVersions(v.String(), m.opts.CurrentVersion)
	if err != nil {
		return nil, fmt.Errorf("current version is invalid: %w", err)
	}
	if cmp <= 0 {
		return nil, nil // same version or downgrade ignored
	}
	assetName := "singctl-" + v.String() + ".pkg"
	var pkgAsset *ReleaseAsset
	var checksumAsset *ReleaseAsset
	for i := range rel.Assets {
		a := &rel.Assets[i]
		switch a.Name {
		case assetName:
			if pkgAsset != nil {
				return nil, fmt.Errorf("release contains duplicate package asset %s", assetName)
			}
			pkgAsset = a
		case "SHA256SUMS", "SHA256SUMS.txt":
			if checksumAsset == nil || a.Name == "SHA256SUMS" {
				checksumAsset = a
			}
		}
	}
	if pkgAsset == nil {
		return nil, fmt.Errorf("release %s has no %s asset", rel.TagName, assetName)
	}
	if pkgAsset.Size <= 0 || pkgAsset.Size > m.opts.MaxPackage {
		return nil, fmt.Errorf("release package size %d is outside the allowed range", pkgAsset.Size)
	}
	expectedURL := m.h.assetURL(rel.TagName, assetName)
	if pkgAsset.BrowserDownloadURL != "" && pkgAsset.BrowserDownloadURL != expectedURL {
		return nil, fmt.Errorf("release package URL does not match the restricted GitHub repository")
	}
	digestSum, err := parseDigest(pkgAsset.Digest)
	if err != nil {
		return nil, err
	}
	sumsSum := ""
	if checksumAsset != nil {
		if checksumAsset.Size > maxChecksumsSize {
			return nil, fmt.Errorf("SHA256SUMS asset is too large")
		}
		if checksumAsset.BrowserDownloadURL != "" && checksumAsset.BrowserDownloadURL != m.h.assetURL(rel.TagName, checksumAsset.Name) {
			return nil, fmt.Errorf("SHA256SUMS URL does not match the restricted GitHub repository")
		}
		data, ferr := m.h.fetchBytes(ctx, m.h.assetURL(rel.TagName, checksumAsset.Name), maxChecksumsSize)
		if ferr != nil {
			return nil, fmt.Errorf("fetch SHA256SUMS: %w", ferr)
		}
		if checksumAsset.Size > 0 && int64(len(data)) != checksumAsset.Size {
			return nil, fmt.Errorf("SHA256SUMS size does not match release asset metadata")
		}
		sumsSum, err = ParseSHA256SUMS(data, assetName)
		if err != nil {
			return nil, err
		}
	}
	if digestSum == "" && sumsSum == "" {
		return nil, fmt.Errorf("release has no SHA-256 digest or SHA256SUMS entry for %s", assetName)
	}
	if digestSum != "" && sumsSum != "" && digestSum != sumsSum {
		return nil, fmt.Errorf("GitHub asset digest and SHA256SUMS disagree for %s", assetName)
	}
	sum := digestSum
	if sum == "" {
		sum = sumsSum
	}
	published := rel.PublishedAt
	name := sanitizeSingleLine(rel.Name)
	if name == "" {
		name = "Singctl " + v.String()
	}
	return &Offer{
		Version:      v.String(),
		TagName:      rel.TagName,
		ReleaseName:  name,
		ReleaseNotes: sanitizeNotes(rel.Body),
		ReleaseURL:   m.h.githubBase + "/" + m.opts.Repo + "/releases/tag/" + url.PathEscape(rel.TagName),
		PublishedAt:  published,
		AssetName:    assetName,
		AssetSize:    pkgAsset.Size,
		SHA256:       sum,
		Token:        OfferToken(m.opts.Repo, v.String(), assetName, pkgAsset.Size, sum),
	}, nil
}

func sanitizeSingleLine(s string) string {
	s = sanitizeNotes(s)
	s = strings.ReplaceAll(s, "\n", " ")
	s = strings.TrimSpace(s)
	if len(s) > 120 {
		s = strings.TrimSpace(s[:120]) + "…"
	}
	return s
}

// ConfigureAuto persists the opt-in unattended policy and returns status.
func (m *Manager) ConfigureAuto(auto AutoSettings) (Status, error) {
	if !m.supported {
		return m.Status(), fmt.Errorf("%s", m.limitation)
	}
	norm, err := NormalizeAutoSettings(auto)
	if err != nil {
		return m.Status(), err
	}
	m.mu.Lock()
	m.state.Auto = norm
	m.persistLocked()
	st := m.statusLocked()
	m.mu.Unlock()
	return st, nil
}

// Later defers the popup for 24 hours for the currently offered version.
func (m *Manager) Later(version string) (Status, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.state.Offer == nil {
		return m.statusLocked(), fmt.Errorf("no update is currently offered")
	}
	if version == "" {
		version = m.state.Offer.Version
	}
	if version != m.state.Offer.Version {
		return m.statusLocked(), fmt.Errorf("offered update changed; check again")
	}
	m.state.LaterVersion = version
	m.state.LaterUntil = m.opts.Now().Add(24 * time.Hour)
	m.persistLocked()
	return m.statusLocked(), nil
}

// Skip suppresses this specific version for automatic prompts and unattended
// installs. A manual check clears the skip marker.
func (m *Manager) Skip(version string) (Status, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.state.Offer == nil {
		return m.statusLocked(), fmt.Errorf("no update is currently offered")
	}
	if version == "" {
		version = m.state.Offer.Version
	}
	if version != m.state.Offer.Version {
		return m.statusLocked(), fmt.Errorf("offered update changed; check again")
	}
	m.state.SkippedVersion = version
	m.state.LaterVersion = ""
	m.state.LaterUntil = time.Time{}
	m.persistLocked()
	return m.statusLocked(), nil
}

// InstallRequest binds an install to the exact version and consent token that
// was shown to the user. URL, path, command and signature cannot be supplied.
type InstallRequest struct {
	Version string `json:"version"`
	Token   string `json:"token"`
	Auto    bool   `json:"auto,omitempty"`
}

// StartInstall validates consent and begins the asynchronous verified install.
func (m *Manager) StartInstall(ctx context.Context, req InstallRequest) (Status, error) {
	if !m.supported {
		return m.Status(), fmt.Errorf("%s", m.limitation)
	}
	m.mu.Lock()
	if m.inst.installing {
		st := m.statusLocked()
		m.mu.Unlock()
		return st, fmt.Errorf("an update installation is already in progress")
	}
	offer := m.state.Offer
	if offer == nil {
		m.mu.Unlock()
		return m.Status(), fmt.Errorf("no update is available to install")
	}
	if req.Version == "" || req.Version != offer.Version {
		m.mu.Unlock()
		return m.Status(), fmt.Errorf("requested version does not match the offered update")
	}
	if req.Token == "" || req.Token != offer.Token {
		m.mu.Unlock()
		return m.Status(), fmt.Errorf("update confirmation is stale or does not match the offered package; check again")
	}
	if !m.validCachedOffer(offer) {
		m.mu.Unlock()
		return m.Status(), fmt.Errorf("offered update metadata is invalid; check again")
	}
	if m.state.ConfirmedVersion == offer.Version && m.state.InstallConfirmations >= maxInstallConfirmations {
		m.mu.Unlock()
		return m.Status(), fmt.Errorf("the update to %s already failed %d times; reinstall it manually from the release page", offer.Version, m.state.InstallConfirmations)
	}
	cmp, err := CompareVersions(offer.Version, m.opts.CurrentVersion)
	if err != nil || cmp <= 0 {
		m.mu.Unlock()
		return m.Status(), fmt.Errorf("refusing non-upgrade or downgrade version %s", offer.Version)
	}
	if req.Auto {
		if !m.state.Auto.Enabled {
			m.mu.Unlock()
			return m.Status(), fmt.Errorf("automatic installation is disabled")
		}
		if !ShouldAutoInstall(m.opts.Now(), m.state.Auto) {
			m.mu.Unlock()
			return m.Status(), fmt.Errorf("automatic installation is outside the configured time window")
		}
		if m.state.SkippedVersion == offer.Version {
			m.mu.Unlock()
			return m.Status(), fmt.Errorf("version %s is skipped", offer.Version)
		}
	}
	installCtx, cancel := context.WithTimeout(context.Background(), defaultDownloadTimeout)
	m.inst = installRuntime{
		installing: true,
		stage:      "validating",
		stageMsg:   "Validating release…",
		pending:    offer.Version,
		total:      offer.AssetSize,
		startedAt:  m.opts.Now(),
		notesName:  offer.ReleaseName,
		notesNotes: offer.ReleaseNotes,
		notesURL:   offer.ReleaseURL,
		cancel:     cancel,
		canCancel:  true,
	}
	offerCopy := *offer
	auto := req.Auto
	st := m.statusLocked()
	m.mu.Unlock()
	go m.runInstall(installCtx, offerCopy, auto)
	_ = ctx
	return st, nil
}

// CancelInstall cancels an in-progress download/verification before the
// detached installer is started. Once installation has begun it cannot be
// cancelled.
func (m *Manager) CancelInstall() (Status, error) {
	m.mu.Lock()
	if !m.inst.installing || !m.inst.canCancel {
		st := m.statusLocked()
		m.mu.Unlock()
		return st, fmt.Errorf("installation has already started and cannot be cancelled")
	}
	if m.inst.cancel != nil {
		m.inst.cancel()
	}
	m.inst.stageMsg = "Cancelling…"
	st := m.statusLocked()
	m.mu.Unlock()
	return st, nil
}

func (m *Manager) setInstallState(fn func(*installRuntime)) {
	m.mu.Lock()
	fn(&m.inst)
	m.mu.Unlock()
}

func (m *Manager) failInstall(msg string, removePath string) {
	if removePath != "" {
		_ = os.Remove(removePath)
	}
	m.mu.Lock()
	if m.inst.stage != "idle" { // not user-cancelled
		m.inst.stage = "failed"
		m.inst.installErr = msg
	}
	m.inst.installing = false
	m.inst.canCancel = false
	m.inst.cancel = nil
	st := m.statusLocked()
	m.mu.Unlock()
	m.logf("updater: install failed: %s", msg)
	_ = st
}

func (m *Manager) runInstall(ctx context.Context, expected Offer, auto bool) {
	tempPath := ""
	defer func() {
		if tempPath != "" {
			_ = os.Remove(tempPath)
		}
	}()

	// Revalidate the latest release. Any change in version, asset, size or
	// SHA-256 invalidates the earlier consent token.
	m.mu.Lock()
	m.checking = true
	m.mu.Unlock()
	res, err := m.h.fetchLatest(ctx, "")
	m.mu.Lock()
	m.checking = false
	m.mu.Unlock()
	if err != nil {
		m.failInstall("Could not revalidate the release: "+err.Error(), "")
		return
	}
	var fresh *Offer
	if res.Release != nil {
		offer, oerr := m.offerFromRelease(ctx, *res.Release)
		if oerr != nil {
			m.failInstall("Could not revalidate the release: "+oerr.Error(), "")
			return
		}
		fresh = offer
	}
	if fresh == nil || fresh.Version != expected.Version || fresh.Token != expected.Token ||
		fresh.SHA256 != expected.SHA256 || fresh.AssetSize != expected.AssetSize ||
		fresh.AssetName != expected.AssetName {
		m.mu.Lock()
		if fresh != nil {
			m.state.Offer = fresh
			if res.ETag != "" {
				m.state.ETag = res.ETag
			}
			m.state.CheckedAt = m.opts.Now()
			m.state.NextCheckAt = m.opts.Now().Add(m.opts.CheckInterval + m.opts.Jitter())
			m.persistLocked()
		}
		m.mu.Unlock()
		m.failInstall("The release changed since it was offered. Review the update and confirm again.", "")
		return
	}

	// Root-controlled private staging directory + exclusive lock.
	if err := ensurePrivateDir(m.opts.StagingDir); err != nil {
		m.failInstall("Unsafe update staging directory: "+err.Error(), "")
		return
	}
	unlock, err := lockFileExclusive(filepath.Join(m.opts.StagingDir, "update.lock"))
	if err != nil {
		m.failInstall(err.Error(), "")
		return
	}
	defer unlock()

	avail, err := freeSpace(m.opts.StagingDir)
	if err != nil {
		m.failInstall("Could not check free disk space: "+err.Error(), "")
		return
	}
	if avail < uint64(fresh.AssetSize+installReserveBytes) {
		m.failInstall("Not enough free disk space to stage the update.", "")
		return
	}

	tempFile, tempName, err := createPrivateTemp(m.opts.StagingDir)
	if err != nil {
		m.failInstall("Could not create staging file: "+err.Error(), "")
		return
	}
	tempPath = tempName
	hasher := sha256.New()
	writer := io.MultiWriter(tempFile, hasher)
	m.setInstallState(func(inst *installRuntime) {
		inst.stage = "downloading"
		inst.stageMsg = "Downloading " + fresh.ReleaseName + "…"
		inst.total = fresh.AssetSize
		inst.downloaded = 0
		inst.progress = 0
	})
	downloadURL := m.h.assetURL(fresh.TagName, fresh.AssetName)
	lastProgress := time.Time{}
	_, derr := m.h.downloadPackage(ctx, downloadURL, fresh.AssetSize, writer, func(done, total int64) {
		now := time.Now()
		if now.Sub(lastProgress) < 200*time.Millisecond && done < total {
			return
		}
		lastProgress = now
		m.setInstallState(func(inst *installRuntime) {
			inst.downloaded = done
			inst.total = total
			if total > 0 {
				inst.progress = float64(done) / float64(total)
			}
		})
	})
	closeErr := tempFile.Close()
	if derr != nil {
		if errors.Is(derr, context.Canceled) || errors.Is(ctx.Err(), context.Canceled) {
			m.cancelInstall(tempPath)
			if auto {
				// A user cancellation must not trigger an unattended re-download
				// every tick; manual retry remains available.
				m.suppressAutoRetry(fresh.Version, 0)
			}
			tempPath = ""
			return
		}
		m.failInstall("Download failed: "+derr.Error(), tempPath)
		if auto {
			m.noteAutoDownloadError(fresh.Version)
		}
		tempPath = ""
		return
	}
	if closeErr != nil {
		m.failInstall("Could not finish writing update package: "+closeErr.Error(), tempPath)
		tempPath = ""
		return
	}
	gotHash := hex.EncodeToString(hasher.Sum(nil))
	if gotHash != fresh.SHA256 {
		m.failInstall("SHA-256 checksum mismatch for the downloaded package; the update was not installed.", tempPath)
		tempPath = ""
		return
	}
	if ctx.Err() != nil {
		m.cancelInstall(tempPath)
		tempPath = ""
		return
	}

	m.setInstallState(func(inst *installRuntime) {
		inst.stage = "verifying"
		inst.stageMsg = "Verifying Apple Developer ID signature and package metadata…"
	})
	vres, verr := m.opts.Verify(ctx, tempPath, fresh.Version)
	if verr != nil {
		if errors.Is(verr, context.Canceled) || errors.Is(ctx.Err(), context.Canceled) {
			m.cancelInstall(tempPath)
			tempPath = ""
			return
		}
		m.failInstall("Package verification failed: "+verr.Error(), tempPath)
		tempPath = ""
		return
	}
	if vres.TeamID != "" && vres.TeamID != ExpectedTeamID {
		m.failInstall("Package verification failed: signer team ID does not match "+ExpectedTeamID, tempPath)
		tempPath = ""
		return
	}
	if vres.Identifier != "" && vres.Identifier != ExpectedPkgID {
		m.failInstall("Package verification failed: package identifier does not match "+ExpectedPkgID, tempPath)
		tempPath = ""
		return
	}
	if vres.Version != "" && normalizeVersionString(vres.Version) != fresh.Version {
		m.failInstall("Package verification failed: package version does not match "+fresh.Version, tempPath)
		tempPath = ""
		return
	}
	if ctx.Err() != nil {
		m.cancelInstall(tempPath)
		tempPath = ""
		return
	}

	// Last cancellation window: before the package replaces system files.
	m.mu.Lock()
	if !m.inst.canCancel {
		m.mu.Unlock()
		return
	}
	m.mu.Unlock()
	if ctx.Err() != nil {
		m.cancelInstall(tempPath)
		tempPath = ""
		return
	}

	m.setInstallState(func(inst *installRuntime) {
		inst.stage = "staging"
		inst.stageMsg = "Staging signed package…"
	})
	finalPath := filepath.Join(m.opts.StagingDir, fresh.AssetName)
	if err := os.Chmod(tempPath, 0o600); err != nil {
		m.failInstall("Could not secure staged package: "+err.Error(), tempPath)
		tempPath = ""
		return
	}
	if err := os.Rename(tempPath, finalPath); err != nil {
		m.failInstall("Could not stage update package: "+err.Error(), tempPath)
		tempPath = ""
		return
	}
	tempPath = ""
	finfo, err := os.Lstat(finalPath)
	if err != nil || finfo.Mode()&os.ModeSymlink != 0 || !finfo.Mode().IsRegular() {
		m.failInstall("Staged package failed safety checks.", finalPath)
		return
	}
	// Re-check cancellation immediately before launching the installer.
	if ctx.Err() != nil {
		m.cancelInstall(finalPath)
		return
	}
	logPath := filepath.Join(m.opts.StagingDir, "install.log")
	// Rotate any previous log to install.log.old first: opening the fresh log
	// O_TRUNC below would otherwise erase the evidence of the just-finished
	// attempt before this daemon has a chance to inspect it.
	_ = os.Remove(logPath + ".old")
	if err := os.Rename(logPath, logPath+".old"); err != nil && !os.IsNotExist(err) {
		m.logf("updater: could not roll installer log: %v", err)
	}
	// Persist the confirmation BEFORE launching the installer: the pkg's own
	// preinstall script boots this process out, so this is the last chance to
	// record that the release was confirmed (and the mode that must come back).
	m.mu.Lock()
	// Final hand-off gate. For an unattended install the auto policy/window may
	// have changed during the (minutes-long) download, or the user may have
	// cancelled. Re-check both under the lock and abandon the hand-off before
	// any confirmation is recorded, so a policy change cannot be overridden by a
	// download that was already in flight.
	if auto && !ShouldAutoInstall(m.opts.Now(), m.state.Auto) {
		m.mu.Unlock()
		m.cancelInstall(finalPath)
		return
	}
	if !m.inst.canCancel || ctx.Err() != nil {
		// Cancelled by the user during download/verify/staging.
		m.mu.Unlock()
		m.cancelInstall(finalPath)
		if auto {
			m.suppressAutoRetry(fresh.Version, 0)
		}
		return
	}
	// Capture the running mode at hand-off time (from the daemon, never a
	// caller-supplied value) so the upgraded daemon restores it. Assign even an
	// empty value: if the user turned the mode OFF mid-download, the upgrade
	// must NOT come back in a stale mode.
	if m.opts.ActiveMode != nil {
		m.state.ActiveMode = normalizeActiveMode(m.opts.ActiveMode())
	}
	m.state.ConfirmedVersion = fresh.Version
	m.state.ConfirmedName = fresh.ReleaseName
	m.state.ConfirmedNotes = fresh.ReleaseNotes
	m.state.ConfirmedURL = fresh.ReleaseURL
	m.state.InstallConfirmations++
	m.state.UpgradePending = true
	m.state.UpgradeFailed = false
	m.state.UpgradeFailedVersion = ""
	m.state.LastError = ""
	// Past this point installation is irreversible: lock out cancellation
	// atomically with the confirmation so a racing CancelInstall cannot slip
	// through between the check above and the installer spawn.
	m.inst.canCancel = false
	m.inst.stage = "installing"
	m.inst.stageMsg = "Installing update. Singctl will restart automatically."
	m.inst.progress = 1
	m.inst.startedAt = m.opts.Now()
	m.persistLocked()
	m.mu.Unlock()
	if err := m.opts.Install(finalPath, logPath); err != nil {
		m.failInstall("Could not start system installer: "+err.Error(), finalPath)
		return
	}
	// Detached installer is now responsible for replacing the pkg and
	// restarting the daemon/app. Keep installing=true so a second install
	// cannot start before launchd replaces this process — but never forever:
	// the watchdog re-checks the installer log and, if the daemon is still
	// here after installWatchdog, reports the failure instead of "installing".
	go m.watchInstaller(fresh.Version, logPath)
}

func (m *Manager) cancelInstall(removePath string) {
	if removePath != "" {
		_ = os.Remove(removePath)
	}
	m.mu.Lock()
	m.inst.stage = "idle"
	m.inst.stageMsg = "Update cancelled."
	m.inst.installErr = ""
	m.inst.installing = false
	m.inst.canCancel = false
	m.inst.cancel = nil
	m.inst.progress = 0
	m.inst.downloaded = 0
	m.inst.pending = ""
	m.inst.notesName = ""
	m.inst.notesNotes = ""
	m.inst.notesURL = ""
	m.mu.Unlock()
}

// suppressAutoRetry stops the unattended loop from re-attempting a release after
// a user cancellation (cooldown<=0 means permanently until a new Check) or
// records a bounded backoff after repeated download errors. Manual "Install"
// remains available, and a fresh release Check clears the suppression.
func (m *Manager) suppressAutoRetry(version string, cooldown time.Duration) {
	m.mu.Lock()
	m.state.AutoSuppressedVersion = version
	if cooldown > 0 {
		m.state.AutoRetryNotBefore = m.opts.Now().Add(cooldown)
	} else {
		m.state.AutoRetryNotBefore = time.Time{}
	}
	m.persistLocked()
	m.mu.Unlock()
}

// noteAutoDownloadError records an unattended download failure and applies an
// exponential backoff so a persistently failing download cannot spin every
// auto tick. After a few consecutive errors the release is suppressed
// entirely until the user checks again or installs manually.
func (m *Manager) noteAutoDownloadError(version string) {
	m.mu.Lock()
	if m.state.AutoSuppressedVersion != version {
		m.state.AutoSuppressedVersion = version
		m.state.AutoErrorCount = 0
	}
	m.state.AutoErrorCount++
	count := m.state.AutoErrorCount
	backoff := time.Duration(count) * 15 * time.Minute
	if count >= 4 {
		m.state.AutoRetryNotBefore = time.Time{}
	} else {
		m.state.AutoRetryNotBefore = m.opts.Now().Add(backoff)
	}
	m.persistLocked()
	m.mu.Unlock()
}

// clearAutoSuppression resets the unattended-retry suppression when the user
// explicitly checks for updates again.
func (m *Manager) clearAutoSuppression() {
	m.mu.Lock()
	m.state.AutoSuppressedVersion = ""
	m.state.AutoRetryNotBefore = time.Time{}
	m.state.AutoErrorCount = 0
	m.mu.Unlock()
}

// watchInstaller bounds how long the manager may keep reporting "installing"
// after a detached installer was spawned. If this process is still alive once
// installWatchdog elapses, the launchd hand-off clearly did not happen: the
// staged package is removed and status is reported as failed, so a stuck or
// crashed installer is never shown as "installing" forever. It never relaunches
// the installer and stops as soon as the stage moves past "installing".
func (m *Manager) watchInstaller(version, logPath string) {
	ticker := time.NewTicker(minDuration(installWatchdog/4, 30*time.Second))
	defer ticker.Stop()
	deadline := m.opts.Now().Add(installWatchdog)
	for {
		select {
		case <-ticker.C:
		case <-time.After(time.Until(deadline)):
		}
		m.mu.Lock()
		stage := m.inst.stage
		m.mu.Unlock()
		if stage != "installing" {
			// Resolved elsewhere (install failure path) or handed off.
			return
		}
		now := m.opts.Now()
		// A definite installer failure is reported immediately; otherwise wait
		// for the watchdog deadline before declaring the install stuck.
		if failed, reason := inspectInstallerLog(logPath); failed {
			m.recordInstallerFailure(version, "The system installer reported a failure for "+version+": "+reason)
			return
		}
		if now.Before(deadline) {
			continue
		}
		m.recordInstallerFailure(version, "The update to "+version+" did not complete in time. The signed package was removed for safety.")
		return
	}
}

// recordInstallerFailure moves status out of "installing" into "failed", removes
// the staged package and records the failure so auto-install never retries it.
func (m *Manager) recordInstallerFailure(version, message string) {
	staged := filepath.Join(m.opts.StagingDir, "singctl-"+version+".pkg")
	if info, err := os.Lstat(staged); err == nil && info.Mode().IsRegular() {
		_ = os.Remove(staged)
	}
	m.mu.Lock()
	m.inst.stage = "failed"
	m.inst.installErr = message
	m.inst.installing = false
	m.inst.canCancel = false
	m.inst.cancel = nil
	m.state.UpgradeFailed = true
	m.state.UpgradeFailedVersion = version
	m.state.UpgradePending = false
	m.state.LastError = message
	m.persistLocked()
	m.mu.Unlock()
	m.logf("updater: %s", message)
}

func minDuration(a, b time.Duration) time.Duration {
	if a < b {
		return a
	}
	return b
}

// summarizeInstallerFailure reduces a log to one bounded, path-free line.
func summarizeInstallerFailure(logText string) string {
	lines := strings.Split(logText, "\n")
	for i := len(lines) - 1; i >= 0; i-- {
		line := strings.TrimSpace(lines[i])
		lower := strings.ToLower(line)
		if line == "" || !(strings.Contains(lower, "fail") || strings.Contains(lower, "error") ||
			strings.Contains(lower, "status") || strings.Contains(lower, "abort") || strings.Contains(lower, "denied")) {
			continue
		}
		if len(line) > 240 {
			line = line[:240]
		}
		return sanitizeSingleLine(line)
	}
	return "the installer exited without installing the package"
}

// normalizeActiveMode maps executor mode labels (which may be the UI
// "VPN"/"PROXY" spelling) onto the updater's canonical lowercase values.
func normalizeActiveMode(mode string) string {
	switch strings.ToLower(strings.TrimSpace(mode)) {
	case "proxy":
		return "proxy"
	case "vpn":
		return "vpn"
	default:
		return ""
	}
}

// AutoTick runs the daemon's startup/daily check and unattended install policy.
// It is intentionally the only path that starts an install without a user
// click, and it does so only when Auto.Enabled is true in persisted settings.
func (m *Manager) AutoTick(ctx context.Context) {
	if !m.supported {
		return
	}
	m.mu.Lock()
	auto := m.state.Auto
	offer := m.state.Offer
	skipped := m.state.SkippedVersion
	next := m.state.NextCheckAt
	checking := m.checking
	installing := m.inst.active()
	upgradeFailed := m.state.UpgradeFailed
	failedVersion := m.state.UpgradeFailedVersion
	confirmations := m.state.InstallConfirmations
	confirmedVersion := m.state.ConfirmedVersion
	suppressedVersion := m.state.AutoSuppressedVersion
	retryNotBefore := m.state.AutoRetryNotBefore
	m.mu.Unlock()
	now := m.opts.Now()
	if !checking && (next.IsZero() || !now.Before(next)) {
		_, _ = m.Check(ctx, false)
		m.mu.Lock()
		offer = m.state.Offer
		skipped = m.state.SkippedVersion
		auto = m.state.Auto
		next = m.state.NextCheckAt
		installing = m.inst.active()
		checking = m.checking
		upgradeFailed = m.state.UpgradeFailed
		failedVersion = m.state.UpgradeFailedVersion
		confirmations = m.state.InstallConfirmations
		confirmedVersion = m.state.ConfirmedVersion
		suppressedVersion = m.state.AutoSuppressedVersion
		retryNotBefore = m.state.AutoRetryNotBefore
		m.mu.Unlock()
	}
	if !auto.Enabled || installing || checking || offer == nil {
		return
	}
	if skipped == offer.Version {
		return
	}
	// A failed upgrade is never retried automatically: the user has to confirm
	// again, and maxInstallConfirmations bounds the total attempts.
	if upgradeFailed && failedVersion == offer.Version {
		return
	}
	// Once this release has been handed to the installer at least once, only a
	// user confirmation may retry it — the unattended loop never re-hands off a
	// release that already failed or did not complete, so ticks cannot spin.
	if confirmedVersion == offer.Version || confirmations >= maxInstallConfirmations {
		return
	}
	// A user cancellation or repeated download error suppresses this release
	// until the user checks again; while a backoff window is active, wait.
	if suppressedVersion == offer.Version {
		if retryNotBefore.IsZero() || !now.Before(retryNotBefore) {
			return
		}
	}
	// Recheck the auto policy/window right before the hand-off: the settings may
	// have changed since the snapshot (or since Check returned).
	if !ShouldAutoInstall(now, auto) {
		return
	}
	cmp, err := CompareVersions(offer.Version, m.opts.CurrentVersion)
	if err != nil || cmp <= 0 {
		return
	}
	if _, err := m.StartInstall(ctx, InstallRequest{Version: offer.Version, Token: offer.Token, Auto: true}); err != nil {
		m.logf("updater: automatic install not started: %v", err)
	}
}

// RunBackground starts the boot-time check and the daily/auto-install loop.
// It returns when ctx is cancelled.
func (m *Manager) RunBackground(ctx context.Context) {
	if !m.supported {
		return
	}
	tick := m.opts.AutoTick
	if tick <= 0 {
		tick = defaultAutoTick
	}
	m.AutoTick(ctx)
	ticker := time.NewTicker(tick)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			m.AutoTick(ctx)
		}
	}
}

// EnsurePrivateDir creates/verifies a private directory owned by the current
// effective user (root for the daemon) with no group/other permissions.
func ensurePrivateDir(dir string) error {
	dir = filepath.Clean(dir)
	if dir == "" || dir == "." || dir == "/" {
		return fmt.Errorf("invalid staging directory")
	}
	info, err := os.Lstat(dir)
	if os.IsNotExist(err) {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return err
		}
		info, err = os.Lstat(dir)
	}
	if err != nil {
		return err
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("staging directory must not be a symlink")
	}
	if !info.IsDir() {
		return fmt.Errorf("staging path is not a directory")
	}
	uid, ok := fileOwnerUID(info)
	if !ok {
		return fmt.Errorf("cannot determine staging directory owner")
	}
	if uid != uint32(os.Geteuid()) {
		return fmt.Errorf("staging directory is owned by another user")
	}
	if info.Mode().Perm()&0o077 != 0 {
		return fmt.Errorf("staging directory permissions are too broad")
	}
	return nil
}

func createPrivateTemp(dir string) (*os.File, string, error) {
	for i := 0; i < 8; i++ {
		var b [12]byte
		if _, err := rand.Read(b[:]); err != nil {
			return nil, "", err
		}
		name := filepath.Join(dir, ".download-"+hex.EncodeToString(b[:])+".tmp")
		f, err := os.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_EXCL|osNoFollow, 0o600)
		if err == nil {
			return f, name, nil
		}
		if !os.IsExist(err) {
			return nil, "", err
		}
	}
	return nil, "", fmt.Errorf("could not allocate unique staging file")
}
