// Package runtime owns the lifecycle of the two sing-box instances (persistent
// proxy + on-demand TUN-forwarder). It depends only on injected interfaces
// (core.Factory, ConfigBuilder, InterfaceProber, RouteController), so it is
// fully unit-testable with fakes — no real sing-box, no root, no network.
package runtime

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"

	"singctl/internal/core"
)

// State is the manager's coarse lifecycle state.
type State int

const (
	StateStopped State = iota
	StateProxyOnly
	StateVPN
	StateSuspended // fully stood down while yielding to Cisco (proxy will resume)
	// StateStopping is published for the whole duration of Shutdown's core
	// closes: STATUS/UI must never briefly claim "off" while Close blocks.
	StateStopping
	// StateVPNLost means a confirmed unexpected forwarder loss occurred and no
	// ordinary proxy fallback was kept (fail-closed was enabled, or its blocking
	// TUN failed to start).
	StateVPNLost
	// StateProtecting means the opt-in emergency blocking TUN is active after
	// an unexpected VPN loss. Traffic is rejected; this is not VPN active.
	StateProtecting
)

func (s State) String() string {
	switch s {
	case StateProxyOnly:
		return "proxy-only"
	case StateVPN:
		return "vpn"
	case StateSuspended:
		return "suspended"
	case StateStopping:
		return "stopping"
	case StateVPNLost:
		return "vpn-lost"
	case StateProtecting:
		return "protecting"
	default:
		return "stopped"
	}
}

// DefaultTransitionTimeout bounds how long a mode transition (StartProxy,
// StartForwarder, StopForwarder, BindProxyToPhysical, UnbindProxy,
// RefreshProxy, SuspendForCisco, ResumeProxy) waits for the underlying
// core.Factory/Start/Close to finish before giving up and returning a timeout
// error to the caller (F2 item 4).
//
// sing-box's Start/Close are synchronous and do not honor context
// cancellation, so a timed-out transition does not kill the underlying work —
// it only stops the CALLER (and, critically, anyone else who would otherwise
// be wedged behind the manager's lock — see transition) from being wedged
// behind it forever. Two chained transitions (EnableVPN's StartProxy then
// StartForwarder) must together stay under control.FastDeadline (~15s), which
// is why this is sized well under half of it.
const DefaultTransitionTimeout = 6 * time.Second

const (
	defaultForwarderStartupGrace = 3 * time.Second
	defaultLossConfirmations     = 2
)

var (
	errManagerStopping  = errors.New("runtime: manager is stopping")
	errTransitionStale  = errors.New("runtime: transition superseded")
	errForwarderLostReq = errors.New("runtime: previous VPN loss requires explicit retry or Off cleanup")
)

// ConfigBuilder produces sing-box JSON for the two normal instances plus the
// isolated fail-closed blocking TUN. physIface is the physical interface to
// bind the proxy's outbounds to; it is non-empty ONLY in VPN mode (D3).
type ConfigBuilder interface {
	ProxyConfig(physIface string) ([]byte, error)
	ForwarderConfig() ([]byte, error)
	BlockingConfig() ([]byte, error)
}

// InterfaceProber discovers the physical default interface to bind to in VPN mode.
type InterfaceProber interface {
	PhysicalDefault() (string, error)
}

// RouteController removes routing-table leftovers (orphan TUN routes) from a
// prior crash. Expanded in stage 5; the manager only needs CleanupOrphans here.
type RouteController interface {
	CleanupOrphans() error
}

type shutdownOutcome struct {
	done chan struct{}
	err  error
}

