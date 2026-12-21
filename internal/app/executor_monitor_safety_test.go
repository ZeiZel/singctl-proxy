package app

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"singctl/internal/clashapi"
	"singctl/internal/core"
	"singctl/internal/monitor"
	"singctl/internal/policy"
	"singctl/internal/runtime"
	"singctl/internal/sysproxy"
	"singctl/internal/types"
)

// safetyDetector is a scripted passive detector for real monitor.Run tests.
type safetyDetector struct {
	mu sync.Mutex
	ns types.NetState
}

func (d *safetyDetector) set(ns types.NetState) {
	d.mu.Lock()
	d.ns = ns
	d.mu.Unlock()
}

func (d *safetyDetector) Observe(context.Context) (types.NetState, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.ns, nil
}

type monitorPath struct {
	det      *safetyDetector
	out      chan monitor.Event
	observed chan struct{}
	trigger  chan struct{}
	cancel   context.CancelFunc
	done     chan error
}

func startMonitorPath(t *testing.T, e *Executor, threshold int, initial types.NetState) *monitorPath {
	t.Helper()
	det := &safetyDetector{}
	det.set(initial)
	out := make(chan monitor.Event, 16)
	observed := make(chan struct{}, 32)
	trigger := make(chan struct{}, 32)
	ctx, cancel := context.WithCancel(context.Background())
	mon := monitor.New(det, threshold, e.Mode, e.ProxyBoundToPhysical, out)
	mon.SetOnPoll(func(ns types.NetState) {
		e.OnPassiveObservation(ctx, ns)
		observed <- struct{}{}
	})
	done := make(chan error, 1)
	go func() { done <- mon.Run(ctx, nil, trigger) }()
	h := &monitorPath{det: det, out: out, observed: observed, trigger: trigger, cancel: cancel, done: done}
	t.Cleanup(func() {
		cancel()
		select {
		case <-done:
		case <-time.After(2 * time.Second):
			t.Log("monitor did not stop within bound")
		}
	})
	h.waitObserved(t) // initial poll
	return h
}

func (h *monitorPath) waitObserved(t *testing.T) {
	t.Helper()
	select {
	case <-h.observed:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for real monitor poll observation")
	}
}

func (h *monitorPath) poll(t *testing.T, ns types.NetState) {
	t.Helper()
	h.det.set(ns)
	h.trigger <- struct{}{}
	h.waitObserved(t)
}

func (h *monitorPath) nextEvent(t *testing.T) monitor.Event {
	t.Helper()
	select {
	case ev := <-h.out:
		return ev
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for monitor event")
		return monitor.Event{}
	}
}

func containsAction(ev monitor.Event, want policy.Action) bool {
	for _, a := range ev.Decision.Actions {
		if a == want {
			return true
		}
	}
	return false
}

func installLifecycleSysProxy(t *testing.T, e *Executor) (*lifecycleNetwork, *atomic.Bool) {
	t.Helper()
	n := &lifecycleNetwork{}
	e.sysProxy = sysproxy.NewManager(n)
	e.sysProxyBuilt = true
	t.Cleanup(func() { _ = e.sysProxy.Close() })
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.Service = "Wi-Fi"
	cfg.Host = "127.0.0.1"
	cfg.Port = 2080
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatalf("SysProxySet: %v", err)
	}
	if !n.state.AutoProxyEnabled {
		t.Fatal("precondition: PAC not active")
	}
	var pollCanceled atomic.Bool
	e.pollMu.Lock()
	e.pollCancel = func() { pollCanceled.Store(true) }
	e.pollMu.Unlock()
	return n, &pollCanceled
}

func watchdogCancel(e *Executor) context.CancelFunc {
	e.pollMu.Lock()
	defer e.pollMu.Unlock()
	return e.watchdogCancel
}

