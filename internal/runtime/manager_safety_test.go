package runtime

import (
	"context"
	"errors"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"singctl/internal/core"
)

type gatedCore struct {
	label string

	startOnce    sync.Once
	startStarted chan struct{}
	startRelease chan struct{}
	startErr     error

	closeOnce    sync.Once
	closeStarted chan struct{}
	closeRelease chan struct{}
	closeErr     error

	closeCalls atomic.Int32
	resetCalls atomic.Int32
	mu         sync.Mutex
	running    bool
}

func newGatedCore(label string) *gatedCore {
	return &gatedCore{
		label:        label,
		startStarted: make(chan struct{}),
		startRelease: make(chan struct{}),
		closeStarted: make(chan struct{}),
		closeRelease: make(chan struct{}),
	}
}

func (c *gatedCore) Start(ctx context.Context) error {
	c.startOnce.Do(func() { close(c.startStarted) })
	<-c.startRelease
	if c.startErr != nil {
		return c.startErr
	}
	c.mu.Lock()
	c.running = true
	c.mu.Unlock()
	return nil
}

func (c *gatedCore) ResetNetwork() { c.resetCalls.Add(1) }

func (c *gatedCore) Close() error {
	c.closeCalls.Add(1)
	c.closeOnce.Do(func() { close(c.closeStarted) })
	<-c.closeRelease
	c.mu.Lock()
	c.running = false
	c.mu.Unlock()
	return c.closeErr
}

func (c *gatedCore) Running() bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.running
}