// Manager coordinates the proxy and forwarder cores. All methods are safe for
// concurrent use.
//
// Locking model (F2 item 4): mu guards ONLY the small in-memory fields below
// and is held for O(1) reads/writes — NEVER across a call into
// factory/Start/Close, which are the slow, syscall-heavy, potentially-stuck
// operations. Every mutating method runs its actual work in a background
// goroutine (see transition) and waits for it up to TransitionTimeout; a
// caller that times out gets an error immediately without the work being
// cancelled (sing-box can't be cancelled). Each transition advances gen, and
// every commit validates gen under the same mu acquisition that publishes the
// result, so stale work can never clobber newer state or a Shutdown.
type Manager struct {
	factory core.Factory
	build   ConfigBuilder
	prober  InterfaceProber
	routes  RouteController

	// TransitionTimeout overrides DefaultTransitionTimeout when non-zero. Set
	// it directly before concurrent use begins (tests shrink it to keep
	// timeout cases fast).
	TransitionTimeout time.Duration
	// ForwarderStartupGrace, LossConfirmations and Clock tune unexpected-loss
	// confirmation. Zero values use production defaults; tests may override
	// them before starting a mode.
	ForwarderStartupGrace time.Duration
	LossConfirmations     int
	Clock                 func() time.Time

	mu    sync.Mutex
	state State
	proxy core.Core
	fwd   core.Core
	// blocking is the isolated fail-closed emergency TUN (StateProtecting).
	blocking core.Core
	bound    string // interface the proxy is currently bound to ("" = none)
	gen      uint64 // advances for every transition and Shutdown
	ops      int    // transitions whose work goroutine has not finished yet
	closing  bool
	shutdown *shutdownOutcome

	vpnEpoch     uint64
	fwdStartedAt time.Time
	lossMissing  int
	warning      string
}

func NewManager(f core.Factory, b ConfigBuilder, p InterfaceProber, r RouteController) *Manager {
	return &Manager{factory: f, build: b, prober: p, routes: r}
}

func (m *Manager) timeout() time.Duration {
	if m.TransitionTimeout > 0 {
		return m.TransitionTimeout
	}
	return DefaultTransitionTimeout
}

func (m *Manager) clockNow() time.Time {
	if m.Clock != nil {
		return m.Clock()
	}
	return time.Now()
}

func (m *Manager) startupGrace() time.Duration {
	if m.ForwarderStartupGrace > 0 {
		return m.ForwarderStartupGrace
	}
	return defaultForwarderStartupGrace
}

func (m *Manager) lossConfirmations() int {
	if m.LossConfirmations > 0 {
		return m.LossConfirmations
	}
	return defaultLossConfirmations
}

// transition starts work in a background goroutine — NEVER holding mu for its
// duration — and waits up to the transition timeout for it to finish. Each
// real transition advances gen, invalidating any still-running older
// transition; commits must validate gen under mu.
//
// pre runs under mu before gen advances. It lets idempotent no-ops return
// without advancing gen (so, e.g., a duplicate StartForwarder cannot cancel a
// pending loss handler) and lets validation errors return without invalidating
// other work. Returning (false, nil) means "nothing to do".
func (m *Manager) transition(label string, work func(gen uint64) error) error {
	return m.transitionIf(label, nil, work)
}

func (m *Manager) transitionIf(label string, pre func() (bool, error), work func(gen uint64) error) error {
	m.mu.Lock()
	if m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return fmt.Errorf("%s: %w", label, errManagerStopping)
	}
	if pre != nil {
		run, err := pre()
		if err != nil {
			m.mu.Unlock()
			return err
		}
		if !run {
			m.mu.Unlock()
			return nil
		}
	}
	m.gen++
	gen := m.gen
	m.ops++
	m.mu.Unlock()
	return m.awaitWork(label, gen, work)
}

func (m *Manager) awaitWork(label string, gen uint64, work func(gen uint64) error) error {
	errCh := make(chan error, 1)
	go func() {
		err := work(gen)
		m.mu.Lock()
		if m.ops > 0 {
			m.ops--
		}
		m.mu.Unlock()
		errCh <- err
	}()
	select {
	case err := <-errCh:
		return err
	case <-time.After(m.timeout()):
		return fmt.Errorf("%s: timed out after %s", label, m.timeout())
	}
}

