package app

import (
	"context"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	"singctl/internal/core"
	"singctl/internal/firewall"
	"singctl/internal/routing"
	"singctl/internal/sysproxy"
)

func readRoutingFixture(t *testing.T, name string) []byte {
	t.Helper()
	data, err := os.ReadFile(filepath.Join("..", "routing", "testdata", name))
	if err != nil {
		t.Fatalf("read fixture %s: %v", name, err)
	}
	return data
}

// profileWithDirectMarker returns the preset profile with one synthetic direct
// domain inserted so a test can tell old vs candidate configs apart.
func profileWithDirectMarker(t *testing.T, marker string) []byte {
	t.Helper()
	raw := string(readRoutingFixture(t, "happ_default.json"))
	old := `"geosite:whitelist",`
	if !strings.Contains(raw, old) {
		t.Fatal("fixture lost whitelist entry")
	}
	return []byte(strings.Replace(raw, old, old+` "`+marker+`",`, 1))
}

func routingSnapshotCount(t *testing.T, home string) int {
	t.Helper()
	entries, err := os.ReadDir(filepath.Join(home, ".config", "singctl", "routing", "snapshots"))
	if err != nil {
		if os.IsNotExist(err) {
			return 0
		}
		t.Fatal(err)
	}
	n := 0
	for _, entry := range entries {
		if entry.IsDir() && !strings.HasPrefix(entry.Name(), ".tmp-") {
			n++
		}
	}
	return n
}

type conditionalFailFactory struct {
	ff        *core.FakeFactory
	mu        sync.Mutex
	remaining int
	failWhen  func(label string, cfg []byte) bool
}

func (f *conditionalFailFactory) Factory() core.Factory {
	inner := f.ff.Factory()
	return func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		f.mu.Lock()
		fail := f.remaining > 0 && f.failWhen != nil && f.failWhen(label, cfg)
		if fail {
			f.remaining--
		}
		f.mu.Unlock()
		if fail {
			return nil, errors.New("injected core build failure")
		}
		return inner(ctx, label, cfg)
	}
}

type failNextPACPersistence struct {
	routing.Persistence
	mu             sync.Mutex
	failNextState  int
	failNextRemove int
}

func (p *failNextPACPersistence) SaveRoutingState(s routing.State) error {
	p.mu.Lock()
	if p.failNextState > 0 {
		p.failNextState--
		p.mu.Unlock()
		return errors.New("injected state save failure")
	}
	p.mu.Unlock()
	return p.Persistence.SaveRoutingState(s)
}

func (p *failNextPACPersistence) RemoveRouting() error {
	p.mu.Lock()
	if p.failNextRemove > 0 {
		p.failNextRemove--
		p.mu.Unlock()
		return errors.New("injected state removal failure")
	}
	p.mu.Unlock()
	return p.Persistence.RemoveRouting()
}

type failNextPACNetwork struct {
	*lifecycleNetwork
	mu       sync.Mutex
	failNext bool
}

func (n *failNextPACNetwork) failOnce() {
	n.mu.Lock()
	n.failNext = true
	n.mu.Unlock()
}

func (n *failNextPACNetwork) SetAutoProxyURL(service, url string) error {
	n.mu.Lock()
	if n.failNext {
		n.failNext = false
		n.mu.Unlock()
		return errors.New("injected SetAutoProxyURL failure")
	}
	n.mu.Unlock()
	return n.lifecycleNetwork.SetAutoProxyURL(service, url)
}

