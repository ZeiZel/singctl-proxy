package app

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"singctl/internal/core"
	"singctl/internal/profile"
	"singctl/internal/routing"
	"singctl/internal/sysproxy"
)

type fakeRoutingFetcher struct {
	mu    sync.Mutex
	body  map[string][]byte
	err   map[string]error
	calls map[string]int
	maxes map[string]int64
}

func newFakeRoutingFetcher(t *testing.T) *fakeRoutingFetcher {
	t.Helper()
	read := func(name string) []byte {
		data, err := os.ReadFile(filepath.Join("..", "routing", "testdata", name))
		if err != nil {
			t.Fatalf("read fixture %s: %v", name, err)
		}
		return data
	}
	profileBytes := read("happ_default.json")
	var p routing.Profile
	if err := json.Unmarshal(profileBytes, &p); err != nil {
		t.Fatal(err)
	}
	return &fakeRoutingFetcher{
		body: map[string][]byte{
			routing.PresetURL:            profileBytes,
			"https://example.com/p.json": profileBytes,
			p.GeositeURL:                 read("geosite_small.dat"),
			p.GeoIPURL:                   read("geoip_small.dat"),
		},
		err:   map[string]error{},
		calls: map[string]int{},
		maxes: map[string]int64{},
	}
}

func (f *fakeRoutingFetcher) setBody(url string, body []byte) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.body[url] = append([]byte(nil), body...)
	delete(f.err, url)
}

func (f *fakeRoutingFetcher) setError(url string, err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.err[url] = err
}

func (f *fakeRoutingFetcher) Fetch(_ context.Context, url string, maxBytes int64) ([]byte, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls[url]++
	f.maxes[url] = maxBytes
	if err := f.err[url]; err != nil {
		return nil, err
	}
	body, ok := f.body[url]
	if !ok {
		return nil, errors.New("fakeRoutingFetcher: no response for " + url)
	}
	return append([]byte(nil), body...), nil
}

func (f *fakeRoutingFetcher) callCount(url string) int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.calls[url]
}

type routingHarness struct {
	e       *Executor
	ff      *core.FakeFactory
	notes   chan any
	fetcher *fakeRoutingFetcher
	store   *profile.Store
	home    string
	now     time.Time
	nowMu   sync.Mutex
}

func newRoutingHarness(t *testing.T) *routingHarness {
	t.Helper()
	h := &routingHarness{
		ff:      core.NewFakeFactory(),
		notes:   make(chan any, 64),
		fetcher: newFakeRoutingFetcher(t),
		now:     time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC),
	}
	h.e = NewExecutor(h.ff.Factory(), testRegistry, fakeProber{}, fakeRoutes{}, h.notes)
	h.home = t.TempDir()
	h.store = profile.NewStore(profile.OSFS{}, h.home, os.Getuid(), os.Getgid())
	h.e.SetRoutingDeps(h.fetcher, h.store)
	h.e.routingNow = func() time.Time {
		h.nowMu.Lock()
		defer h.nowMu.Unlock()
		return h.now
	}
	t.Cleanup(func() { h.e.CloseLog() })
	return h
}

func (h *routingHarness) setNow(t time.Time) {
	h.nowMu.Lock()
	h.now = t
	h.nowMu.Unlock()
}

func latestConfig(t *testing.T, ff *core.FakeFactory, label string) string {
	t.Helper()
	cores := ff.BuiltFor(label)
	if len(cores) == 0 {
		t.Fatalf("no %q core was built", label)
	}
	return string(cores[len(cores)-1].Config)
}