// StartProxy starts the persistent proxy (proxy-only mode). It cleans orphan
// routes first and is idempotent. From StateProtecting/StateVPNLost it
// performs explicit cleanup of the emergency blocker/proxy before starting.
func (m *Manager) StartProxy(ctx context.Context) error {
	return m.transitionIf("start proxy", func() (bool, error) {
		if m.state == StateProtecting || m.state == StateVPNLost {
			return true, nil // explicit retry/recovery supersedes loss handling
		}
		if m.proxy != nil {
			return false, nil // idempotent: proxy already running
		}
		return true, nil
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		if m.state == StateProtecting || m.state == StateVPNLost {
			cleanupBlocking, cleanupProxy := m.blocking, m.proxy
			m.blocking, m.proxy, m.bound = nil, nil, ""
			m.vpnEpoch++
			m.lossMissing = 0
			m.mu.Unlock()
			if cleanupBlocking != nil {
				_ = cleanupBlocking.Close()
			}
			if cleanupProxy != nil {
				_ = cleanupProxy.Close()
			}
			m.mu.Lock()
			if m.gen != gen || m.state == StateStopping || m.closing {
				m.mu.Unlock()
				return errTransitionStale
			}
			m.mu.Unlock()
		} else {
			already := m.proxy != nil
			m.mu.Unlock()
			if already {
				return nil
			}
		}
		if err := m.routes.CleanupOrphans(); err != nil {
			return fmt.Errorf("cleanup orphan routes: %w", err)
		}
		if err := m.dialProxy(ctx, "", gen); err != nil {
			m.mu.Lock()
			if m.gen == gen && m.state != StateStopping && !m.closing {
				if m.state == StateVPNLost || m.state == StateProtecting {
					m.state = StateVPNLost
					m.warning = "Failed to restore proxy after VPN loss: " + err.Error() + " — traffic is NOT protected. Retry VPN or switch Off."
				}
			}
			m.mu.Unlock()
			return err
		}
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		m.state = StateProxyOnly
		m.warning = ""
		m.mu.Unlock()
		return nil
	})
}

// StartForwarder enters VPN mode: it rebinds the proxy to the physical interface
// (recreating it — accepted sub-second drop, D3) so its egress escapes our TUN,
// then starts the forwarder. On any failure it rolls back to the prior
// proxy-only state. No-op if already in VPN mode.
func (m *Manager) StartForwarder(ctx context.Context) error {
	return m.transitionIf("start forwarder", func() (bool, error) {
		if m.state == StateProtecting || m.state == StateVPNLost {
			return false, fmt.Errorf("start forwarder: %w", errForwarderLostReq)
		}
		if m.state == StateVPN {
			return false, nil // idempotent: already in VPN mode
		}
		if m.proxy == nil {
			return false, fmt.Errorf("start forwarder: proxy not running")
		}
		return true, nil
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		if m.state == StateVPN {
			m.mu.Unlock()
			return nil
		}
		if m.state == StateProtecting || m.state == StateVPNLost {
			m.mu.Unlock()
			return fmt.Errorf("start forwarder: %w", errForwarderLostReq)
		}
		if m.proxy == nil {
			m.mu.Unlock()
			return fmt.Errorf("start forwarder: proxy not running")
		}
		prevBound := m.bound
		m.mu.Unlock()

		physIface, err := m.prober.PhysicalDefault()
		if err != nil {
			return fmt.Errorf("detect physical interface: %w", err)
		}
		if physIface == "" {
			return fmt.Errorf("start forwarder: no physical interface detected")
		}

		if err := m.recreateProxy(ctx, physIface, gen); err != nil {
			// Proxy is now down; try to restore the previous binding.
			m.rollbackProxy(ctx, prevBound, gen)
			return fmt.Errorf("rebind proxy for VPN: %w", err)
		}

		cfg, err := m.build.ForwarderConfig()
		if err != nil {
			m.rollbackProxy(ctx, prevBound, gen)
			return fmt.Errorf("build forwarder config: %w", err)
		}
		fwd, err := m.factory(ctx, "forwarder", cfg)
		if err != nil {
			m.rollbackProxy(ctx, prevBound, gen)
			return fmt.Errorf("create forwarder core: %w", err)
		}
		if err := fwd.Start(ctx); err != nil {
			_ = fwd.Close()
			m.rollbackProxy(ctx, prevBound, gen)
			return fmt.Errorf("start forwarder core: %w", err)
		}

		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing ||
			m.state == StateProtecting || m.state == StateVPNLost {
			m.mu.Unlock()
			_ = fwd.Close() // superseded by a newer transition/Shutdown while starting
			return errTransitionStale
		}
		m.fwd = fwd
		m.state = StateVPN
		m.vpnEpoch++
		m.fwdStartedAt = m.clockNow()
		m.lossMissing = 0
		m.warning = ""
		m.mu.Unlock()
		return nil
	})
}