func TestExecutor_RealMonitorPath_ObservesOnceAndDropsStaleEvents(t *testing.T) {
	e, ff, now := setupLossExecutor(t)
	ctx := context.Background()
	*now = now.Add(5 * time.Second)
	own := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun7", IsOurs: true}},
		PhysicalIface: "en0",
	}
	h := startMonitorPath(t, e, 1, own)
	mgr := e.manager()

	// One missing-own poll + physical change produces a REAL monitor event.
	// Apply must not observe the same sample a second time: one missing poll
	// is not enough to confirm loss (LossConfirmations=2).
	missingPhys := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en6",
	}
	h.poll(t, missingPhys)
	ev := h.nextEvent(t)
	if !containsAction(ev, policy.ActRefreshProxy) {
		t.Fatalf("real monitor phys-change event actions = %v, want ActRefreshProxy", ev.Decision.Actions)
	}
	e.Apply(ctx, ev)
	if got := mgr.State(); got != runtime.StateVPN {
		t.Fatalf("one missing poll + Apply double-counted loss: state=%v, want vpn", got)
	}
	if !ff.BuiltFor("forwarder")[0].Running() {
		t.Fatal("forwarder closed on a single missing observation")
	}

	// Queue a real Cisco->VPN event, then let a newer passive observation
	// show Cisco gone + our tunnel present before Apply processes the old event.
	cisco := types.NetState{
		CiscoActive:   true,
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en6",
	}
	h.poll(t, cisco)
	stale := h.nextEvent(t)
	if !containsAction(stale, policy.ActFailClosed) || !containsAction(stale, policy.ActStopForwarder) {
		t.Fatalf("real monitor Cisco event actions = %v, want fail-closed+stop", stale.Decision.Actions)
	}
	fresh := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun7", IsOurs: true}},
		PhysicalIface: "en6",
	}
	h.poll(t, fresh)
	e.Apply(ctx, stale) // must be dropped as stale, not stop the fresh VPN
	if got := mgr.State(); got != runtime.StateVPN {
		t.Fatalf("stale Cisco event changed state to %v, want vpn", got)
	}
	if !ff.BuiltFor("forwarder")[0].Running() {
		t.Fatal("stale queued event stopped the active forwarder")
	}

	// Foreign tunnel only is still a missing-own observation; two fresh polls
	// confirm loss and fall back to proxy-only with a warning.
	foreignOnly := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en6",
	}
	h.poll(t, foreignOnly)
	if got := mgr.State(); got != runtime.StateVPN {
		t.Fatalf("first missing-own poll after stale drop changed state to %v", got)
	}
	h.poll(t, foreignOnly)
	if got := mgr.State(); got != runtime.StateProxyOnly {
		t.Fatalf("confirmed real-monitor loss state = %v, want proxy-only", got)
	}
	if e.Warning() == "" || e.ProtectionActive() {
		t.Fatalf("loss warning=%q protection=%v", e.Warning(), e.ProtectionActive())
	}
	if ff.BuiltFor("forwarder")[0].Running() {
		t.Fatal("lost forwarder still running after confirmed loss")
	}
}