func TestManager_ShutdownStoppingStateConcurrentAndRejectsStarts(t *testing.T) {
	gate := newGatedCore("proxy")
	ff := core.NewFakeFactory()
	factory := func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "proxy" {
			return gate, nil
		}
		return ff.Factory()(ctx, label, cfg)
	}
	m := NewManager(factory, &fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	ctx := context.Background()
	// Let the gated proxy start complete, then arm Close to block.
	close(gate.startRelease)
	if err := m.StartProxy(ctx); err != nil {
		t.Fatalf("StartProxy: %v", err)
	}

	firstDone := make(chan error, 1)
	go func() { firstDone <- m.Shutdown(ctx) }()
	select {
	case <-gate.closeStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("Shutdown did not start closing the proxy")
	}
	if got := m.State(); got != StateStopping {
		t.Fatalf("state during blocked Close = %v, want StateStopping", got)
	}
	if got := m.State().String(); got != "stopping" {
		t.Fatalf("StateStopping.String() = %q, want stopping", got)
	}
	if err := m.StartProxy(ctx); err == nil || !errors.Is(err, errManagerStopping) {
		t.Fatalf("StartProxy during stopping = %v, want manager-stopping error", err)
	}
	if err := m.StartForwarder(ctx); err == nil || !errors.Is(err, errManagerStopping) {
		t.Fatalf("StartForwarder during stopping = %v, want manager-stopping error", err)
	}

	secondDone := make(chan error, 1)
	go func() { secondDone <- m.Shutdown(ctx) }()
	select {
	case err := <-secondDone:
		t.Fatalf("concurrent Shutdown returned before first Close finished: %v", err)
	case <-time.After(30 * time.Millisecond):
	}
	if got := gate.closeCalls.Load(); got != 1 {
		t.Fatalf("Close called %d times while blocked, want 1 shared close", got)
	}
	close(gate.closeRelease)
	if err := <-firstDone; err != nil {
		t.Fatalf("first Shutdown: %v", err)
	}
	if err := <-secondDone; err != nil {
		t.Fatalf("second Shutdown: %v", err)
	}
	if got := m.State(); got != StateStopped {
		t.Fatalf("state after closes finish = %v, want stopped", got)
	}
	if got := gate.closeCalls.Load(); got != 1 {
		t.Fatalf("Close calls = %d, want 1", got)
	}
	// Recoverable after Shutdown: a fresh started core works.
	gate2 := &core.FakeCore{Label: "proxy"}
	m2 := NewManager(func(context.Context, string, []byte) (core.Core, error) { return gate2, nil },
		&fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	if err := m2.StartProxy(ctx); err != nil {
		t.Fatal(err)
	}
}

func TestManager_LateStartCannotCommitAfterShutdown(t *testing.T) {
	lateProxy := newGatedCore("proxy")
	lateFwd := newGatedCore("forwarder")
	ff := core.NewFakeFactory()
	var factory func(context.Context, string, []byte) (core.Core, error)
	factory = func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "proxy" {
			return lateProxy, nil
		}
		if label == "forwarder" {
			return lateFwd, nil
		}
		return ff.Factory()(ctx, label, cfg)
	}
	m := NewManager(factory, &fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	m.TransitionTimeout = 30 * time.Millisecond
	ctx := context.Background()

	// StartProxy times out while the core's Start is still blocked.
	if err := m.StartProxy(ctx); err == nil || !strings.Contains(err.Error(), "timed out") {
		t.Fatalf("StartProxy with blocked Start = %v, want timeout", err)
	}
	if err := m.Shutdown(ctx); err != nil {
		t.Fatalf("Shutdown: %v", err)
	}
	if got := m.State(); got != StateStopped {
		t.Fatalf("state after Shutdown = %v, want stopped", got)
	}
	// Now let the old Start finish; its commit must be rejected and its core closed.
	close(lateProxy.startRelease)
	deadline := time.Now().Add(2 * time.Second)
	for lateProxy.closeCalls.Load() == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	if got := lateProxy.closeCalls.Load(); got != 1 {
		t.Fatalf("superseded proxy core Close calls = %d, want 1", got)
	}
	if got := m.State(); got != StateStopped {
		t.Fatalf("late proxy commit changed state to %v, want stopped", got)
	}

	// Same invariant for a late forwarder Start after Shutdown.
	normal := &core.FakeCore{Label: "proxy"}
	m2 := NewManager(func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "proxy" {
			return normal, nil
		}
		if label == "forwarder" {
			return lateFwd, nil
		}
		return ff.Factory()(ctx, label, cfg)
	}, &fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	m2.TransitionTimeout = 30 * time.Millisecond
	if err := m2.StartProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if err := m2.StartForwarder(ctx); err == nil || !strings.Contains(err.Error(), "timed out") {
		t.Fatalf("StartForwarder with blocked Start = %v, want timeout", err)
	}
	// Rollback may have re-dialed proxy via normal fake; Shutdown still works.
	if err := m2.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	close(lateFwd.startRelease)
	deadline = time.Now().Add(2 * time.Second)
	for lateFwd.closeCalls.Load() == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	if got := lateFwd.closeCalls.Load(); got != 1 {
		t.Fatalf("superseded forwarder core Close calls = %d, want 1", got)
	}
	if got := m2.State(); got != StateStopped {
		t.Fatalf("late forwarder commit changed state to %v, want stopped", got)
	}
}

func newLossManager(t *testing.T, failBlocking bool) (*Manager, *core.FakeFactory, *fakeBuilder, *time.Time) {
	t.Helper()
	ff := core.NewFakeFactory()
	if failBlocking {
		ff.NewErrOn["blocking"] = errors.New("blocking tun failed")
	}
	b := &fakeBuilder{}
	m := NewManager(ff.Factory(), b, &fakeProber{iface: "en0"}, &fakeRoutes{})
	now := time.Unix(1000, 0)
	m.Clock = func() time.Time { return now }
	m.ForwarderStartupGrace = 3 * time.Second
	m.LossConfirmations = 2
	if err := m.StartProxy(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := m.StartForwarder(context.Background()); err != nil {
		t.Fatal(err)
	}
	return m, ff, b, &now
}

func TestManager_ObserveOwnTunnel_StartupGraceAndTransientReset(t *testing.T) {
	m, _, _, now := newLossManager(t, false)
	ctx := context.Background()
	// Missing during startup grace is ignored.
	*now = now.Add(1 * time.Second)
	if err := m.ObserveOwnTunnel(ctx, false, false); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateVPN {
		t.Fatalf("loss during startup grace changed state to %v", m.State())
	}
	// After grace one missing sample is pending, not confirmed.
	*now = now.Add(3 * time.Second)
	if err := m.ObserveOwnTunnel(ctx, false, false); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateVPN {
		t.Fatalf("single transient missing observation changed state to %v", m.State())
	}
	// Tunnel present resets the confirmation streak.
	if err := m.ObserveOwnTunnel(ctx, true, false); err != nil {
		t.Fatal(err)
	}
	if err := m.ObserveOwnTunnel(ctx, false, false); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateVPN {
		t.Fatalf("missing observation after reset changed state to %v", m.State())
	}
	// Second consecutive missing confirms loss -> proxy-only fallback + warning.
	if err := m.ObserveOwnTunnel(ctx, false, false); err != nil {
		t.Fatalf("confirmed loss: %v", err)
	}
	if m.State() != StateProxyOnly {
		t.Fatalf("state after confirmed loss (fail-closed off) = %v, want proxy-only", m.State())
	}
	if m.Warning() == "" {
		t.Fatal("confirmed loss must publish a warning, not silently fall back")
	}
	if m.ProtectionActive() {
		t.Fatal("protection must not be active when fail-closed is off")
	}
}

func TestManager_ObserveOwnTunnel_FailClosedStartsBlockingTUN(t *testing.T) {
	m, ff, _, now := newLossManager(t, false)
	ctx := context.Background()
	*now = now.Add(4 * time.Second)
	// Intact TUN observations never trigger loss.
	for i := 0; i < 3; i++ {
		if err := m.ObserveOwnTunnel(ctx, true, true); err != nil {
			t.Fatal(err)
		}
	}
	if m.State() != StateVPN {
		t.Fatalf("present own TUN changed state to %v", m.State())
	}
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateVPN {
		t.Fatalf("first missing observation triggered loss early: %v", m.State())
	}
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatalf("loss with fail-closed: %v", err)
	}
	if m.State() != StateProtecting || !m.ProtectionActive() {
		t.Fatalf("state after fail-closed loss = %v protection=%v, want protecting", m.State(), m.ProtectionActive())
	}
	if m.Warning() == "" {
		t.Fatal("protecting state must expose a warning")
	}
	if got := len(ff.BuiltFor("blocking")); got != 1 || !ff.BuiltFor("blocking")[0].Running() {
		t.Fatalf("blocking cores = %d running=%v, want one running", got, got == 1 && ff.BuiltFor("blocking")[0].Running())
	}
	if string(ff.BuiltFor("blocking")[0].Config) != `{"block":1}` {
		t.Fatalf("blocking config = %s", ff.BuiltFor("blocking")[0].Config)
	}
	if ff.BuiltFor("proxy")[len(ff.BuiltFor("proxy"))-1].Running() {
		t.Fatal("ordinary proxy must be closed when fail-closed blocking is active")
	}
	// Without a newer observation/retry, a missing own TUN is not active VPN.
	if got := m.State(); got == StateVPN {
		t.Fatal("state must never remain VPN after confirmed loss")
	}

	// Explicit cleanup (Off) closes the blocking core and clears the warning.
	if err := m.Shutdown(ctx); err != nil {
		t.Fatalf("Shutdown from protecting: %v", err)
	}
	if m.State() != StateStopped || m.ProtectionActive() || m.Warning() != "" {
		t.Fatalf("after Shutdown: state=%v protection=%v warning=%q", m.State(), m.ProtectionActive(), m.Warning())
	}
	for _, c := range ff.Built {
		if c.Running() {
			t.Fatalf("core %q still running after Shutdown", c.Label)
		}
	}
	// Deliberate retry starts fresh proxy/VPN.
	if err := m.StartProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if err := m.StartForwarder(ctx); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateVPN {
		t.Fatalf("retry state = %v, want vpn", m.State())
	}
}

func TestManager_ObserveOwnTunnel_FailClosedFailureIsLoudAndRecoverable(t *testing.T) {
	m, ff, _, now := newLossManager(t, true)
	ctx := context.Background()
	*now = now.Add(4 * time.Second)
	_ = m.ObserveOwnTunnel(ctx, false, true)
	err := m.ObserveOwnTunnel(ctx, false, true)
	if err == nil || !strings.Contains(err.Error(), "fail-closed") {
		t.Fatalf("protection failure error = %v, want fail-closed error", err)
	}
	if m.State() != StateVPNLost {
		t.Fatalf("state after protection failure = %v, want vpn-lost", m.State())
	}
	if m.ProtectionActive() {
		t.Fatal("protection cannot report active when blocking TUN failed")
	}
	if !strings.Contains(m.Warning(), "failed") {
		t.Fatalf("warning = %q, want loud failure text", m.Warning())
	}
	if ff.BuiltFor("proxy")[len(ff.BuiltFor("proxy"))-1].Running() {
		t.Fatal("ordinary proxy must not remain as a silent fallback after fail-closed failure")
	}
	// Explicit recovery cleans the failed state and starts a fresh proxy.
	if err := m.StartProxy(ctx); err != nil {
		t.Fatalf("StartProxy recovery: %v", err)
	}
	if m.State() != StateProxyOnly {
		t.Fatalf("state after explicit StartProxy recovery = %v, want proxy-only", m.State())
	}
}

func TestManager_ManualModeChangeAndStaleLossSampleCannotTriggerProtection(t *testing.T) {
	m, ff, _, now := newLossManager(t, false)
	ctx := context.Background()
	active, epoch, _ := m.VPNStatus()
	if !active {
		t.Fatal("expected active VPN")
	}
	// Deliberate Proxy transition leaves VPN; a stale loss notification with the
	// old epoch/state must not start blocking protection.
	if err := m.StopForwarder(ctx); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateProxyOnly {
		t.Fatalf("state after deliberate StopForwarder = %v", m.State())
	}
	if err := m.notifyForwarderLost(ctx, epoch, true); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateProxyOnly || m.ProtectionActive() || len(ff.BuiltFor("blocking")) != 0 {
		t.Fatalf("stale loss triggered protection: state=%v protection=%v blocking=%d",
			m.State(), m.ProtectionActive(), len(ff.BuiltFor("blocking")))
	}
	// Off likewise ignores observations.
	if err := m.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	*now = now.Add(time.Hour)
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateStopped || len(ff.BuiltFor("blocking")) != 0 {
		t.Fatalf("observation during Off changed state=%v blocking=%d", m.State(), len(ff.BuiltFor("blocking")))
	}
}

func TestManager_FailClosedLossSupersededByShutdownClosesLateBlocker(t *testing.T) {
	ff := core.NewFakeFactory()
	gate := newGatedCore("blocking")
	factory := func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "blocking" {
			return gate, nil
		}
		return ff.Factory()(ctx, label, cfg)
	}
	m := NewManager(factory, &fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	now := time.Unix(2000, 0)
	m.Clock = func() time.Time { return now }
	m.ForwarderStartupGrace = 3 * time.Second
	m.LossConfirmations = 2
	ctx := context.Background()
	if err := m.StartProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if err := m.StartForwarder(ctx); err != nil {
		t.Fatal(err)
	}
	now = now.Add(4 * time.Second)
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- m.ObserveOwnTunnel(ctx, false, true) }()
	select {
	case <-gate.startStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("blocking TUN start never began")
	}
	if m.State() != StateVPNLost {
		t.Fatalf("state while blocking TUN starts = %v, want vpn-lost", m.State())
	}
	if m.Warning() == "" {
		t.Fatal("loss handling in progress must already expose a loud warning")
	}
	if err := m.Shutdown(ctx); err != nil {
		t.Fatalf("Shutdown superseding loss handler: %v", err)
	}
	if m.State() != StateStopped || m.ProtectionActive() {
		t.Fatalf("after shutting down superseded loss handling: state=%v protection=%v", m.State(), m.ProtectionActive())
	}
	close(gate.startRelease)
	close(gate.closeRelease)
	select {
	case err := <-done:
		if err == nil || !errors.Is(err, errTransitionStale) {
			t.Fatalf("superseded loss handler error = %v, want stale transition", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("superseded loss handler did not return after unblocking")
	}
	if gate.closeCalls.Load() != 1 {
		t.Fatalf("late blocking core Close calls = %d, want 1", gate.closeCalls.Load())
	}
	if m.State() != StateStopped || m.ProtectionActive() || m.Warning() != "" {
		t.Fatalf("late blocker clobbered state: state=%v protection=%v warning=%q", m.State(), m.ProtectionActive(), m.Warning())
	}
}

func TestManager_NoOpsAndRefreshDoNotSupersedePendingTransitions(t *testing.T) {
	ff := core.NewFakeFactory()
	gate := newGatedCore("forwarder")
	factory := func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "forwarder" {
			return gate, nil
		}
		return ff.Factory()(ctx, label, cfg)
	}
	m := NewManager(factory, &fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	m.TransitionTimeout = 2 * time.Second
	ctx := context.Background()
	if err := m.StartProxy(ctx); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- m.StartForwarder(ctx) }()
	select {
	case <-gate.startStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("forwarder Start never began")
	}
	// Monitor refresh while a transition is in flight is a non-superseding
	// no-op (must not bump gen).
	if err := m.RefreshProxy(ctx); err != nil {
		t.Fatalf("RefreshProxy during pending transition: %v", err)
	}
	// Idempotent StartProxy (proxy already exists) must not bump gen either.
	if err := m.StartProxy(ctx); err != nil {
		t.Fatalf("idempotent StartProxy: %v", err)
	}
	close(gate.startRelease)
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("pending StartForwarder was superseded: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("StartForwarder did not finish")
	}
	if m.State() != StateVPN {
		t.Fatalf("state after pending StartForwarder = %v, want vpn", m.State())
	}
	if !gate.Running() {
		t.Fatal("forwarder core not running")
	}

	// Pending loss handling must also survive monitor refresh + idempotent
	// no-op calls: an invalidated generation would abort protection.
	ff2 := core.NewFakeFactory()
	blockingGate := newGatedCore("blocking")
	factory2 := func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "blocking" {
			return blockingGate, nil
		}
		return ff2.Factory()(ctx, label, cfg)
	}
	m2 := NewManager(factory2, &fakeBuilder{}, &fakeProber{iface: "en0"}, &fakeRoutes{})
	m2.TransitionTimeout = 2 * time.Second
	now := time.Unix(3000, 0)
	m2.Clock = func() time.Time { return now }
	m2.ForwarderStartupGrace = 3 * time.Second
	m2.LossConfirmations = 2
	if err := m2.StartProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if err := m2.StartForwarder(ctx); err != nil {
		t.Fatal(err)
	}
	now = now.Add(4 * time.Second)
	if err := m2.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	lossDone := make(chan error, 1)
	go func() { lossDone <- m2.ObserveOwnTunnel(ctx, false, true) }()
	select {
	case <-blockingGate.startStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("blocking TUN Start never began")
	}
	if m2.State() != StateVPNLost {
		t.Fatalf("state while blocking starts = %v, want vpn-lost", m2.State())
	}
	if err := m2.RefreshProxy(ctx); err != nil {
		t.Fatalf("RefreshProxy during loss handling: %v", err)
	}
	if err := m2.StartForwarder(ctx); err == nil || !errors.Is(err, errForwarderLostReq) {
		t.Fatalf("StartForwarder on lost state = %v, want explicit-retry error", err)
	}
	if m2.State() != StateVPNLost {
		t.Fatalf("no-op calls changed in-flight loss state to %v", m2.State())
	}
	close(blockingGate.startRelease)
	select {
	case err := <-lossDone:
		if err != nil {
			t.Fatalf("loss handler was superseded by no-op/refresh: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("loss handler did not finish")
	}
	if m2.State() != StateProtecting || !m2.ProtectionActive() {
		t.Fatalf("after loss handling state=%v protection=%v, want protecting", m2.State(), m2.ProtectionActive())
	}
	close(blockingGate.closeRelease)
	if err := m2.Shutdown(ctx); err != nil {
		t.Fatalf("cleanup Shutdown: %v", err)
	}
}

func TestManager_EmergencyBlockerLossConfirmedNoFallbackNoRecreate(t *testing.T) {
	m, ff, _, now := newLossManager(t, false)
	ctx := context.Background()
	*now = now.Add(4 * time.Second)
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateProtecting || !m.ProtectionActive() {
		t.Fatalf("precondition state=%v protection=%v", m.State(), m.ProtectionActive())
	}
	blocker := ff.BuiltFor("blocking")[0]
	if !blocker.Running() {
		t.Fatal("blocking core not running")
	}
	proxyCount := len(ff.BuiltFor("proxy"))
	blockingCount := len(ff.BuiltFor("blocking"))

	// A present blocker observation resets the confirmation streak.
	if err := m.ObserveOwnTunnel(ctx, true, true); err != nil {
		t.Fatal(err)
	}
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatal(err)
	}
	if m.State() != StateProtecting || !m.ProtectionActive() {
		t.Fatalf("single missing blocker observation changed state=%v", m.State())
	}
	if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
		t.Fatalf("blocker loss handling: %v", err)
	}
	if m.State() != StateVPNLost || m.ProtectionActive() {
		t.Fatalf("blocker loss state=%v protection=%v, want vpn-lost/unprotected", m.State(), m.ProtectionActive())
	}
	if blocker.Running() {
		t.Fatal("lost blocker core still running")
	}
	w := m.Warning()
	if !strings.Contains(w, "Emergency blocking TUN disappeared") || !strings.Contains(w, "NOT protected") {
		t.Fatalf("blocker loss warning = %q", w)
	}
	if got := len(ff.BuiltFor("proxy")); got != proxyCount {
		t.Fatalf("blocker loss created ordinary proxy fallback: proxy cores %d -> %d", proxyCount, got)
	}
	for _, c := range ff.BuiltFor("proxy") {
		if c.Running() {
			t.Fatal("ordinary proxy running after blocker loss")
		}
	}
	if got := len(ff.BuiltFor("blocking")); got != blockingCount {
		t.Fatalf("blocker loss recreated blocking core: %d -> %d", blockingCount, got)
	}
	// Further missing observations stay unprotected and never recreate/fallback.
	for i := 0; i < 4; i++ {
		if err := m.ObserveOwnTunnel(ctx, false, true); err != nil {
			t.Fatal(err)
		}
	}
	if m.State() != StateVPNLost || m.ProtectionActive() ||
		len(ff.BuiltFor("proxy")) != proxyCount || len(ff.BuiltFor("blocking")) != blockingCount {
		t.Fatalf("unprotected state churned: state=%v protection=%v proxy=%d blocking=%d",
			m.State(), m.ProtectionActive(), len(ff.BuiltFor("proxy")), len(ff.BuiltFor("blocking")))
	}
}