// StopForwarder leaves VPN mode: it tears down the forwarder and unbinds the
// proxy (back to riding the default route). From StateProtecting it closes the
// emergency blocking TUN and stops; from StateVPNLost it clears the lost state.
func (m *Manager) StopForwarder(ctx context.Context) error {
	return m.transitionIf("stop forwarder", func() (bool, error) {
		switch m.state {
		case StateVPN, StateProtecting, StateVPNLost:
			return true, nil
		default:
			return false, nil // idempotent: nothing to tear down
		}
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		state := m.state
		if state == StateProtecting || state == StateVPNLost {
			blocking, proxy := m.blocking, m.proxy
			m.blocking, m.proxy, m.bound = nil, nil, ""
			m.vpnEpoch++
			m.lossMissing = 0
			m.fwdStartedAt = time.Time{}
			m.mu.Unlock()
			if blocking != nil {
				_ = blocking.Close()
			}
			if proxy != nil {
				_ = proxy.Close()
			}
			m.mu.Lock()
			if m.gen == gen && m.state != StateStopping && !m.closing {
				m.state = StateStopped
				m.warning = "VPN tunnel lost — stopped."
			}
			m.mu.Unlock()
			return nil
		}
		if state != StateVPN {
			m.mu.Unlock()
			return nil
		}
		m.mu.Unlock()
		return m.teardownForwarder(ctx, gen)
	})
}

// NotifyForwarderExited handles an explicit/legacy unexpected forwarder exit
// notification with fail-closed disabled (existing behavior: drop to
// proxy-only). Production observations use ObserveOwnTunnel, which passes the
// user's fail-closed preference.
func (m *Manager) NotifyForwarderExited(ctx context.Context) error {
	m.mu.Lock()
	if m.state != StateVPN || m.ops > 0 || m.closing {
		m.mu.Unlock()
		return nil
	}
	epoch := m.vpnEpoch
	m.mu.Unlock()
	return m.notifyForwarderLost(ctx, epoch, false)
}

// ObserveOwnTunnel consumes one successful passive network observation. It
// only counts consecutive missing-own-TUN observations after the forwarder
// startup grace; any observation with the tunnel present resets confirmation.
// Confirmed loss is serialized with manual transitions: if another operation
// is in flight this observation is ignored (the next poll re-confirms).
func (m *Manager) ObserveOwnTunnel(ctx context.Context, present, failClosed bool) error {
	m.mu.Lock()
	switch m.state {
	case StateProtecting:
		// The emergency blocking TUN must itself remain present after
		// activation. Count only fresh missing observations; foreign tunnels
		// are not ours (the caller passes present only for IsOurs tunnels),
		// and further observations in StateVPNLost never recreate it.
		if present {
			m.lossMissing = 0
			m.mu.Unlock()
			return nil
		}
		if m.ops > 0 || m.closing {
			m.mu.Unlock()
			return nil
		}
		m.lossMissing++
		if m.lossMissing < m.lossConfirmations() {
			m.mu.Unlock()
			return nil
		}
		m.lossMissing = 0
		m.mu.Unlock()
		return m.confirmBlockingLoss(ctx)
	case StateVPN:
		if m.ops > 0 || m.closing {
			// Another transition/refresh is in flight: ignore this sample (a
			// fresh observation after it settles re-confirms).
			m.mu.Unlock()
			return nil
		}
		now := m.clockNow()
		if present {
			m.lossMissing = 0
			m.mu.Unlock()
			return nil
		}
		if m.fwdStartedAt.IsZero() || now.Sub(m.fwdStartedAt) < m.startupGrace() {
			m.mu.Unlock()
			return nil
		}
		m.lossMissing++
		if m.lossMissing < m.lossConfirmations() {
			m.mu.Unlock()
			return nil
		}
		epoch := m.vpnEpoch
		m.lossMissing = 0
		m.mu.Unlock()
		return m.notifyForwarderLost(ctx, epoch, failClosed)
	default:
		m.lossMissing = 0
		m.mu.Unlock()
		return nil
	}
}

// confirmBlockingLoss confirms, from fresh repeated observations, that the
// emergency blocking TUN itself disappeared. It closes the leftover blocker
// and routes, publishes an unprotected warning, and deliberately does NOT
// start an ordinary proxy fallback or recreate the blocker.
func (m *Manager) confirmBlockingLoss(ctx context.Context) error {
	m.mu.Lock()
	if m.state != StateProtecting || m.ops > 0 || m.closing || m.blocking == nil {
		m.mu.Unlock()
		return nil
	}
	m.gen++
	gen := m.gen
	m.ops++
	m.mu.Unlock()
	return m.awaitWork("handle blocking TUN loss", gen, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state != StateProtecting || m.closing || m.blocking == nil {
			m.mu.Unlock()
			return nil
		}
		blocking := m.blocking
		m.blocking = nil
		m.vpnEpoch++
		m.lossMissing = 0
		m.state = StateVPNLost
		m.warning = "Emergency blocking TUN disappeared — traffic is NOT protected. Best-effort blocking ended. Retry VPN or switch Off."
		m.mu.Unlock()
		if blocking != nil {
			_ = blocking.Close()
		}
		_ = m.routes.CleanupOrphans()
		return nil
	})
}