func fetchPACBody(t *testing.T, url string) string {
	t.Helper()
	resp, err := http.Get(url)
	if err != nil {
		t.Fatalf("GET PAC: %v", err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	return string(body)
}

func attachPACNetwork(t *testing.T, h *routingHarness, net sysproxy.NetworkSetup) *sysproxy.Manager {
	t.Helper()
	mgr := sysproxy.NewManager(net)
	h.e.sysProxy = mgr
	h.e.sysProxyBuilt = true
	t.Cleanup(func() { _ = mgr.Close() })
	return mgr
}

func TestImportRoutingTransactionalFailuresRestoreEverything(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	net := &failNextPACNetwork{lifecycleNetwork: &lifecycleNetwork{}}
	attachPACNetwork(t, h, net)
	if err := h.e.SysProxySet(sysproxy.DefaultConfig()); err != nil {
		t.Fatal(err)
	}
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.Direct = []string{"*.ru"}
	if err := h.e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatalf("initial import: %v", err)
	}
	if err := h.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	good := h.e.RoutingStatus()
	goodState, err := h.store.LoadRoutingState()
	if err != nil || goodState == nil {
		t.Fatal(err)
	}
	goodStateRaw, _ := os.ReadFile(filepath.Join(h.home, ".config", "singctl", "routing", "state.json"))
	goodPAC := fetchPACBody(t, net.state.AutoProxyURL)
	if !strings.Contains(goodPAC, "youtube.example") {
		t.Fatalf("baseline PAC missing routing overrides")
	}

	// 1) PAC activation failure while replacing with a new profile.
	marker := "pac-fail-marker.example"
	h.fetcher.setBody("https://example.com/p.json", profileWithDirectMarker(t, marker))
	net.failOnce()
	err = h.e.ImportRouting(ctx, "https://example.com/p.json")
	if err == nil || !strings.Contains(err.Error(), "injected SetAutoProxyURL failure") {
		t.Fatalf("PAC-failure import error = %v", err)
	}
	assertOldRouting := func(phase string) {
		t.Helper()
		st := h.e.RoutingStatus()
		if !st.Active || st.SnapshotID != good.SnapshotID || st.SourceKind != "preset" || st.LastError != "" {
			t.Fatalf("%s: status = %+v, want old snapshot %+v", phase, st, good)
		}
		persisted, err := h.store.LoadRoutingState()
		if err != nil || persisted == nil || persisted.SnapshotID != good.SnapshotID {
			t.Fatalf("%s: persisted state = (%+v,%v), want snapshot %s", phase, persisted, err, good.SnapshotID)
		}
		nowRaw, _ := os.ReadFile(filepath.Join(h.home, ".config", "singctl", "routing", "state.json"))
		if string(nowRaw) != string(goodStateRaw) {
			t.Fatalf("%s: persisted state bytes changed on failed transaction", phase)
		}
		if _, err := h.store.LoadRoutingSnapshot(good.SnapshotID); err != nil {
			t.Fatalf("%s: last good snapshot lost: %v", phase, err)
		}
		if n := routingSnapshotCount(t, h.home); n != 1 {
			t.Fatalf("%s: snapshot dirs = %d, want 1 (candidate pruned)", phase, n)
		}
		if got := h.e.routingConfig(); got == nil || got.Name != routing.PresetName {
			t.Fatalf("%s: in-memory compiled routing lost", phase)
		}
		proxyCfg := latestConfig(t, h.ff, "proxy")
		if strings.Contains(proxyCfg, marker) {
			t.Fatalf("%s: runtime still built candidate routing marker %q", phase, marker)
		}
		if !strings.Contains(proxyCfg, "geosite-youtube") {
			t.Fatalf("%s: runtime config lost old routing", phase)
		}
		pac := fetchPACBody(t, net.state.AutoProxyURL)
		if strings.Contains(pac, marker) || !strings.Contains(pac, "youtube.example") {
			t.Fatalf("%s: PAC did not restore old overlay", phase)
		}
		if h.e.StateLabel() != "proxy" {
			t.Fatalf("%s: runtime mode = %s, want proxy", phase, h.e.StateLabel())
		}
	}
	assertOldRouting("PAC failure")

	// 2) Runtime activation failure (core construction for candidate config).
	factoryFail := &conditionalFailFactory{
		ff: h.ff, remaining: 1,
		failWhen: func(label string, cfg []byte) bool {
			return label == "proxy" && strings.Contains(string(cfg), marker)
		},
	}
	h.e.factory = factoryFail.Factory()
	net.mu.Lock()
	net.failNext = false
	net.mu.Unlock()
	if err := h.e.ImportRouting(ctx, "https://example.com/p.json"); err == nil || !strings.Contains(err.Error(), "injected core build failure") {
		t.Fatalf("runtime-failure import error = %v", err)
	}
	assertOldRouting("runtime failure")

	// 3) Commit failure after successful activation/runtime switch.
	persistence := &failNextPACPersistence{Persistence: h.store, failNextState: 1}
	h.e.SetRoutingDeps(h.fetcher, persistence)
	if err := h.e.ImportRouting(ctx, "https://example.com/p.json"); err == nil || !strings.Contains(err.Error(), "injected state save failure") {
		t.Fatalf("state-save-failure import error = %v", err)
	}
	assertOldRouting("state save failure")
}

func TestRefreshRoutingTransactionalFailuresAndRepeatedRefresh(t *testing.T) {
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
	geoURL := "https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geosite@202612050717/release/geosite.dat"
	geoBody := append([]byte(nil), h.fetcher.body[geoURL]...)

	factoryFail := &conditionalFailFactory{
		ff: h.ff, remaining: 0,
		failWhen: func(label string, cfg []byte) bool {
			return label == "proxy" && strings.Contains(string(cfg), "refresh-runtime-fail.example")
		},
	}
	h.e.factory = factoryFail.Factory()
	persistence := &failNextPACPersistence{Persistence: h.store}
	h.e.SetRoutingDeps(h.fetcher, persistence)

	marker := "refresh-runtime-fail.example"
	h.fetcher.setBody(routing.PresetURL, profileWithDirectMarker(t, marker))
	factoryFail.mu.Lock()
	factoryFail.remaining = 1
	factoryFail.mu.Unlock()
	if err := h.e.RefreshRouting(ctx); err == nil || !strings.Contains(err.Error(), "injected core build failure") {
		t.Fatalf("runtime-failure refresh error = %v", err)
	}
	assertRefreshOld := func(phase string) {
		t.Helper()
		st := h.e.RoutingStatus()
		if st.SnapshotID != good.SnapshotID || !st.LastAttempt.Equal(good.LastAttempt) || st.LastError != "" {
			t.Fatalf("%s: status = %+v, want untouched old state %+v", phase, st, good)
		}
		persisted, err := h.store.LoadRoutingState()
		if err != nil || persisted.SnapshotID != good.SnapshotID {
			t.Fatalf("%s: persisted = (%+v,%v)", phase, persisted, err)
		}
		if _, err := h.store.LoadRoutingSnapshot(good.SnapshotID); err != nil {
			t.Fatalf("%s: old snapshot lost: %v", phase, err)
		}
		if n := routingSnapshotCount(t, h.home); n != 1 {
			t.Fatalf("%s: snapshot dirs = %d, want 1", phase, n)
		}
		proxyCfg := latestConfig(t, h.ff, "proxy")
		if strings.Contains(proxyCfg, marker) || !strings.Contains(proxyCfg, "geosite-youtube") {
			t.Fatalf("%s: runtime config was not rolled back", phase)
		}
		if h.e.StateLabel() != "proxy" {
			t.Fatalf("%s: mode = %s, want proxy", phase, h.e.StateLabel())
		}
	}
	assertRefreshOld("runtime failure")

	// State commit failure after successful runtime reload.
	marker2 := "refresh-state-fail.example"
	h.fetcher.setBody(routing.PresetURL, profileWithDirectMarker(t, marker2))
	persistence.mu.Lock()
	persistence.failNextState = 1
	persistence.mu.Unlock()
	if err := h.e.RefreshRouting(ctx); err == nil || !strings.Contains(err.Error(), "injected state save failure") {
		t.Fatalf("state-save-failure refresh error = %v", err)
	}
	marker = marker2
	assertRefreshOld("state save failure")

	// Successful repeated refresh switches snapshots and prunes the old one.
	h.fetcher.setBody(routing.PresetURL, profileWithDirectMarker(t, marker2))
	if err := h.e.RefreshRouting(ctx); err != nil {
		t.Fatalf("successful refresh: %v", err)
	}
	first := h.e.RoutingStatus()
	if first.SnapshotID == good.SnapshotID || first.LastError != "" || first.SourceKind != "preset" {
		t.Fatalf("first successful refresh status = %+v", first)
	}
	if cfg := latestConfig(t, h.ff, "proxy"); !strings.Contains(cfg, marker2) {
		t.Fatal("first successful refresh runtime missing new marker")
	}
	if _, err := h.store.LoadRoutingSnapshot(good.SnapshotID); err == nil {
		t.Fatal("old snapshot survived successful refresh")
	}
	if n := routingSnapshotCount(t, h.home); n != 1 {
		t.Fatalf("snapshot dirs after first refresh = %d", n)
	}
	marker3 := "refresh-repeat-marker.example"
	h.fetcher.setBody(routing.PresetURL, profileWithDirectMarker(t, marker3))
	h.fetcher.setBody(geoURL, geoBody)
	if err := h.e.RefreshRouting(ctx); err != nil {
		t.Fatalf("repeated refresh: %v", err)
	}
	second := h.e.RoutingStatus()
	if second.SnapshotID == first.SnapshotID || !second.Active || second.LastError != "" {
		t.Fatalf("second successful refresh status = %+v", second)
	}
	if cfg := latestConfig(t, h.ff, "proxy"); !strings.Contains(cfg, marker3) || strings.Contains(cfg, marker2) {
		t.Fatal("repeated refresh runtime config not updated")
	}
	if _, err := h.store.LoadRoutingSnapshot(first.SnapshotID); err == nil {
		t.Fatal("previous refresh snapshot survived repeated refresh")
	}
	if n := routingSnapshotCount(t, h.home); n != 1 {
		t.Fatalf("snapshot dirs after repeated refresh = %d", n)
	}
}

func TestRemoveRoutingTransactionalFailuresRestoreEverything(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	net := &failNextPACNetwork{lifecycleNetwork: &lifecycleNetwork{}}
	attachPACNetwork(t, h, net)
	if err := h.e.SysProxySet(sysproxy.DefaultConfig()); err != nil {
		t.Fatal(err)
	}
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.Direct = []string{"*.ru"}
	if err := h.e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatal(err)
	}
	if err := h.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	good := h.e.RoutingStatus()
	goodState, err := h.store.LoadRoutingState()
	if err != nil || goodState == nil {
		t.Fatal(err)
	}
	goodPAC := fetchPACBody(t, net.state.AutoProxyURL)
	if !strings.Contains(goodPAC, "youtube.example") {
		t.Fatal("baseline PAC missing routing")
	}
	assertStillActive := func(phase string) {
		t.Helper()
		st := h.e.RoutingStatus()
		if !st.Active || st.SnapshotID != good.SnapshotID {
			t.Fatalf("%s: status = %+v, want active old %+v", phase, st, good)
		}
		persisted, err := h.store.LoadRoutingState()
		if err != nil || persisted == nil || persisted.SnapshotID != good.SnapshotID {
			t.Fatalf("%s: persisted state = (%+v,%v)", phase, persisted, err)
		}
		if _, err := h.store.LoadRoutingSnapshot(good.SnapshotID); err != nil {
			t.Fatalf("%s: snapshot lost: %v", phase, err)
		}
		if n := routingSnapshotCount(t, h.home); n != 1 {
			t.Fatalf("%s: snapshot dirs = %d", phase, n)
		}
		if got := h.e.routingConfig(); got == nil || got.Name != routing.PresetName {
			t.Fatalf("%s: in-memory routing lost", phase)
		}
		if proxyCfg := latestConfig(t, h.ff, "proxy"); !strings.Contains(proxyCfg, `"routing-hosts"`) {
			t.Fatalf("%s: runtime config is stale/missing routing", phase)
		}
		if h.e.StateLabel() != "proxy" {
			t.Fatalf("%s: mode = %s, want proxy", phase, h.e.StateLabel())
		}
		if pac := fetchPACBody(t, net.state.AutoProxyURL); !strings.Contains(pac, "youtube.example") {
			t.Fatalf("%s: PAC overlay not restored", phase)
		}
	}

	// Runtime activation failure while removing (candidate config has no routing).
	factoryFail := &conditionalFailFactory{
		ff: h.ff, remaining: 1,
		failWhen: func(label string, cfg []byte) bool {
			return label == "proxy" && !strings.Contains(string(cfg), `"routing-hosts"`)
		},
	}
	h.e.factory = factoryFail.Factory()
	if err := h.e.RemoveRouting(ctx); err == nil || !strings.Contains(err.Error(), "injected core build failure") {
		t.Fatalf("runtime-failure removal error = %v", err)
	}
	assertStillActive("runtime failure")

	// PAC deactivation failure while removing.
	net.failOnce()
	if err := h.e.RemoveRouting(ctx); err == nil || !strings.Contains(err.Error(), "injected SetAutoProxyURL failure") {
		t.Fatalf("PAC-failure removal error = %v", err)
	}
	assertStillActive("PAC failure")

	// Persistence removal failure after activation succeeded.
	persistence := &failNextPACPersistence{Persistence: h.store, failNextRemove: 1}
	h.e.SetRoutingDeps(h.fetcher, persistence)
	if err := h.e.RemoveRouting(ctx); err == nil || !strings.Contains(err.Error(), "injected state removal failure") {
		t.Fatalf("persistence-failure removal error = %v", err)
	}
	assertStillActive("persistence failure")

	// Final successful removal.
	h.e.SetRoutingDeps(h.fetcher, h.store)
	if err := h.e.RemoveRouting(ctx); err != nil {
		t.Fatalf("successful remove: %v", err)
	}
	if st := h.e.RoutingStatus(); st.Active || st.SnapshotID != "" {
		t.Fatalf("status after remove = %+v", st)
	}
	if state, err := h.store.LoadRoutingState(); err != nil || state != nil {
		t.Fatalf("state after remove = (%v,%v)", state, err)
	}
	if n := routingSnapshotCount(t, h.home); n != 0 {
		t.Fatalf("snapshot dirs after remove = %d", n)
	}
	if cfg := latestConfig(t, h.ff, "proxy"); strings.Contains(cfg, `"routing-hosts"`) || strings.Contains(cfg, `"rule_set"`) {
		t.Fatal("runtime config after remove still contains routing")
	}
	if pac := fetchPACBody(t, net.state.AutoProxyURL); strings.Contains(pac, "youtube.example") || strings.Contains(pac, "lkfl2.nalog.ru") {
		t.Fatal("PAC after remove still contains routing overrides")
	}
}