func TestExecutor_RealMonitorPath_BlockerLossNoFallbackAndRetry(t *testing.T) {
	requireFailClosedSupported(t)
	e, ff, now := setupLossExecutor(t)
	ctx := context.Background()
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	n, pollCanceled := installLifecycleSysProxy(t, e)
	*now = now.Add(5 * time.Second)
	own := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun7", IsOurs: true}},
		PhysicalIface: "en0",
	}
	h := startMonitorPath(t, e, 1, own)
	mgr := e.manager()
	missing := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en0",
	}

	h.poll(t, missing)
	if mgr.State() != runtime.StateVPN || mgr.ProtectionActive() {
		t.Fatalf("single missing poll state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	if !n.state.AutoProxyEnabled {
		t.Fatal("PAC was suspended before loss confirmation")
	}
	h.poll(t, missing)
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("after confirmed loss state=%v protection=%v, want protecting", mgr.State(), mgr.ProtectionActive())
	}
	w := e.Warning()
	if !strings.Contains(w, "best-effort") || !strings.Contains(w, "Only packets reaching it are rejected") ||
		!strings.Contains(w, "no all-traffic/DNS guarantee") || !strings.Contains(w, "no protection if singctl stops") {
		t.Fatalf("protecting warning is not accurate/actionable: %q", w)
	}
	if got := len(ff.BuiltFor("blocking")); got != 1 || !ff.BuiltFor("blocking")[0].Running() {
		t.Fatalf("blocking cores = %d, want one running", got)
	}
	blocker := ff.BuiltFor("blocking")[0]
	proxyCount := len(ff.BuiltFor("proxy"))
	if n.state.AutoProxyEnabled {
		t.Fatal("PAC still active after confirmed proxy loss/protection activation")
	}
	if st := e.SysProxyStatus(); st.SavedMode != sysproxy.ModeExclude || st.PACServerUp {
		t.Fatalf("sysproxy status after protection = %+v, want suspended with saved exclude", st)
	}
	if !pollCanceled.Load() {
		t.Fatal("Clash poller was not stopped after protection activation")
	}
	if watchdogCancel(e) != nil {
		t.Fatal("watchdog was not stopped after protection activation")
	}

	// Emergency TUN itself disappears (foreign tunnel remains): one missing
	// observation is not enough; two fresh observations confirm and close it.
	h.poll(t, missing)
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("single missing blocker poll changed state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	h.poll(t, missing)
	if mgr.State() != runtime.StateVPNLost || mgr.ProtectionActive() {
		t.Fatalf("blocker loss state=%v protection=%v, want vpn-lost/unprotected", mgr.State(), mgr.ProtectionActive())
	}
	if blocker.Running() {
		t.Fatal("lost emergency blocking core still running")
	}
	if w := e.Warning(); !strings.Contains(w, "Emergency blocking TUN disappeared") || !strings.Contains(w, "NOT protected") {
		t.Fatalf("blocker loss warning = %q", w)
	}
	if got := len(ff.BuiltFor("proxy")); got != proxyCount {
		t.Fatalf("blocker loss created ordinary proxy fallback: proxy cores %d -> %d", proxyCount, got)
	}
	for _, c := range ff.BuiltFor("proxy") {
		if c.Running() {
			t.Fatal("ordinary proxy running after blocker loss (must not fallback)")
		}
	}
	blockingCount := len(ff.BuiltFor("blocking"))

	// Further missing observations never recreate the blocker or fallback.
	h.poll(t, missing)
	h.poll(t, missing)
	if mgr.State() != runtime.StateVPNLost || len(ff.BuiltFor("blocking")) != blockingCount ||
		len(ff.BuiltFor("proxy")) != proxyCount {
		t.Fatalf("unprotected state churned: state=%v blocking=%d proxy=%d",
			mgr.State(), len(ff.BuiltFor("blocking")), len(ff.BuiltFor("proxy")))
	}

	// A stale/refresh event must not reactivate a proxy/poller in VPNLost.
	e.Apply(ctx, monitor.Event{NetState: missing, Decision: policy.DecisionResult{Actions: []policy.Action{policy.ActRefreshProxy}}})
	if mgr.State() != runtime.StateVPNLost || len(ff.BuiltFor("proxy")) != proxyCount || watchdogCancel(e) != nil {
		t.Fatalf("refresh event reactivated unprotected state: state=%v proxy=%d", mgr.State(), len(ff.BuiltFor("proxy")))
	}

	// Explicit retry resumes a fresh VPN and restores the saved desired PAC.
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("explicit retry after blocker loss: %v", err)
	}
	if mgr.State() != runtime.StateVPN || e.Warning() != "" || mgr.ProtectionActive() {
		t.Fatalf("after retry state=%v warning=%q protection=%v", mgr.State(), e.Warning(), mgr.ProtectionActive())
	}
	if !n.state.AutoProxyEnabled || !e.SysProxyStatus().PACServerUp || e.SysProxyStatus().SavedMode != sysproxy.ModeExclude {
		t.Fatalf("retry did not restore saved PAC: state=%+v status=%+v", n.state, e.SysProxyStatus())
	}
	if watchdogCancel(e) == nil {
		t.Fatal("retry did not restart watchdog")
	}
}