func (m *Manager) notifyForwarderLost(ctx context.Context, epoch uint64, failClosed bool) error {
	m.mu.Lock()
	if m.state != StateVPN || m.vpnEpoch != epoch || m.fwd == nil || m.ops > 0 || m.closing {
		m.mu.Unlock()
		return nil
	}
	m.gen++
	gen := m.gen
	m.ops++
	m.mu.Unlock()
	return m.awaitWork("handle forwarder loss", gen, func(gen uint64) error {
		return m.handleForwarderLoss(ctx, gen, epoch, failClosed)
	})
}

func (m *Manager) handleForwarderLoss(ctx context.Context, gen, epoch uint64, failClosed bool) error {
	m.mu.Lock()
	if m.gen != gen || m.state != StateVPN || m.vpnEpoch != epoch || m.fwd == nil {
		m.mu.Unlock()
		return nil
	}
	fwd := m.fwd
	m.fwd = nil
	m.vpnEpoch++
	m.lossMissing = 0
	m.fwdStartedAt = time.Time{}
	m.state = StateVPNLost // never expose active VPN during loss handling
	if failClosed {
		m.warning = "VPN tunnel lost — starting best-effort blocking TUN…"
	} else {
		m.warning = "VPN tunnel lost — restoring proxy mode…"
	}
	m.mu.Unlock()

	if fwd != nil {
		_ = fwd.Close()
	}
	// A manual retry/Off or Shutdown while the old forwarder was closing
	// supersedes this loss handler: never touch routes/cores belonging to it.
	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return errTransitionStale
	}
	m.mu.Unlock()
	// Remove any leaked old TUN/routes before either restoring proxy-only or
	// bringing up the isolated fail-closed blocking TUN.
	_ = m.routes.CleanupOrphans()

	if failClosed {
		return m.activateEmergencyBlocking(ctx, gen)
	}
	if err := m.recreateProxy(ctx, "", gen); err != nil {
		m.mu.Lock()
		if m.gen == gen && m.state != StateStopping && !m.closing {
			m.state = StateStopped
			m.warning = "VPN tunnel lost; proxy fallback failed: " + err.Error()
		}
		m.mu.Unlock()
		return fmt.Errorf("vpn tunnel lost; restore proxy failed: %w", err)
	}
	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return errTransitionStale
	}
	m.state = StateProxyOnly
	m.warning = "VPN tunnel lost — fail-closed is off, so singctl fell back to proxy mode."
	m.mu.Unlock()
	return nil
}

// activateEmergencyBlocking starts the isolated blocking TUN and closes the
// ordinary proxy only after the blocker is running. If the blocker cannot be
// built or started, the proxy is closed too and StateVPNLost + warning/error
// are published (never a silent ordinary-proxy fallback).
func (m *Manager) activateEmergencyBlocking(ctx context.Context, gen uint64) error {
	fail := func(err error) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		proxy := m.proxy
		m.proxy = nil
		m.bound = ""
		m.blocking = nil
		m.state = StateVPNLost
		m.warning = "VPN tunnel lost and the best-effort blocking TUN failed to start: " + err.Error() + ". Traffic is NOT protected. Retry VPN or switch Off."
		m.mu.Unlock()
		if proxy != nil {
			_ = proxy.Close()
		}
		return fmt.Errorf("fail-closed blocking TUN failed to start: %w", err)
	}

	if m.build == nil {
		return fail(errors.New("no config builder"))
	}
	cfg, err := m.build.BlockingConfig()
	if err != nil {
		return fail(err)
	}
	c, err := m.factory(ctx, "blocking", cfg)
	if err != nil {
		return fail(err)
	}
	if err := c.Start(ctx); err != nil {
		_ = c.Close()
		return fail(err)
	}

	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		_ = c.Close()
		return errTransitionStale
	}
	oldProxy := m.proxy
	m.proxy = nil
	m.bound = ""
	m.blocking = c
	m.state = StateProtecting
	m.lossMissing = 0
	m.warning = "VPN tunnel lost — best-effort emergency blocking TUN is active. Only packets reaching it are rejected; no all-traffic/DNS guarantee and no protection if singctl stops. Retry VPN or switch Off."
	m.mu.Unlock()

	if oldProxy != nil {
		_ = oldProxy.Close()
	}
	return nil
}