func TestRestoreRoutingBeforeInitialProxyBuildActuallyUsed(t *testing.T) {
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

	// Simulate daemon boot ordering: restore routing + firewall before LoadLink
	// builds the first proxy manager/config.
	h2 := newRoutingHarness(t)
	h2.store = h.store
	h2.e.SetRoutingDeps(h2.fetcher, h.store)
	h2.e.RestoreRouting(state, snapshot)
	h2.e.RestoreFirewallRules([]firewall.Rule{{ID: "fw", Action: firewall.ActionBlock, Domain: "boot-firewall.example"}})
	if len(h2.ff.BuiltFor("proxy")) != 0 {
		t.Fatal("proxy was built before initial LoadLink")
	}
	if err := h2.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := h2.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	cores := h2.ff.BuiltFor("proxy")
	if len(cores) != 1 {
		t.Fatalf("initial proxy builds = %d, want 1", len(cores))
	}
	cfg := string(cores[0].Config)
	for _, want := range []string{`"geosite-youtube"`, `"routing-hosts"`, `"boot-firewall.example"`, `"action": "resolve"`} {
		if !strings.Contains(cfg, want) {
			t.Fatalf("first proxy config did not use restored routing/firewall (missing %q):\n%s", want, cfg)
		}
	}
}

func TestPACFirewallDNSPinsAndRestartOwnership(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	// Explicit local firewall block on a profile-DIRECT domain and on another
	// *.ru host; both must reach the daemon before any PAC DIRECT rule.
	if _, err := h.e.FirewallAdd(ctx, firewall.Rule{ID: "fw-direct", Action: firewall.ActionBlock, Domain: "category-ru.example"}); err != nil {
		t.Fatal(err)
	}
	if _, err := h.e.FirewallAdd(ctx, firewall.Rule{ID: "fw-ru", Action: firewall.ActionBlock, Domain: "blocked.ru"}); err != nil {
		t.Fatal(err)
	}
	original := sysproxy.State{
		AutoProxyURL: "https://office.example/proxy.pac", AutoProxyEnabled: true,
		BypassDomains: []string{"*.office.example"},
	}
	net := &lifecycleNetwork{state: original}
	attachPACNetwork(t, h, net)
	if err := h.e.SysProxySet(sysproxy.DefaultConfig()); err != nil {
		t.Fatal(err)
	}
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.Direct = []string{"*.ru"}
	cfg.BypassPlainHostnames = false
	if err := h.e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatal(err)
	}
	if err := h.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if !net.state.AutoProxyEnabled || !strings.HasPrefix(net.state.AutoProxyURL, "http://127.0.0.1:") {
		t.Fatalf("singctl PAC not active: %+v", net.state)
	}
	if len(net.state.BypassDomains) != 0 {
		t.Fatalf("OS bypass list must be suppressed with firewall/routing overlay: %v", net.state.BypassDomains)
	}
	pac := fetchPACBody(t, net.state.AutoProxyURL)
	proxyBlock := strings.Index(pac, `var RPD = {`)
	directWildcard := strings.Index(pac, `shExpMatch(host, "*.ru")`)
	directOverlay := strings.Index(pac, `var RDD = {`)
	if proxyBlock < 0 || directWildcard < 0 || proxyBlock > directWildcard || proxyBlock > directOverlay {
		t.Fatalf("overlay proxy/firewall/pin checks must precede direct rules (proxy=%d wildcard=%d overlayDirect=%d):\n%s", proxyBlock, directWildcard, directOverlay, pac)
	}
	for _, want := range []string{
		`"blocked.ru": 1`, `"category-ru.example": 1`,
		`if (host === "lkfl2.nalog.ru") return PROXY;`,
		`if (host === "lknpd.nalog.ru") return PROXY;`,
	} {
		if !strings.Contains(pac, want) {
			t.Errorf("PAC missing firewall/DNS override %q\n%s", want, pac)
		}
	}
	if strings.Contains(pac, "1.52.1.194") || strings.Contains(pac, "geoip-direct") {
		t.Fatal("GeoIP leaked into PAC")
	}
	overlay := h.e.routingOverlay()
	effective := cfg
	effective.Overlay = &overlay
	for _, host := range []string{"blocked.ru", "category-ru.example", "lkfl2.nalog.ru", "lknpd.nalog.ru"} {
		if sysproxy.MatchesExcludeDirect(effective, host) {
			t.Errorf("PAC classified %q DIRECT, must be sent to daemon (firewall/pin)", host)
		}
	}
	for _, host := range []string{"other.ru", "whitelist.example"} {
		if !sysproxy.MatchesExcludeDirect(effective, host) {
			t.Errorf("PAC classified %q as PROXY, want DIRECT", host)
		}
	}
	// Daemon config itself must put firewall block before profile DIRECT.
	proxyCfg := latestConfig(t, h.ff, "proxy")
	fwPos := strings.Index(proxyCfg, `"category-ru.example"`)
	directRulePos := strings.Index(proxyCfg, `"geosite-category-ru"`)
	if fwPos < 0 || directRulePos < 0 || fwPos > directRulePos {
		t.Fatalf("firewall rule not ahead of profile direct in proxy config (fw=%d direct=%d):\n%s", fwPos, directRulePos, proxyCfg)
	}
	// Persist the sysproxy INI like the daemon does, then cleanly stop.
	persistedINI := h.e.SysProxyConfigINI()
	if err := h.store.SaveSysproxyConfig(persistedINI); err != nil {
		t.Fatal(err)
	}
	if err := h.e.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(net.state, original) {
		t.Fatalf("Stop did not restore prior PAC ownership: got %+v want %+v", net.state, original)
	}
	state, err := h.store.LoadRoutingState()
	if err != nil || state == nil {
		t.Fatal(err)
	}
	snapshot, err := h.store.LoadRoutingSnapshot(state.SnapshotID)
	if err != nil {
		t.Fatal(err)
	}

	// Restart simulation: restore routing/firewall order like main, restore the
	// persisted PAC while paused, then start proxy and reapply PAC with overlay.
	h2 := newRoutingHarness(t)
	h2.store = h.store
	h2.e.SetRoutingDeps(h2.fetcher, h.store)
	net2 := &lifecycleNetwork{state: original}
	mgr2 := sysproxy.NewManager(net2)
	h2.e.sysProxy = mgr2
	h2.e.sysProxyBuilt = true
	t.Cleanup(func() { _ = mgr2.Close() })
	h2.e.RestoreRouting(state, snapshot)
	h2.e.RestoreFirewallRules(h.e.FirewallList())
	h2.e.stageRoutingOverlay(mgr2)
	if err := h2.e.RestoreSysProxyConfig(persistedINI); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(net2.state, original) {
		t.Fatalf("paused restore touched system PAC before proxy start: %+v", net2.state)
	}
	if err := h2.e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := h2.e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if !net2.state.AutoProxyEnabled || net2.state.AutoProxyURL == original.AutoProxyURL {
		t.Fatalf("restart did not reapply singctl PAC: %+v", net2.state)
	}
	if len(net2.state.BypassDomains) != 0 {
		t.Fatalf("restart did not keep bypass list suppressed: %v", net2.state.BypassDomains)
	}
	pac2 := fetchPACBody(t, net2.state.AutoProxyURL)
	for _, want := range []string{`"blocked.ru": 1`, `"category-ru.example": 1`, `if (host === "lkfl2.nalog.ru") return PROXY;`} {
		if !strings.Contains(pac2, want) {
			t.Errorf("restarted PAC missing %q", want)
		}
	}
	firstCfg := string(h2.ff.BuiltFor("proxy")[0].Config)
	if !strings.Contains(firstCfg, `"geosite-youtube"`) || !strings.Contains(firstCfg, `"category-ru.example"`) {
		t.Fatalf("restart first proxy config missing restored routing/firewall")
	}
	if err := h2.e.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(net2.state, original) {
		t.Fatalf("restart Stop did not restore original PAC ownership: got %+v want %+v", net2.state, original)
	}
}