func TestImportRoutingPresetAppliesRealProxyAndVPNConfigsAndPAC(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	// Attach the fake system-proxy network so the PAC overlay can be observed.
	net := &lifecycleNetwork{}
	h.e.sysProxy = sysproxy.NewManager(net)
	h.e.sysProxyBuilt = true
	t.Cleanup(func() { _ = h.e.sysProxy.Close() })
	if err := h.e.SysProxySet(sysproxy.DefaultConfig()); err != nil {
		t.Fatal(err)
	}
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.BypassPlainHostnames = false
	if err := h.e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}

	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatalf("ImportRouting: %v", err)
	}
	status := h.e.RoutingStatus()
	if !status.Active || !status.Fresh || status.Name != routing.PresetName ||
		status.SourceKind != "preset" || status.Source != routing.PresetURL ||
		status.DomainStrategy != "IPIfNonMatch" || status.RouteOrder != "block-proxy-direct" ||
		status.DefaultOutbound != "proxy" || status.SnapshotID == "" {
		t.Fatalf("status after import = %+v", status)
	}
	if status.Summary.GeositeGroups != 20 || status.Summary.GeoIPGroups != 2 || status.Summary.RuleSets != 22 ||
		status.Summary.DirectSites != 12 || status.Summary.ProxySites != 5 || status.Summary.BlockSites != 3 {
		t.Fatalf("status summary = %+v", status.Summary)
	}
	if got := h.fetcher.callCount(routing.PresetURL); got != 1 {
		t.Fatalf("profile fetch calls = %d", got)
	}
	for _, url := range []string{routing.PresetURL} {
		if h.fetcher.maxes[url] != routing.MaxProfileBytes {
			t.Errorf("max profile fetch bytes = %d", h.fetcher.maxes[url])
		}
	}
	// Persisted state + last good snapshot exist and load.
	persisted, err := h.store.LoadRoutingState()
	if err != nil || persisted == nil || persisted.SnapshotID != status.SnapshotID {
		t.Fatalf("persisted state = (%+v,%v)", persisted, err)
	}
	snap, err := h.store.LoadRoutingSnapshot(persisted.SnapshotID)
	if err != nil || len(snap.Compiled.RuleSets) != 22 {
		t.Fatalf("persisted snapshot = (%+v,%v)", snap, err)
	}

	// Proxy mode config includes the full profile + DNS pins + final proxy.
	if err := h.e.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy: %v", err)
	}
	proxyCfg := latestConfig(t, h.ff, "proxy")
	for _, want := range []string{
		`"rule_set"`, `"geosite-category-ads"`, `"geosite-youtube"`, `"geoip-direct"`,
		`"routing-hosts"`, `"lkfl2.nalog.ru"`, `"213.24.64.175"`, `"action": "resolve"`,
		`"final": "proxy"`, `"geosite-win-spy"`, `"block"`,
	} {
		if !strings.Contains(proxyCfg, want) {
			t.Errorf("proxy config missing %q\n%s", want, proxyCfg)
		}
	}
	// VPN forwarder config also contains routing rules, DNS pins and block.
	if err := h.e.EnableVPN(ctx); err != nil {
		t.Fatalf("EnableVPN: %v", err)
	}
	fwdCfg := latestConfig(t, h.ff, "forwarder")
	for _, want := range []string{
		`"rule_set"`, `"geosite-youtube"`, `"routing-hosts"`, `"lknpd.nalog.ru"`,
		`"action": "resolve"`, `"final": "socks-out"`, `"type": "block"`, `"geosite-torrent"`,
	} {
		if !strings.Contains(fwdCfg, want) {
			t.Errorf("forwarder config missing %q\n%s", want, fwdCfg)
		}
	}
	// PAC carries domain overrides before direct wildcard, includes profile
	// direct domains, keeps direct rules for other matches and has no GeoIP.
	if !net.state.AutoProxyEnabled || net.state.AutoProxyURL == "" {
		t.Fatalf("PAC not enabled: %+v", net.state)
	}
	if len(net.state.BypassDomains) != 0 {
		t.Fatalf("OS bypass list must be empty with routing overlay active: %v", net.state.BypassDomains)
	}
	resp, err := http.Get(net.state.AutoProxyURL)
	if err != nil {
		t.Fatalf("fetch PAC: %v", err)
	}
	bodyBytes, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	pac := string(bodyBytes)
	for _, want := range []string{"youtube.example", "win-spy.example", "category-ru.example", `shExpMatch(host, "*.ru")`, "return DIRECT;"} {
		if !strings.Contains(pac, want) {
			t.Errorf("served PAC missing %q\n%s", want, pac)
		}
	}
	overridePos := strings.Index(pac, `"youtube.example"`)
	directPos := strings.Index(pac, `"*.ru"`)
	if overridePos < 0 || directPos < 0 || overridePos > directPos {
		t.Errorf("routing override must precede direct wildcard in PAC (override=%d direct=%d)", overridePos, directPos)
	}
	if strings.Contains(pac, "1.52.1.194") || strings.Contains(pac, "geoip-direct") {
		t.Errorf("GeoIP leaked into PAC:\n%s", pac)
	}
}

func TestRoutingHappLinkAndHTTPSImport(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	raw, err := os.ReadFile(filepath.Join("..", "routing", "testdata", "happ_default.json"))
	if err != nil {
		t.Fatal(err)
	}
	link := "happ://routing/onadd/" + base64.RawURLEncoding.EncodeToString(raw)
	if err := h.e.ImportRouting(ctx, link); err != nil {
		t.Fatalf("ImportRouting(happ): %v", err)
	}
	status := h.e.RoutingStatus()
	if !status.Active || status.SourceKind != "happ" || status.Source != link {
		t.Fatalf("happ status = %+v", status)
	}
	if h.fetcher.callCount(routing.PresetURL) != 0 {
		t.Fatal("happ import unexpectedly fetched remote profile")
	}
	// Refresh uses the last-good snapshot's embedded profile, not a profile URL.
	if err := h.e.RefreshRouting(ctx); err != nil {
		t.Fatalf("RefreshRouting(happ): %v", err)
	}
	if h.fetcher.callCount(routing.PresetURL) != 0 {
		t.Fatal("happ refresh unexpectedly fetched remote profile")
	}
	// Similar HTTPS Happ profile URL import path.
	h2 := newRoutingHarness(t)
	if err := h2.e.ImportRouting(ctx, "https://example.com/p.json"); err != nil {
		t.Fatalf("ImportRouting(https): %v", err)
	}
	if st := h2.e.RoutingStatus(); !st.Active || st.SourceKind != "https" || st.Source != "https://example.com/p.json" {
		t.Fatalf("https status = %+v", st)
	}
}