// teardownForwarder closes the forwarder, scrubs any leftover TUN device and
// routes (so a connecting Cisco gets a clean routing table), and restores an
// unbound proxy. Never holds mu across the (potentially slow) Close/Start
// calls — see the Manager doc comment.
func (m *Manager) teardownForwarder(ctx context.Context, gen uint64) error {
	m.mu.Lock()
	if m.gen != gen || m.state != StateVPN || m.closing {
		m.mu.Unlock()
		return errTransitionStale
	}
	fwd := m.fwd
	m.fwd = nil
	m.vpnEpoch++
	m.lossMissing = 0
	m.fwdStartedAt = time.Time{}
	m.mu.Unlock()
	if fwd != nil {
		_ = fwd.Close()
	}
	// Belt-and-suspenders: remove our own orphaned utun/routes immediately so
	// they can't conflict with Cisco's route installation.
	_ = m.routes.CleanupOrphans()
	if err := m.recreateProxy(ctx, "", gen); err != nil {
		m.mu.Lock()
		if m.gen == gen && m.state != StateStopping && !m.closing {
			m.state = StateStopped
		}
		m.mu.Unlock()
		return fmt.Errorf("rebind proxy after VPN stop: %w", err)
	}
	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return errTransitionStale
	}
	m.state = StateProxyOnly
	m.mu.Unlock()
	return nil
}

// SuspendForCisco fully stands down — closes the forwarder, proxy and any
// fail-closed blocker and scrubs our routes — so a connecting Cisco gets a
// completely quiet routing table. ResumeProxy brings the proxy back.
func (m *Manager) SuspendForCisco(ctx context.Context) error {
	return m.transitionIf("suspend for cisco", func() (bool, error) {
		if m.state == StateSuspended && m.fwd == nil && m.proxy == nil && m.blocking == nil {
			return false, nil
		}
		return true, nil
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		fwd, proxy, blocking := m.fwd, m.proxy, m.blocking
		m.fwd, m.proxy, m.blocking, m.bound = nil, nil, nil, ""
		m.vpnEpoch++
		m.lossMissing = 0
		m.fwdStartedAt = time.Time{}
		m.mu.Unlock()
		if fwd != nil {
			_ = fwd.Close()
		}
		if proxy != nil {
			_ = proxy.Close()
		}
		if blocking != nil {
			_ = blocking.Close()
		}
		_ = m.routes.CleanupOrphans()
		m.mu.Lock()
		if m.gen == gen && m.state != StateStopping && !m.closing {
			m.state = StateSuspended
			m.warning = ""
		}
		m.mu.Unlock()
		return nil
	})
}

// ResumeProxy brings the proxy back (unbound, riding the now-stable default
// route / Cisco) after a Cisco-yield suspension. No-op unless suspended.
func (m *Manager) ResumeProxy(ctx context.Context) error {
	return m.transitionIf("resume proxy", func() (bool, error) {
		if m.state != StateSuspended || m.proxy != nil {
			return false, nil
		}
		return true, nil
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		ok := m.state == StateSuspended && m.proxy == nil
		m.mu.Unlock()
		if !ok {
			return nil
		}
		if err := m.dialProxy(ctx, "", gen); err != nil {
			return err
		}
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		m.state = StateProxyOnly
		m.warning = ""
		m.mu.Unlock()
		return nil
	})
}

// BindProxyToPhysical rebinds the proxy's egress to physIface while STAYING in
// proxy-only mode. No-op unless in proxy-only mode and target differs.
func (m *Manager) BindProxyToPhysical(ctx context.Context, physIface string) error {
	return m.transitionIf("bind proxy to physical", func() (bool, error) {
		if m.state != StateProxyOnly || m.proxy == nil {
			return false, nil
		}
		if physIface == "" {
			return false, fmt.Errorf("bind proxy for cisco: no physical interface")
		}
		if m.bound == physIface {
			return false, nil
		}
		return true, nil
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		if m.state != StateProxyOnly || m.proxy == nil {
			m.mu.Unlock()
			return nil
		}
		if physIface == "" {
			m.mu.Unlock()
			return fmt.Errorf("bind proxy for cisco: no physical interface")
		}
		if m.bound == physIface {
			m.mu.Unlock()
			return nil // already pinned to this NIC
		}
		prevBound := m.bound
		m.mu.Unlock()

		if err := m.recreateProxy(ctx, physIface, gen); err != nil {
			m.rollbackProxy(ctx, prevBound, gen) // restore the working unbound proxy
			return fmt.Errorf("bind proxy to %s: %w", physIface, err)
		}
		return nil
	})
}