func TestFirewallConfigBuilderReadsCurrentRoutingPolicy(t *testing.T) {
	ctx := context.Background()
	h := newRoutingHarness(t)
	if err := h.e.ImportRouting(ctx, "preset"); err != nil {
		t.Fatal(err)
	}
	profiles, err := testRegistry.ParseAll([]string{validLink})
	if err != nil {
		t.Fatal(err)
	}
	builder := firewallConfigBuilder{
		owner: h.e, registry: testRegistry, profiles: profiles, firewall: h.e.FirewallList(),
	}
	first, err := builder.ProxyConfig("")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(first), "geosite-youtube") {
		t.Fatalf("initial builder config lacks routing:\n%s", first)
	}
	// Swap the executor's active routing memory without rebuilding the
	// builder: the same builder must read the current policy, never a stale
	// snapshot captured when the manager was constructed.
	marker := "dynamic-builder-marker.example"
	candidate, err := h.e.compileRouting(ctx, h.fetcher, profileWithDirectMarker(t, marker))
	if err != nil {
		t.Fatal(err)
	}
	h.e.setRoutingMemory(routingMemory{compiled: &candidate.Compiled, profile: candidate.ProfileJSON})
	second, err := builder.ProxyConfig("")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(second), marker) {
		t.Fatalf("builder used stale routing snapshot:\n%s", second)
	}
}
