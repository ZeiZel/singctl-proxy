package app

import (
	"context"
	"errors"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"singctl/internal/core"
	"singctl/internal/monitor"
	"singctl/internal/notify"
	"singctl/internal/policy"
	"singctl/internal/runtime"
	"singctl/internal/sub"
	"singctl/internal/types"
)

func requireFailClosedSupported(t *testing.T) {
	t.Helper()
	if !runtime.FailClosedSupported {
		t.Skip("fail-closed blocking TUN is macOS-only")
	}
}

// gateCloseCore lets a test hold Close() open after arming the core, without
// blocking normal Start or earlier lifecycle closes.
type gateCloseCore struct {
	label string
	inner *core.FakeCore
	armed atomic.Bool

	startedOnce  sync.Once
	started      chan struct{}
	closeOnce    sync.Once
	closeStarted chan struct{}
	closeRelease chan struct{}
	closeCalls   atomic.Int32
}

func newGateCloseCore(label string) *gateCloseCore {
	return &gateCloseCore{
		label:        label,
		inner:        &core.FakeCore{Label: label},
		started:      make(chan struct{}),
		closeStarted: make(chan struct{}),
		closeRelease: make(chan struct{}),
	}
}

func (c *gateCloseCore) Start(ctx context.Context) error {
	c.startedOnce.Do(func() { close(c.started) })
	return c.inner.Start(ctx)
}

func (c *gateCloseCore) ResetNetwork() { c.inner.ResetNetwork() }

func (c *gateCloseCore) Close() error {
	c.closeCalls.Add(1)
	if c.armed.Load() {
		c.closeOnce.Do(func() { close(c.closeStarted) })
		<-c.closeRelease
	}
	return c.inner.Close()
}

func (c *gateCloseCore) Running() bool { return c.inner.Running() }

func TestExecutor_StoppingStatePublishedAndMonitorCannotReactivate(t *testing.T) {
	gate := newGateCloseCore("forwarder")
	factory := func(ctx context.Context, label string, cfg []byte) (core.Core, error) {
		if label == "forwarder" {
			return gate, nil
		}
		return newGateCloseCore(label), nil
	}
	e := NewExecutor(factory, testRegistry, fakeProber{}, fakeRoutes{}, make(chan any, 16))
	ctx := context.Background()
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("EnableVPN: %v", err)
	}
	if e.StateLabel() != "vpn" {
		t.Fatalf("precondition StateLabel = %q, want vpn", e.StateLabel())
	}
	gate.armed.Store(true)
	stopDone := make(chan error, 1)
	go func() { stopDone <- e.Stop(ctx) }()
	select {
	case <-gate.closeStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("Stop did not begin closing the forwarder")
	}
	if got := e.StateLabel(); got != "stopping" {
		t.Fatalf("StateLabel during blocked teardown = %q, want stopping (not vpn/off)", got)
	}
	if e.Mode() != policy.ModeOff {
		t.Fatalf("Mode during teardown = %v, want ModeOff (no policy action)", e.Mode())
	}
	if got := e.runMode(); got != notify.RunStopping {
		t.Fatalf("runMode during teardown = %v, want RunStopping", got)
	}
	// Monitor/watchdog-style events must not reactivate anything mid-teardown.
	e.Apply(ctx, monitor.Event{
		NetState: types.NetState{PhysicalIface: "en0"},
		Decision: policy.DecisionResult{Actions: []policy.Action{policy.ActRefreshProxy}},
	})
	if err := e.EnableProxy(ctx); err == nil || !strings.Contains(err.Error(), "stopping") {
		t.Fatalf("EnableProxy during teardown = %v, want stopping error", err)
	}
	if err := e.EnableVPN(ctx); err == nil || !strings.Contains(err.Error(), "stopping") {
		t.Fatalf("EnableVPN during teardown = %v, want stopping error", err)
	}
	close(gate.closeRelease)
	if err := <-stopDone; err != nil {
		t.Fatalf("Stop: %v", err)
	}
	if got := e.StateLabel(); got != "off" {
		t.Fatalf("StateLabel after teardown = %q, want off", got)
	}
	gate.armed.Store(false)
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy after teardown recovered: %v", err)
	}
	if got := e.StateLabel(); got != "proxy" {
		t.Fatalf("StateLabel after recovery = %q, want proxy", got)
	}
}