// UnbindProxy releases any physical bind and re-dials the proxy over the current
// default route (rule c: Cisco disconnected). No-op unless in proxy-only mode.
func (m *Manager) UnbindProxy(ctx context.Context) error {
	return m.transitionIf("unbind proxy", func() (bool, error) {
		if m.state != StateProxyOnly || m.bound == "" {
			return false, nil
		}
		return true, nil
	}, func(gen uint64) error {
		m.mu.Lock()
		if m.gen != gen || m.state == StateStopping || m.closing {
			m.mu.Unlock()
			return errTransitionStale
		}
		inProxy := m.state == StateProxyOnly
		m.mu.Unlock()
		if !inProxy {
			return nil
		}
		if err := m.recreateProxy(ctx, "", gen); err != nil {
			m.mu.Lock()
			if m.gen == gen && m.state != StateStopping && !m.closing {
				m.state = StateStopped
			}
			m.mu.Unlock()
			return fmt.Errorf("unbind proxy: %w", err)
		}
		return nil
	})
}

// RefreshProxy discards connections and DNS cached on the old network.
// Keep the loopback listeners (and selector state) live across route changes.
func (m *Manager) RefreshProxy(ctx context.Context) error {
	// Monitor-driven refresh is non-superseding: never advance gen and never
	// run while another transition or loss handler is pending. It only resets
	// network state on an already-running, stable proxy/VPN core.
	m.mu.Lock()
	if m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return fmt.Errorf("refresh proxy: %w", errManagerStopping)
	}
	if m.ops > 0 || (m.state != StateProxyOnly && m.state != StateVPN) {
		m.mu.Unlock()
		return nil
	}
	gen := m.gen
	proxy := m.proxy
	m.ops++
	m.mu.Unlock()

	done := make(chan struct{})
	go func() {
		defer func() {
			m.mu.Lock()
			if m.ops > 0 {
				m.ops--
			}
			m.mu.Unlock()
			close(done)
		}()
		m.mu.Lock()
		current := m.gen == gen && m.state != StateStopping && !m.closing &&
			(m.state == StateProxyOnly || m.state == StateVPN)
		m.mu.Unlock()
		if current && proxy != nil {
			proxy.ResetNetwork()
		}
	}()
	select {
	case <-done:
		return nil
	case <-time.After(m.timeout()):
		return fmt.Errorf("refresh proxy: timed out after %s", m.timeout())
	}
}

// Shutdown closes every published core and returns the manager to StateStopped.
// It publishes StateStopping before any blocking Close begins, never holds mu
// across Close, shares one in-progress shutdown across concurrent callers, and
// bumps gen first so work from older transitions cannot commit afterwards.
// When there is nothing to close it goes straight to StateStopped.
func (m *Manager) Shutdown(ctx context.Context) error {
	m.mu.Lock()
	if m.closing && m.shutdown != nil {
		out := m.shutdown
		m.mu.Unlock()
		select {
		case <-out.done:
			return out.err
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	m.gen++
	m.vpnEpoch++
	m.lossMissing = 0
	m.fwdStartedAt = time.Time{}
	m.warning = ""
	fwd, proxy, blocking := m.fwd, m.proxy, m.blocking
	m.fwd, m.proxy, m.blocking = nil, nil, nil
	m.bound = ""
	if fwd == nil && proxy == nil && blocking == nil {
		m.state = StateStopped
		m.mu.Unlock()
		return nil
	}
	out := &shutdownOutcome{done: make(chan struct{})}
	m.closing = true
	m.shutdown = out
	m.state = StateStopping
	m.mu.Unlock()

	cores := []core.Core{fwd, proxy, blocking}
	errCh := make(chan error, len(cores))
	for _, c := range cores {
		c := c
		if c == nil {
			errCh <- nil
			continue
		}
		go func() { errCh <- c.Close() }()
	}
	var firstErr error
	for range cores {
		if err := <-errCh; err != nil && firstErr == nil {
			firstErr = err
		}
	}

	m.mu.Lock()
	out.err = firstErr
	m.closing = false
	m.shutdown = nil
	m.state = StateStopped
	close(out.done)
	m.mu.Unlock()
	return firstErr
}

// State returns the current lifecycle state.
func (m *Manager) State() State {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.state
}

// BoundInterface returns the interface the proxy is currently bound to
// ("" = none / proxy-only).
func (m *Manager) BoundInterface() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.bound
}

// VPNStatus returns whether the real VPN forwarder is confirmed active, its
// incarnation epoch, and when it was started. Used by observation wiring to
// avoid stale/startup-race samples.
func (m *Manager) VPNStatus() (active bool, epoch uint64, startedAt time.Time) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.state == StateVPN, m.vpnEpoch, m.fwdStartedAt
}