func TestRoutingFailureRetainsWorkingSnapshotAndFreshness(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatal(err)
	}
	if err := h.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	good := h.e.RoutingStatus()
	t0 := h.now
	profileCalls := h.fetcher.callCount(routing.PresetURL)
	geoURL := "https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geosite@202612050717/release/geosite.dat"
	geoIPURL := "https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geoip@202612281116/release/geoip.dat"
	geoBefore := h.fetcher.callCount(geoURL)

	// Not due within 24h.
	h.setNow(t0.Add(23 * time.Hour))
	refreshed, err := h.e.RefreshRoutingIfDue(ctx)
	if refreshed || err != nil {
		t.Fatalf("RefreshRoutingIfDue at 23h = (%v,%v), want (false,nil)", refreshed, err)
	}
	if h.fetcher.callCount(routing.PresetURL) != profileCalls {
		t.Fatal("not-due refresh fetched network")
	}

	// Due at 24h, profile fetch fails: snapshot/config must remain the working
	// one; freshness and error are recorded.
	due := t0.Add(24 * time.Hour)
	h.setNow(due)
	h.fetcher.setError(routing.PresetURL, errors.New("upstream 503"))
	refreshed, err = h.e.RefreshRoutingIfDue(ctx)
	if !refreshed || err == nil || !strings.Contains(err.Error(), "upstream 503") {
		t.Fatalf("failed due refresh = (%v,%v)", refreshed, err)
	}
	failed := h.e.RoutingStatus()
	if !failed.Active || failed.SnapshotID != good.SnapshotID || !failed.LastSuccess.Equal(good.LastSuccess) ||
		failed.LastError == "" || !failed.LastAttempt.Equal(due) || failed.Fresh {
		t.Fatalf("status after failed refresh = %+v (good=%+v)", failed, good)
	}
	if !failed.NextRefresh.Equal(due.Add(24 * time.Hour)) {
		t.Fatalf("NextRefresh after failure = %v, want %v", failed.NextRefresh, due.Add(24*time.Hour))
	}
	persisted, err := h.store.LoadRoutingState()
	if err != nil || persisted.SnapshotID != good.SnapshotID || persisted.LastError == "" {
		t.Fatalf("persisted failed state = (%+v,%v)", persisted, err)
	}
	if _, err := h.store.LoadRoutingSnapshot(good.SnapshotID); err != nil {
		t.Fatalf("last good snapshot disappeared after failure: %v", err)
	}
	if got := h.e.routingConfig(); got == nil || got.Name != routing.PresetName {
		t.Fatalf("in-memory compiled routing lost after failure")
	}
	if got := latestConfig(t, h.ff, "proxy"); !strings.Contains(got, "geosite-youtube") {
		t.Fatal("routing config lost after failure")
	}

	// Backoff: not due again until next daily slot; then geodata failure also
	// retains the last good snapshot.
	h.setNow(due.Add(time.Hour))
	if refreshed, _ := h.e.RefreshRoutingIfDue(ctx); refreshed {
		t.Fatal("retried before next daily slot")
	}
	nextSlot := due.Add(24 * time.Hour)
	h.setNow(nextSlot)
	geoBody := append([]byte(nil), h.fetcher.body[geoURL]...)
	h.fetcher.setBody(routing.PresetURL, h.fetcher.body[routing.PresetURL]) // profile works again
	h.fetcher.setError(geoURL, errors.New("geosite 503"))
	if err := h.e.RefreshRouting(ctx); err == nil || !strings.Contains(err.Error(), "geosite.dat") {
		t.Fatalf("geodata failure = %v", err)
	}
	if st := h.e.RoutingStatus(); st.SnapshotID != good.SnapshotID || st.LastError == "" || h.fetcher.callCount(geoIPURL) != 1 {
		t.Fatalf("geodata failure changed snapshot or fetched geoip: %+v calls=%d", st, h.fetcher.callCount(geoIPURL))
	}

	// Successful refresh switches to a new snapshot, clears error, prunes old.
	h.fetcher.setBody(geoURL, geoBody)
	h.setNow(nextSlot.Add(time.Hour))
	if err := h.e.RefreshRouting(ctx); err != nil {
		t.Fatalf("successful refresh: %v", err)
	}
	okStatus := h.e.RoutingStatus()
	if !okStatus.Active || !okStatus.Fresh || okStatus.LastError != "" || okStatus.SnapshotID == good.SnapshotID ||
		!okStatus.LastSuccess.Equal(nextSlot.Add(time.Hour)) {
		t.Fatalf("status after successful refresh = %+v", okStatus)
	}
	if h.fetcher.callCount(geoURL) != geoBefore+2 {
		t.Fatalf("geosite fetch calls = %d, want %d", h.fetcher.callCount(geoURL), geoBefore+2)
	}
	if _, err := h.store.LoadRoutingSnapshot(good.SnapshotID); err == nil {
		t.Fatal("old snapshot was not pruned after successful refresh")
	}
	if _, err := h.store.LoadRoutingSnapshot(okStatus.SnapshotID); err != nil {
		t.Fatalf("new snapshot missing: %v", err)
	}
}