func setupLossExecutor(t *testing.T) (*Executor, *core.FakeFactory, *time.Time) {
	t.Helper()
	notes := make(chan any, 64)
	// newExecutor wires FakeFactory; rebuild here so the test can inspect the factory.
	ff := core.NewFakeFactory()
	e := NewExecutor(ff.Factory(), testRegistry, fakeProber{}, fakeRoutes{}, notes)
	ctx := context.Background()
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	mgr := e.manager()
	now := time.Unix(5000, 0)
	mgr.Clock = func() time.Time { return now }
	mgr.ForwarderStartupGrace = time.Second
	mgr.LossConfirmations = 2
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("EnableVPN: %v", err)
	}
	return e, ff, &now
}

func TestExecutor_ObserveOwnTunnel_IntactDoesNotTriggerAndLossWarns(t *testing.T) {
	e, ff, now := setupLossExecutor(t)
	ctx := context.Background()
	mgr := e.manager()
	*now = now.Add(5 * time.Second)
	own := types.NetState{Tunnels: []types.TunnelIface{{Name: "utun7", IsOurs: true}}}
	for i := 0; i < 3; i++ {
		e.OnPassiveObservation(ctx, own)
	}
	if mgr.State() != runtime.StateVPN {
		t.Fatalf("intact own TUN changed state to %v", mgr.State())
	}
	if len(ff.BuiltFor("blocking")) != 0 {
		t.Fatal("blocking TUN must not start for an intact tunnel")
	}

	// Missing own TUN with fail-closed off: first observation is not enough,
	// second confirms and falls back to proxy-only with a visible warning.
	missing := types.NetState{Tunnels: []types.TunnelIface{{Name: "utun4", IsOurs: false}}}
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateVPN {
		t.Fatalf("single missing observation changed state to %v", mgr.State())
	}
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProxyOnly {
		t.Fatalf("confirmed loss state = %v, want proxy-only", mgr.State())
	}
	if e.StateLabel() != "proxy" {
		t.Fatalf("StateLabel after loss = %q, want proxy (not vpn)", e.StateLabel())
	}
	if e.Warning() == "" || e.ProtectionActive() {
		t.Fatalf("after loss with fail-closed off: warning=%q protection=%v", e.Warning(), e.ProtectionActive())
	}
	if ff.BuiltFor("forwarder")[0].Running() {
		t.Fatal("lost forwarder must be closed")
	}
}