// Warning returns the current user-facing safety warning (VPN loss, loss of
// fail-closed protection, etc.), or "".
func (m *Manager) Warning() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.warning
}

// MarkUnprotected publishes an actionable warning for a state in which the
// user's fail-closed protection is not active (for example after a failed
// retry from StateProtecting/StateVPNLost). A stopped manager becomes
// StateVPNLost so the UI/CLI make the unprotected state clear; active states
// are never downgraded by this call.
func (m *Manager) MarkUnprotected(warning string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.state == StateStopping || m.closing || m.state == StateProtecting || m.state == StateVPN {
		return
	}
	if m.state == StateStopped {
		m.state = StateVPNLost
	}
	if m.state == StateVPNLost {
		m.warning = warning
	}
}

// SetWarning replaces the current safety warning without changing the state.
// It is used for transitions (such as a Cisco yield) that stop protection while
// remaining in a safe stopped state.
func (m *Manager) SetWarning(warning string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.state == StateStopping || m.closing {
		return
	}
	m.warning = warning
}

// ProtectionActive reports whether the isolated fail-closed blocking TUN is
// currently carrying the default routes (StateProtecting).
func (m *Manager) ProtectionActive() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.state == StateProtecting && m.blocking != nil
}

// --- lock-free (w.r.t. the slow call) helpers ---

// dialProxy builds+starts a proxy core bound to physIface and, if this
// transition is still current, commits it as m.proxy/m.bound under the SAME
// lock acquisition that validates gen.
func (m *Manager) dialProxy(ctx context.Context, physIface string, gen uint64) error {
	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return errTransitionStale
	}
	m.mu.Unlock()

	cfg, err := m.build.ProxyConfig(physIface)
	if err != nil {
		return fmt.Errorf("build proxy config: %w", err)
	}
	c, err := m.factory(ctx, "proxy", cfg)
	if err != nil {
		return fmt.Errorf("create proxy core: %w", err)
	}
	if err := c.Start(ctx); err != nil {
		_ = c.Close()
		return fmt.Errorf("start proxy core: %w", err)
	}
	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		_ = c.Close() // superseded by a newer transition/Shutdown while starting
		return errTransitionStale
	}
	m.proxy = c
	m.bound = physIface
	m.mu.Unlock()
	return nil
}

// recreateProxy closes the old listener before dialing its replacement. Both
// detaching the old core and publishing the replacement validate gen under mu
// so stale work cannot clear/overwrite a newer generation's proxy.
func (m *Manager) recreateProxy(ctx context.Context, physIface string, gen uint64) error {
	m.mu.Lock()
	if m.gen != gen || m.state == StateStopping || m.closing {
		m.mu.Unlock()
		return errTransitionStale
	}
	old := m.proxy
	m.proxy = nil
	m.mu.Unlock()
	if old != nil {
		_ = old.Close()
	}
	if err := m.dialProxy(ctx, physIface, gen); err != nil {
		if restoreErr := m.dialProxy(ctx, physIface, gen); restoreErr != nil {
			return fmt.Errorf("recreate proxy: %w (restore failed: %v)", err, restoreErr)
		}
		return err
	}
	return nil
}

// rollbackProxy best-effort restores a working proxy-only state after a
// failed VPN enable / bind attempt.
func (m *Manager) rollbackProxy(ctx context.Context, prevBound string, gen uint64) {
	if err := m.recreateProxy(ctx, prevBound, gen); err != nil {
		m.mu.Lock()
		if m.gen == gen && m.state != StateStopping && !m.closing {
			m.state = StateStopped
		}
		m.mu.Unlock()
		return
	}
	m.mu.Lock()
	if m.gen == gen && m.state != StateStopping && !m.closing {
		m.state = StateProxyOnly
	}
	m.mu.Unlock()
}