func TestRoutingInvalidImportLeavesPreviousProfileIntact(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	// Invalid initial import leaves routing inactive.
	if err := h.e.ImportRouting(ctx, "https://127.0.0.1/p.json"); err == nil {
		t.Fatal("local URL import succeeded")
	}
	if st := h.e.RoutingStatus(); st.Active || st.SnapshotID != "" {
		t.Fatalf("failed initial import activated profile: %+v", st)
	}
	if state, err := h.store.LoadRoutingState(); err != nil || state != nil {
		t.Fatalf("failed initial import persisted state: (%v,%v)", state, err)
	}
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatal(err)
	}
	good := h.e.RoutingStatus()
	// Malformed profile from a valid-looking HTTPS source must not replace it.
	h.fetcher.setBody("https://example.com/p.json", []byte(`{"GlobalProxy":"false"}`))
	if err := h.e.ImportRouting(ctx, "https://example.com/p.json"); err == nil {
		t.Fatal("invalid profile import succeeded")
	}
	after := h.e.RoutingStatus()
	if !after.Active || after.SnapshotID != good.SnapshotID || after.SourceKind != "preset" {
		t.Fatalf("failed re-import changed active profile: %+v", after)
	}
	persisted, err := h.store.LoadRoutingState()
	if err != nil || persisted.SnapshotID != good.SnapshotID {
		t.Fatalf("failed re-import changed persisted pointer: (%+v,%v)", persisted, err)
	}
}

func TestRoutingRestoreAndRemove(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatal(err)
	}
	state, err := h.store.LoadRoutingState()
	if err != nil || state == nil {
		t.Fatal(err)
	}
	snapshot, err := h.store.LoadRoutingSnapshot(state.SnapshotID)
	if err != nil {
		t.Fatal(err)
	}
	// New daemon executor restores state + snapshot from disk.
	h2 := newRoutingHarness(t)
	h2.store = h.store
	h2.e.SetRoutingDeps(h2.fetcher, h.store)
	h2.e.RestoreRouting(state, snapshot)
	if st := h2.e.RoutingStatus(); !st.Active || st.SnapshotID != state.SnapshotID || !st.Fresh {
		t.Fatalf("restored status = %+v", st)
	}
	if err := h2.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := h2.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if cfg := latestConfig(t, h2.ff, "proxy"); !strings.Contains(cfg, `"geosite-youtube"`) || !strings.Contains(cfg, `"routing-hosts"`) {
		t.Fatalf("restored config lacks routing:\n%s", cfg)
	}
	if err := h2.e.RemoveRouting(ctx); err != nil {
		t.Fatalf("RemoveRouting: %v", err)
	}
	if st := h2.e.RoutingStatus(); st.Active || st.SnapshotID != "" {
		t.Fatalf("status after remove = %+v", st)
	}
	if state, err := h.store.LoadRoutingState(); err != nil || state != nil {
		t.Fatalf("state after remove = (%+v,%v)", state, err)
	}
	if _, err := h.store.LoadRoutingSnapshot(snapshot.ID); err == nil {
		t.Fatal("snapshot after remove still loads")
	}
	cleaned := latestConfig(t, h2.ff, "proxy")
	if strings.Contains(cleaned, `"geosite-youtube"`) || strings.Contains(cleaned, `"routing-hosts"`) || strings.Contains(cleaned, `"rule_set"`) {
		t.Fatalf("config after remove still contains routing:\n%s", cleaned)
	}
	if err := h2.e.RemoveRouting(ctx); err == nil {
		t.Fatal("removing inactive routing succeeded")
	}
}