func TestExecutor_ObserveOwnTunnel_FailClosedProtectionRecoveryAndCisco(t *testing.T) {
	requireFailClosedSupported(t)
	e, ff, now := setupLossExecutor(t)
	ctx := context.Background()
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatalf("SetVPNFailClosed: %v", err)
	}
	if !e.VPNFailClosed() || e.CurrentSettings().VPNFailClosed == nil || !*e.CurrentSettings().VPNFailClosed {
		t.Fatal("fail-closed preference not visible via CurrentSettings")
	}
	mgr := e.manager()
	*now = now.Add(4 * time.Second)
	missing := types.NetState{Tunnels: []types.TunnelIface{{Name: "utun4", IsOurs: false}}}
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("state after loss with fail-closed = %v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	if e.StateLabel() != "protecting" || e.runMode() != notify.RunProtecting {
		t.Fatalf("presentation state = %q runMode=%v, want protecting/RunProtecting", e.StateLabel(), e.runMode())
	}
	if e.Warning() == "" || !strings.Contains(e.Warning(), "blocking") {
		t.Fatalf("protecting warning = %q", e.Warning())
	}
	if len(ff.BuiltFor("blocking")) != 1 || !ff.BuiltFor("blocking")[0].Running() {
		t.Fatal("emergency blocking TUN is not running")
	}
	if ff.BuiltFor("proxy")[len(ff.BuiltFor("proxy"))-1].Running() {
		t.Fatal("ordinary proxy must be closed while blocking protection is active")
	}

	// Deliberate retry rebuilds a fresh normal VPN (cleans blocking/proxy first).
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("retry EnableVPN: %v", err)
	}
	if mgr.State() != runtime.StateVPN || !ff.BuiltFor("proxy")[len(ff.BuiltFor("proxy"))-1].Running() {
		t.Fatalf("after retry state=%v proxyRunning=%v", mgr.State(), ff.BuiltFor("proxy")[len(ff.BuiltFor("proxy"))-1].Running())
	}
	if e.Warning() != "" || e.ProtectionActive() {
		t.Fatalf("retry should clear warning/protection: %q/%v", e.Warning(), e.ProtectionActive())
	}

	// Trigger protection again, then Cisco appears: Cisco policy wins and the
	// emergency blocker is stopped (never overriding Cisco).
	*now = now.Add(4 * time.Second)
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting {
		t.Fatalf("second loss state = %v", mgr.State())
	}
	ciscoNS := types.NetState{CiscoActive: true, PhysicalIface: "en0"}
	e.OnPassiveObservation(ctx, ciscoNS) // production order: OnPoll observation precedes Apply
	e.Apply(ctx, monitor.Event{
		NetState: ciscoNS,
		Decision: policy.DecisionResult{Actions: []policy.Action{policy.ActFailClosed, policy.ActStopForwarder}},
	})
	if mgr.State() != runtime.StateStopped || mgr.ProtectionActive() {
		t.Fatalf("Cisco active must stop our blocker: state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	if ff.BuiltFor("blocking")[0].Running() {
		t.Fatal("blocking core still running after Cisco stop")
	}

	// Protection failure is loud, never a silent ordinary-proxy fallback, and
	// retry succeeds once the blocker can start again.
	ff.NewErrOn["blocking"] = errors.New("blocking tun denied")
	// Cisco disconnected: observation clears the last-Cisco gate before retry.
	e.OnPassiveObservation(ctx, types.NetState{CiscoActive: false, PhysicalIface: "en0"})
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("EnableVPN before failure case: %v", err)
	}
	*now = now.Add(4 * time.Second)
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateVPNLost || e.StateLabel() != "vpn-lost" {
		t.Fatalf("protection failure state = %v label=%q, want vpn-lost", mgr.State(), e.StateLabel())
	}
	if e.Warning() == "" || !strings.Contains(e.Warning(), "failed") || e.ProtectionActive() {
		t.Fatalf("protection failure warning=%q protection=%v", e.Warning(), e.ProtectionActive())
	}
	if ff.BuiltFor("proxy")[len(ff.BuiltFor("proxy"))-1].Running() {
		t.Fatal("failed fail-closed protection left ordinary proxy running")
	}
	// Explicit retry after failure clears lost state and succeeds.
	delete(ff.NewErrOn, "blocking")
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("retry after protection failure: %v", err)
	}
	if mgr.State() != runtime.StateVPN || e.Warning() != "" {
		t.Fatalf("retry after failure state=%v warning=%q", mgr.State(), e.Warning())
	}
	// Explicit Off cleanup from protecting also clears resources.
	*now = now.Add(4 * time.Second)
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting {
		t.Fatalf("third loss state = %v", mgr.State())
	}
	if err := e.Stop(ctx); err != nil {
		t.Fatalf("Stop from protecting: %v", err)
	}
	if mgr.State() != runtime.StateStopped || mgr.ProtectionActive() || e.Warning() != "" {
		t.Fatalf("after Stop: state=%v protection=%v warning=%q", mgr.State(), mgr.ProtectionActive(), e.Warning())
	}
	if ff.BuiltFor("blocking")[len(ff.BuiltFor("blocking"))-1].Running() {
		t.Fatal("blocking core still running after explicit Off")
	}
}