func TestExecutor_RealMonitorPath_CiscoObservationYieldsBlockerWithoutEvent(t *testing.T) {
	requireFailClosedSupported(t)
	e, ff, now := setupLossExecutor(t)
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	n, pollCanceled := installLifecycleSysProxy(t, e)
	*now = now.Add(5 * time.Second)
	own := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun7", IsOurs: true}},
		PhysicalIface: "en0",
	}
	// Production monitor debounce threshold is 2; use the same real monitor
	// with threshold 1 for deterministic event-free Cisco observation checks.
	h := startMonitorPath(t, e, 1, own)
	mgr := e.manager()
	missing := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en0",
	}
	h.poll(t, missing)
	h.poll(t, missing)
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("precondition protecting state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	blocker := ff.BuiltFor("blocking")[len(ff.BuiltFor("blocking"))-1]
	proxyCount := len(ff.BuiltFor("proxy"))
	if len(h.out) != 0 {
		t.Fatalf("unexpected monitor event before Cisco observation: %d", len(h.out))
	}
	cisco := types.NetState{
		CiscoActive: true, CiscoOwnsDefault: true, DefaultRouteIface: "utun4", PhysicalIface: "en0",
		Tunnels: []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true, OwnsDefault: true}},
	}
	h.poll(t, cisco)
	// Second identical Cisco poll also proves the first poll completed without
	// emitting an actionable event to Apply.
	h.poll(t, cisco)
	if mgr.State() != runtime.StateStopped || mgr.ProtectionActive() {
		t.Fatalf("Cisco observation did not yield blocker: state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	if blocker.Running() {
		t.Fatal("blocking core still running after actual Cisco observation")
	}
	if w := e.Warning(); !strings.Contains(w, "Cisco is active") || !strings.Contains(w, "NOT protected") {
		t.Fatalf("Cisco yield warning = %q", w)
	}
	if n.state.AutoProxyEnabled || e.SysProxyStatus().SavedMode != sysproxy.ModeExclude || e.SysProxyStatus().PACServerUp {
		t.Fatalf("Cisco yield left PAC dead/active: state=%+v status=%+v", n.state, e.SysProxyStatus())
	}
	if !pollCanceled.Load() || watchdogCancel(e) != nil {
		t.Fatal("Cisco yield did not stop poller/watchdog")
	}
	if len(h.out) != 0 {
		t.Fatalf("Cisco observation while protecting emitted actionable event(s): %d", len(h.out))
	}
	for _, c := range ff.BuiltFor("proxy") {
		if c.Running() {
			t.Fatal("Cisco yield left ordinary proxy running/reactivated")
		}
	}
	if len(ff.BuiltFor("proxy")) != proxyCount || len(ff.BuiltFor("blocking")) != 1 {
		t.Fatal("Cisco yield recreated cores")
	}

	// Stale queued event must not reactivate anything while stopped.
	e.Apply(context.Background(), monitor.Event{NetState: cisco, Decision: policy.DecisionResult{Actions: []policy.Action{policy.ActRefreshProxy}}})
	if mgr.State() != runtime.StateStopped || len(ff.BuiltFor("proxy")) != proxyCount {
		t.Fatal("stale refresh reactivated cores after Cisco yield")
	}

	// Cisco disconnects -> explicit retry works and resumes the saved PAC.
	h.poll(t, own)
	if err := e.EnableVPN(context.Background()); err != nil {
		t.Fatalf("retry after Cisco disconnect: %v", err)
	}
	if mgr.State() != runtime.StateVPN || !n.state.AutoProxyEnabled || e.Warning() != "" {
		t.Fatalf("retry after Cisco yield failed: state=%v pac=%v warning=%q", mgr.State(), n.state.AutoProxyEnabled, e.Warning())
	}
}

func TestExecutor_RetryFailureAfterProtectionCleansUpAndWarns(t *testing.T) {
	requireFailClosedSupported(t)
	e, ff, now := setupLossExecutor(t)
	ctx := context.Background()
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	n, _ := installLifecycleSysProxy(t, e)
	*now = now.Add(5 * time.Second)
	own := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun7", IsOurs: true}},
		PhysicalIface: "en0",
	}
	h := startMonitorPath(t, e, 1, own)
	mgr := e.manager()
	missing := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en0",
	}
	h.poll(t, missing)
	h.poll(t, missing)
	if mgr.State() != runtime.StateProtecting {
		t.Fatalf("precondition state=%v, want protecting", mgr.State())
	}
	ff.NewErrOn["forwarder"] = errors.New("forwarder denied")
	if err := e.EnableVPN(ctx); err == nil || !strings.Contains(err.Error(), "forwarder denied") {
		t.Fatalf("retry failure error = %v", err)
	}
	if mgr.State() != runtime.StateVPNLost || e.StateLabel() != "vpn-lost" {
		t.Fatalf("retry failure state=%v label=%q, want vpn-lost", mgr.State(), e.StateLabel())
	}
	w := e.Warning()
	if !strings.Contains(w, "VPN retry failed") || !strings.Contains(w, "NOT protected") || !strings.Contains(w, "Retry VPN or switch Off") {
		t.Fatalf("retry failure warning = %q", w)
	}
	if mgr.ProtectionActive() {
		t.Fatal("retry failure still reports protection active")
	}
	for _, c := range ff.Built {
		if c.Running() {
			t.Fatalf("retry failure left unmanaged core running: %s", c.Label)
		}
	}
	if n.state.AutoProxyEnabled || e.SysProxyStatus().SavedMode != sysproxy.ModeExclude {
		t.Fatalf("retry failure lost/suspended PAC incorrectly: state=%+v status=%+v", n.state, e.SysProxyStatus())
	}
	delete(ff.NewErrOn, "forwarder")
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("retry after cleanup failed: %v", err)
	}
	if mgr.State() != runtime.StateVPN || e.Warning() != "" || !n.state.AutoProxyEnabled {
		t.Fatalf("successful retry state=%v warning=%q pac=%v", mgr.State(), e.Warning(), n.state.AutoProxyEnabled)
	}
}

func TestExecutor_RetryProxyFromProtectionAndStartProxyFailureCleanup(t *testing.T) {
	requireFailClosedSupported(t)
	e, ff, now := setupLossExecutor(t)
	ctx := context.Background()
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	n, _ := installLifecycleSysProxy(t, e)
	mgr := e.manager()
	own := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun7", IsOurs: true}},
		PhysicalIface: "en0",
	}
	missing := types.NetState{
		Tunnels:       []types.TunnelIface{{Name: "utun4", IsOurs: false, HasIPv4: true, NoARP: true}},
		PhysicalIface: "en0",
	}
	*now = now.Add(5 * time.Second)
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting {
		t.Fatalf("precondition state=%v, want protecting (own=%+v)", mgr.State(), own)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy from protection: %v", err)
	}
	if mgr.State() != runtime.StateProxyOnly || e.Warning() != "" || mgr.ProtectionActive() {
		t.Fatalf("EnableProxy retry state=%v warning=%q protection=%v", mgr.State(), e.Warning(), mgr.ProtectionActive())
	}
	if !n.state.AutoProxyEnabled || !e.SysProxyStatus().PACServerUp || watchdogCancel(e) == nil {
		t.Fatalf("EnableProxy retry did not restore PAC/poller state: pac=%v status=%+v", n.state.AutoProxyEnabled, e.SysProxyStatus())
	}
	for _, c := range ff.BuiltFor("blocking") {
		if c.Running() {
			t.Fatal("blocking core still running after EnableProxy retry")
		}
	}

	// Enter protection again, then fail a VPN retry at StartProxy (not only
	// StartForwarder) and verify no core/PAC remains live.
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("EnableVPN before second loss: %v", err)
	}
	*now = now.Add(5 * time.Second)
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting {
		t.Fatalf("second precondition state=%v, want protecting", mgr.State())
	}
	ff.NewErrOn["proxy"] = errors.New("proxy denied")
	if err := e.EnableVPN(ctx); err == nil || !strings.Contains(err.Error(), "proxy denied") {
		t.Fatalf("StartProxy retry failure = %v", err)
	}
	if mgr.State() != runtime.StateVPNLost || !strings.Contains(e.Warning(), "NOT protected") {
		t.Fatalf("StartProxy retry failure state=%v warning=%q", mgr.State(), e.Warning())
	}
	for _, c := range ff.Built {
		if c.Running() {
			t.Fatalf("StartProxy retry failure left running core: %s", c.Label)
		}
	}
	if n.state.AutoProxyEnabled || e.SysProxyStatus().SavedMode != sysproxy.ModeExclude {
		t.Fatalf("StartProxy retry failure PAC state wrong: %+v status=%+v", n.state, e.SysProxyStatus())
	}
	delete(ff.NewErrOn, "proxy")
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("retry after StartProxy failure: %v", err)
	}
	if mgr.State() != runtime.StateVPN || e.Warning() != "" {
		t.Fatalf("after retry state=%v warning=%q", mgr.State(), e.Warning())
	}
}