func TestExecutor_VPNFailClosedSettingAndProtectionPreservedAcrossSettingsApply(t *testing.T) {
	notes := make(chan any, 16)
	ff := core.NewFakeFactory()
	e := NewExecutor(ff.Factory(), testRegistry, fakeProber{}, fakeRoutes{}, notes)
	ctx := context.Background()
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if !runtime.FailClosedSupported {
		if e.CurrentSettings().VPNFailClosed != nil {
			t.Fatal("unsupported platform advertised VPNFailClosed setting")
		}
		if err := e.SetVPNFailClosed(true); err == nil || !strings.Contains(err.Error(), "macOS") {
			t.Fatalf("SetVPNFailClosed(true) on unsupported platform = %v, want macOS-only error", err)
		}
		if e.VPNFailClosed() {
			t.Fatal("unsupported platform enabled fail-closed")
		}
		return
	}
	var saved []bool
	e.SetVPNFailClosedSaver(func(v bool) error {
		saved = append(saved, v)
		return nil
	})
	if e.VPNFailClosed() || e.CurrentSettings().VPNFailClosed == nil || *e.CurrentSettings().VPNFailClosed {
		t.Fatal("fresh executor must default fail-closed to false")
	}
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	if !e.VPNFailClosed() || len(saved) != 1 || !saved[0] {
		t.Fatalf("fail-closed true not persisted: value=%v saved=%v", e.VPNFailClosed(), saved)
	}
	// Older clients omit VPNFailClosed (nil): leave the opt-in unchanged.
	if err := e.ApplySettings(ctx, notify.Settings{SocksPort: 1091}); err != nil {
		t.Fatal(err)
	}
	if !e.VPNFailClosed() || len(saved) != 1 {
		t.Fatalf("nil VPNFailClosed changed opt-in: value=%v saved=%v", e.VPNFailClosed(), saved)
	}
	off := false
	if err := e.ApplySettings(ctx, notify.Settings{SocksPort: 1092, VPNFailClosed: &off}); err != nil {
		t.Fatal(err)
	}
	if e.VPNFailClosed() || len(saved) != 2 || saved[1] {
		t.Fatalf("explicit false VPNFailClosed not persisted: value=%v saved=%v", e.VPNFailClosed(), saved)
	}

	// While fail-closed protection is active, applying settings must neither
	// tear down the emergency blocker nor fall back to normal routing.
	on := true
	if err := e.ApplySettings(ctx, notify.Settings{SocksPort: 1093, VPNFailClosed: &on}); err != nil {
		t.Fatal(err)
	}
	mgr := e.manager()
	now := time.Unix(7000, 0)
	mgr.Clock = func() time.Time { return now }
	mgr.ForwarderStartupGrace = time.Second
	mgr.LossConfirmations = 2
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatalf("EnableVPN: %v", err)
	}
	now = now.Add(4 * time.Second)
	missing := types.NetState{Tunnels: []types.TunnelIface{{Name: "utun4", IsOurs: false}}}
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("precondition protecting state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	blocker := ff.BuiltFor("blocking")[len(ff.BuiltFor("blocking"))-1]
	if !blocker.Running() {
		t.Fatal("blocking core not running")
	}
	// A configuration reload (key/firewall/subscription/Reload path) must not
	// tear down the active fail-closed blocker either.
	if err := e.applyEffective(ctx); err == nil || !strings.Contains(err.Error(), "protecting") {
		t.Fatalf("reload while protecting = %v, want protecting-state error", err)
	}
	if e.manager() != mgr || mgr.State() != runtime.StateProtecting || !blocker.Running() {
		t.Fatalf("rejected reload disturbed active protection: sameManager=%v state=%v running=%v",
			e.manager() == mgr, mgr.State(), blocker.Running())
	}
	if err := e.ApplySettings(ctx, notify.Settings{SocksPort: 1094, VPNFailClosed: &on}); err != nil {
		t.Fatalf("ApplySettings while protecting: %v", err)
	}
	if e.manager() != mgr || mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("settings apply disturbed active protection: sameManager=%v state=%v protection=%v",
			e.manager() == mgr, mgr.State(), mgr.ProtectionActive())
	}
	if !blocker.Running() {
		t.Fatal("blocking core closed by settings apply while protecting")
	}
	if err := e.Stop(ctx); err != nil {
		t.Fatalf("Stop cleanup: %v", err)
	}
	if blocker.Running() || mgr.State() != runtime.StateStopped {
		t.Fatalf("explicit Off did not clean blocking core: running=%v state=%v", blocker.Running(), mgr.State())
	}
}

func TestExecutor_VPNFailClosedNoRewriteAndFailedSaveKeepsLiveValue(t *testing.T) {
	e, _ := newExecutor()
	ctx := context.Background()
	if !runtime.FailClosedSupported {
		if e.CurrentSettings().VPNFailClosed != nil {
			t.Fatal("unsupported platform advertised VPNFailClosed setting")
		}
		if err := e.SetVPNFailClosed(true); err == nil {
			t.Fatal("unsupported platform accepted enabling fail-closed")
		}
		if err := e.SetVPNFailClosed(false); err != nil {
			t.Fatalf("clearing unsupported opt-in: %v", err)
		}
		return
	}
	var saves []bool
	failSave := false
	e.SetVPNFailClosedSaver(func(v bool) error {
		saves = append(saves, v)
		if failSave {
			return errors.New("disk full")
		}
		return nil
	})
	// Fresh default is false; setting false again must not rewrite the file.
	if err := e.SetVPNFailClosed(false); err != nil {
		t.Fatal(err)
	}
	if len(saves) != 0 {
		t.Fatalf("unchanged default rewrote setting: %v", saves)
	}
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	if len(saves) != 1 || !saves[0] || !e.VPNFailClosed() {
		t.Fatalf("enable did not persist once: saves=%v live=%v", saves, e.VPNFailClosed())
	}
	// Re-setting the same value is a no-op (no unnecessary rewrite).
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	if len(saves) != 1 {
		t.Fatalf("same-value set rewrote setting: %v", saves)
	}
	// A failed save returns an error and MUST NOT change the live value.
	failSave = true
	if err := e.SetVPNFailClosed(false); err == nil {
		t.Fatal("failed save returned nil error")
	}
	if !e.VPNFailClosed() {
		t.Fatal("failed save changed live value to false")
	}
	off := false
	if err := e.ApplySettings(ctx, notify.Settings{VPNFailClosed: &off}); err == nil {
		t.Fatal("ApplySettings hid VPN fail-closed save failure")
	}
	if !e.VPNFailClosed() {
		t.Fatal("ApplySettings changed live value despite failed save")
	}
	if len(saves) != 3 { // true(success), false(fail #1), false(fail #2 via ApplySettings)
		t.Fatalf("unexpected save attempts: %v", saves)
	}
	// Loading into memory before installing a saver (startup order) must not
	// invoke a saver and a later same-value set must not rewrite.
	e2, _ := newExecutor()
	if err := e2.SetVPNFailClosed(true); err != nil { // saver not installed yet (memory load)
		t.Fatal(err)
	}
	rewrites := 0
	e2.SetVPNFailClosedSaver(func(bool) error { rewrites++; return errors.New("unexpected rewrite") })
	if err := e2.SetVPNFailClosed(true); err != nil {
		t.Fatalf("same-value set after load: %v", err)
	}
	if rewrites != 0 || !e2.VPNFailClosed() {
		t.Fatalf("startup/same-value set rewrote preference: rewrites=%d live=%v", rewrites, e2.VPNFailClosed())
	}
}

func TestExecutor_EmptyEffectiveGuardPreservesBlockerAndKeepsNormalRemoval(t *testing.T) {
	requireFailClosedSupported(t)
	ctx := context.Background()
	ff := core.NewFakeFactory()
	e := NewExecutor(ff.Factory(), testRegistry, fakeProber{}, fakeRoutes{}, make(chan any, 32))
	subURL := "https://panel.example/sub-protect"
	e.RestoreSubscriptions([]sub.Subscription{{URL: subURL, Links: []string{validLink}}})
	if err := e.Reload(ctx); err != nil {
		t.Fatalf("initial Reload: %v", err)
	}
	if err := e.SetVPNFailClosed(true); err != nil {
		t.Fatal(err)
	}
	mgr := e.manager()
	now := time.Unix(9000, 0)
	mgr.Clock = func() time.Time { return now }
	mgr.ForwarderStartupGrace = time.Second
	mgr.LossConfirmations = 2
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatal(err)
	}
	now = now.Add(4 * time.Second)
	missing := types.NetState{Tunnels: []types.TunnelIface{{Name: "utun4", IsOurs: false}}}
	e.OnPassiveObservation(ctx, missing)
	e.OnPassiveObservation(ctx, missing)
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() {
		t.Fatalf("precondition state=%v protection=%v", mgr.State(), mgr.ProtectionActive())
	}
	blocker := ff.BuiltFor("blocking")[len(ff.BuiltFor("blocking"))-1]
	if !blocker.Running() {
		t.Fatal("blocker not running")
	}
	// Removing the only subscription makes the effective set empty: it must
	// be rejected while protecting, not call clearLinks/Stop and disable blocker.
	if err := e.RemoveSubscription(ctx, subURL); err == nil || !strings.Contains(err.Error(), "protecting") {
		t.Fatalf("RemoveSubscription while protecting = %v, want protecting-state error", err)
	}
	if mgr.State() != runtime.StateProtecting || !mgr.ProtectionActive() || !blocker.Running() || e.Warning() == "" {
		t.Fatalf("empty effective set disturbed protection: state=%v protection=%v running=%v warning=%q",
			mgr.State(), mgr.ProtectionActive(), blocker.Running(), e.Warning())
	}
	// Explicit Stop must still tear everything down.
	if err := e.Stop(ctx); err != nil {
		t.Fatalf("explicit Stop: %v", err)
	}
	if mgr.State() != runtime.StateStopped || blocker.Running() || e.Warning() != "" {
		t.Fatalf("after Stop state=%v running=%v warning=%q", mgr.State(), blocker.Running(), e.Warning())
	}

	// Ordinary last-key removal (not protecting/lost) still works as before.
	plain, _ := newExecutor()
	if err := plain.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := plain.DeleteLink(ctx, 0); err != nil {
		t.Fatalf("ordinary last-key removal: %v", err)
	}
	if plain.manager() != nil || len(plain.CurrentLinks()) != 0 {
		t.Fatalf("ordinary last-key removal left manager=%v links=%v", plain.manager(), plain.CurrentLinks())
	}
}