func TestExecutor_ConnectionsNeverProbesLostProtectingStoppingProxy(t *testing.T) {
	ctx := context.Background()
	var hits atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hits.Add(1)
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"downloadTotal":0,"uploadTotal":0,"connections":[]}`))
	}))
	defer srv.Close()
	addr := strings.TrimPrefix(srv.URL, "http://")

	// Sanity: an active proxy state does query the fake Clash API.
	e, _ := newExecutor()
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	e.SetClashAPI(addr, "")
	before := hits.Load()
	_ = e.Connections(ctx)
	if hits.Load() == before {
		t.Fatal("sanity: active proxy did not query Clash API")
	}
	if err := e.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	before = hits.Load()
	if got := e.Connections(ctx); got.State != clashapi.StateNoMode {
		t.Fatalf("stopped Connections state = %q, want no_mode", got.State)
	}
	if hits.Load() != before {
		t.Fatal("Connections probed stopped proxy")
	}

	if runtime.FailClosedSupported {
		ff := core.NewFakeFactory()
		e2 := NewExecutor(ff.Factory(), testRegistry, fakeProber{}, fakeRoutes{}, make(chan any, 32))
		if err := e2.LoadLink(ctx, validLink); err != nil {
			t.Fatal(err)
		}
		if err := e2.SetVPNFailClosed(true); err != nil {
			t.Fatal(err)
		}
		mgr := e2.manager()
		now := time.Unix(9500, 0)
		mgr.Clock = func() time.Time { return now }
		mgr.ForwarderStartupGrace = time.Second
		mgr.LossConfirmations = 2
		if err := e2.EnableVPN(ctx); err != nil {
			t.Fatal(err)
		}
		e2.SetClashAPI(addr, "")
		now = now.Add(4 * time.Second)
		missing := types.NetState{Tunnels: []types.TunnelIface{{Name: "utun4", IsOurs: false}}}
		e2.OnPassiveObservation(ctx, missing)
		e2.OnPassiveObservation(ctx, missing)
		if mgr.State() != runtime.StateProtecting {
			t.Fatalf("precondition state=%v want protecting", mgr.State())
		}
		before = hits.Load()
		if got := e2.Connections(ctx); got.State != clashapi.StateNoMode {
			t.Fatalf("protecting Connections state = %q, want no_mode", got.State)
		}
		if hits.Load() != before {
			t.Fatal("Connections probed protecting (closed) proxy")
		}
		e2.OnPassiveObservation(ctx, missing)
		e2.OnPassiveObservation(ctx, missing)
		if mgr.State() != runtime.StateVPNLost {
			t.Fatalf("precondition lost state=%v", mgr.State())
		}
		before = hits.Load()
		if got := e2.Connections(ctx); got.State != clashapi.StateNoMode {
			t.Fatalf("lost Connections state = %q, want no_mode", got.State)
		}
		if hits.Load() != before {
			t.Fatal("Connections probed lost proxy")
		}
	}

	// Stopping: hold forwarder Close open and ensure Connections never probes.
	gate := newGateCloseCore("forwarder")
	factory := func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "forwarder" {
			return gate, nil
		}
		return newGateCloseCore(label), nil
	}
	e3 := NewExecutor(factory, testRegistry, fakeProber{}, fakeRoutes{}, make(chan any, 32))
	if err := e3.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e3.EnableVPN(ctx); err != nil {
		t.Fatal(err)
	}
	e3.SetClashAPI(addr, "")
	gate.armed.Store(true)
	stopDone := make(chan error, 1)
	go func() { stopDone <- e3.Stop(ctx) }()
	select {
	case <-gate.closeStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("Stop did not start closing forwarder")
	}
	before = hits.Load()
	if got := e3.Connections(ctx); got.State != clashapi.StateNoMode {
		t.Fatalf("stopping Connections state = %q, want no_mode", got.State)
	}
	if hits.Load() != before {
		t.Fatal("Connections probed stopping (closing) proxy")
	}
	close(gate.closeRelease)
	select {
	case err := <-stopDone:
		if err != nil {
			t.Fatalf("Stop: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Stop did not finish")
	}
}
