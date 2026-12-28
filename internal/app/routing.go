package app

import (
	"context"
	"errors"
	"fmt"
	"sort"
	"strings"
	"time"

	"singctl/internal/firewall"
	"singctl/internal/routing"
	"singctl/internal/sysproxy"
)

// RoutingStatus is the ROUTING-STATUS payload and the macOS Routing screen's
// model. Timestamps use Go's RFC3339 JSON encoding.
type RoutingStatus struct {
	Active          bool            `json:"active"`
	Name            string          `json:"name,omitempty"`
	SourceKind      string          `json:"source_kind,omitempty"`
	Source          string          `json:"source,omitempty"`
	SnapshotID      string          `json:"snapshot_id,omitempty"`
	AddedAt         time.Time       `json:"added_at,omitempty"`
	LastAttempt     time.Time       `json:"last_attempt,omitempty"`
	LastSuccess     time.Time       `json:"last_success,omitempty"`
	LastError       string          `json:"last_error,omitempty"`
	NextRefresh     time.Time       `json:"next_refresh,omitempty"`
	Fresh           bool            `json:"fresh"`
	DomainStrategy  string          `json:"domain_strategy,omitempty"`
	RouteOrder      string          `json:"route_order,omitempty"`
	DefaultOutbound string          `json:"default_outbound,omitempty"`
	Summary         routing.Summary `json:"summary"`
}

// SetRoutingDeps wires the bounded network fetcher and durable snapshot store.
func (e *Executor) SetRoutingDeps(fetcher routing.Fetcher, persistence routing.Persistence) {
	e.routingMu.Lock()
	e.routingFetcher = fetcher
	e.routingPersistence = persistence
	e.routingMu.Unlock()
}

func (e *Executor) routingNowTime() time.Time {
	if e.routingNow != nil {
		return e.routingNow()
	}
	return time.Now()
}

// RestoreRouting seeds the active routing state from persisted state + last
// good snapshot at startup. It performs no network or persistence writes.
func (e *Executor) RestoreRouting(state *routing.State, snapshot *routing.Snapshot) {
	if state == nil || snapshot == nil || !state.Enabled || state.SnapshotID != snapshot.ID {
		return
	}
	if routing.ValidateState(*state) != nil {
		return
	}
	s := *state
	e.routingMu.Lock()
	e.routingState = &s
	e.routingCompiled = &snapshot.Compiled
	e.routingProfile = append([]byte(nil), snapshot.ProfileJSON...)
	e.routingMu.Unlock()
}

func (e *Executor) routingConfig() *routing.Compiled {
	e.routingMu.Lock()
	defer e.routingMu.Unlock()
	return e.routingCompiled
}

// routingMemory is the complete in-memory routing state needed to roll back a
// failed import/refresh/removal transaction.
type routingMemory struct {
	state    *routing.State
	compiled *routing.Compiled
	profile  []byte
}

func copyRoutingState(s *routing.State) *routing.State {
	if s == nil {
		return nil
	}
	c := *s
	return &c
}

func (e *Executor) routingMemorySnapshot() routingMemory {
	e.routingMu.Lock()
	defer e.routingMu.Unlock()
	return routingMemory{
		state:    copyRoutingState(e.routingState),
		compiled: e.routingCompiled,
		profile:  append([]byte(nil), e.routingProfile...),
	}
}

func (e *Executor) setRoutingMemory(m routingMemory) {
	e.routingMu.Lock()
	e.routingState = copyRoutingState(m.state)
	e.routingCompiled = m.compiled
	e.routingProfile = append([]byte(nil), m.profile...)
	e.routingMu.Unlock()
}

func routingSnapshotID(m routingMemory) string {
	if m.state == nil {
		return ""
	}
	return m.state.SnapshotID
}

func routingOverlayForCompiled(compiled *routing.Compiled) sysproxy.PACOverlay {
	if compiled == nil {
		return sysproxy.PACOverlay{}
	}
	p := compiled.PAC
	overlay := sysproxy.PACOverlay{
		ProxyDomains:   append([]string(nil), p.ProxyDomains...),
		ProxyExact:     append([]string(nil), p.ProxyExact...),
		ProxyKeywords:  append([]string(nil), p.ProxyKeywords...),
		ProxyRegex:     append([]string(nil), p.ProxyRegex...),
		DirectDomains:  append([]string(nil), p.DirectDomains...),
		DirectExact:    append([]string(nil), p.DirectExact...),
		DirectKeywords: append([]string(nil), p.DirectKeywords...),
		DirectRegex:    append([]string(nil), p.DirectRegex...),
	}
	// DnsHosts domains must always reach the daemon so the generated proxy/VPN
	// config can apply the pinned IP. Include them defensively even if an older
	// compiled snapshot did not pre-populate PAC.ProxyExact.
	hosts := make([]string, 0, len(compiled.DNSHosts))
	for host := range compiled.DNSHosts {
		hosts = append(hosts, host)
	}
	sort.Strings(hosts)
	for _, host := range hosts {
		appendUniqueString(&overlay.ProxyExact, host)
	}
	return overlay
}

func appendUniqueString(list *[]string, value string) {
	value = strings.ToLower(strings.TrimSpace(value))
	if value == "" {
		return
	}
	for _, existing := range *list {
		if existing == value {
			return
		}
	}
	*list = append(*list, value)
}

// firewallPACProxyDomains returns explicit local firewall block domains. They
// are sent to the daemon before every PAC DIRECT rule (including profile
// DIRECT and wildcard rules such as *.ru), so a firewall block can never be
// bypassed by the PAC.
func (e *Executor) firewallPACProxyDomains() []string {
	var out []string
	for _, rule := range e.FirewallList() {
		if rule.Action != firewall.ActionBlock || rule.Domain == "" {
			continue
		}
		appendUniqueString(&out, rule.Domain)
	}
	return out
}

func (e *Executor) routingOverlay() sysproxy.PACOverlay {
	overlay := routingOverlayForCompiled(e.routingConfig())
	fw := e.firewallPACProxyDomains()
	if len(fw) == 0 {
		return overlay
	}
	// Keep firewall domains ahead of profile proxy domains for clarity; both
	// return PROXY so ordering only affects readability.
	rest := make([]string, 0, len(overlay.ProxyDomains))
	for _, domain := range overlay.ProxyDomains {
		if !containsString(fw, domain) {
			rest = append(rest, domain)
		}
	}
	overlay.ProxyDomains = append(fw, rest...)
	return overlay
}

func containsString(list []string, want string) bool {
	for _, v := range list {
		if v == want {
			return true
		}
	}
	return false
}

// stageRoutingOverlay makes an existing sysproxy.Manager see the current
// routing overlay before Apply/Restore/Resume. Caller holds whatever lock the
// manager call requires.
func (e *Executor) stageRoutingOverlay(mgr *sysproxy.Manager) {
	if mgr == nil {
		return
	}
	mgr.StageRoutingOverlay(e.routingOverlay())
}

// RoutingStatus reports the active profile and last-good freshness.
func (e *Executor) RoutingStatus() RoutingStatus {
	now := e.routingNowTime()
	e.routingMu.Lock()
	defer e.routingMu.Unlock()
	if e.routingState == nil || e.routingCompiled == nil {
		return RoutingStatus{Summary: routing.Summary{}}
	}
	s := *e.routingState
	st := RoutingStatus{
		Active:          s.Enabled,
		Name:            s.Name,
		SourceKind:      string(s.Source.Kind),
		Source:          s.Source.Value,
		SnapshotID:      s.SnapshotID,
		AddedAt:         s.AddedAt,
		LastAttempt:     s.LastAttempt,
		LastSuccess:     s.LastSuccess,
		LastError:       s.LastError,
		NextRefresh:     s.NextRefresh(),
		Fresh:           s.Fresh(now),
		DomainStrategy:  e.routingCompiled.DomainStrategy,
		RouteOrder:      e.routingCompiled.RouteOrder,
		DefaultOutbound: e.routingCompiled.DefaultOutbound,
		Summary:         e.routingCompiled.Summary,
	}
	return st
}

func (e *Executor) updateRoutingPACOverlayValue(overlay sysproxy.PACOverlay) error {
	e.proxyMu.Lock()
	defer e.proxyMu.Unlock()
	e.cfgMu.Lock()
	built, mgr := e.sysProxyBuilt, e.sysProxy
	e.cfgMu.Unlock()
	if !built || mgr == nil {
		return nil
	}
	return mgr.UpdateRoutingOverlay(overlay)
}

// UpdateRoutingPACOverlay re-applies the PAC with the current routing profile
// and local firewall block domain overlay if a PAC manager is already built.
// It is a no-op while no PAC is active.
func (e *Executor) UpdateRoutingPACOverlay() error {
	return e.updateRoutingPACOverlayValue(e.routingOverlay())
}

// routingReloadMode checks whether the current runtime can be rebuilt without
// losing an in-progress protective state.
func (e *Executor) routingReloadMode() (string, error) {
	mode := e.StateLabel()
	switch mode {
	case "stopping", "protecting", "vpn-lost":
		return "", fmt.Errorf("cannot reload routing while VPN is %s — retry VPN or switch Off first", mode)
	}
	return mode, nil
}

// reloadRoutingRuntime rebuilds the manager's config builder from current
// in-memory routing state and restores the captured prior mode.
func (e *Executor) reloadRoutingRuntime(ctx context.Context, mode string) error {
	if e.manager() == nil {
		return nil
	}
	if err := e.applyEffective(ctx); err != nil {
		return err
	}
	switch mode {
	case "vpn":
		return e.EnableVPN(ctx)
	case "proxy", "suspended":
		return e.EnableProxy(ctx)
	}
	return nil
}

func (e *Executor) activateRoutingMemory(ctx context.Context, mode string) error {
	if err := e.UpdateRoutingPACOverlay(); err != nil {
		return fmt.Errorf("update system proxy routing overrides: %w", err)
	}
	if err := e.reloadRoutingRuntime(ctx, mode); err != nil {
		return fmt.Errorf("activate routing runtime: %w", err)
	}
	return nil
}

// rollbackRoutingMemory restores memory, PAC overlay, runtime/config builder
// and (when requested) the persisted state pointer to the pre-transaction
// snapshot. All three are attempted even if one fails; failures are joined.
func (e *Executor) rollbackRoutingMemory(ctx context.Context, prev routingMemory, mode string, cause error, restoreState bool, persistence routing.Persistence) error {
	e.setRoutingMemory(prev)
	errs := []error{cause}
	if err := e.UpdateRoutingPACOverlay(); err != nil {
		errs = append(errs, fmt.Errorf("rollback PAC overlay: %w", err))
	}
	if err := e.reloadRoutingRuntime(ctx, mode); err != nil {
		errs = append(errs, fmt.Errorf("rollback runtime: %w", err))
	}
	if restoreState && persistence != nil && prev.state != nil {
		if err := persistence.SaveRoutingState(*prev.state); err != nil {
			errs = append(errs, fmt.Errorf("restore routing state: %w", err))
		}
	}
	return errors.Join(errs...)
}

// ImportRouting validates and enables a routing profile from the preset alias,
// a public HTTPS Happ profile URL, or a happ://routing/onadd/<base64> link. All
// downloads are bounded and public-HTTPS only. Activation (PAC + runtime) and
// persistence are transactional: the new snapshot is not committed/pruned
// until activation succeeds, and any failure restores the previous state,
// overlay, runtime and last-good snapshot files.
func (e *Executor) ImportRouting(ctx context.Context, raw string) error {
	e.routingOpMu.Lock()
	defer e.routingOpMu.Unlock()
	now := e.routingNowTime()
	mode, err := e.routingReloadMode()
	if err != nil {
		return err
	}
	source, embedded, err := routing.ParseSource(raw)
	if err != nil {
		return err
	}
	e.routingMu.Lock()
	fetcher, persistence := e.routingFetcher, e.routingPersistence
	e.routingMu.Unlock()
	if fetcher == nil {
		return fmt.Errorf("routing import is unavailable: no fetcher configured")
	}
	if persistence == nil {
		return fmt.Errorf("routing import is unavailable: no persistence store configured")
	}
	prev := e.routingMemorySnapshot()
	profileBytes := embedded
	if source.Kind != routing.SourceHapp {
		profileBytes, err = fetcher.Fetch(ctx, source.Value, routing.MaxProfileBytes)
		if err != nil {
			return fmt.Errorf("fetch routing profile: %w", err)
		}
	}
	snap, err := e.compileRouting(ctx, fetcher, profileBytes)
	if err != nil {
		return err
	}
	id := routing.NewSnapshotID(now)
	snap.ID = id
	if err := persistence.SaveRoutingSnapshot(id, *snap); err != nil {
		return fmt.Errorf("persist routing snapshot: %w", err)
	}
	stored, err := persistence.LoadRoutingSnapshot(id)
	if err != nil {
		_ = persistence.PruneRoutingSnapshots(routingSnapshotID(prev))
		return fmt.Errorf("load persisted routing snapshot: %w", err)
	}
	state := routing.State{
		Version:     routing.StateVersion,
		Enabled:     true,
		Source:      source,
		Name:        snap.Compiled.Name,
		SnapshotID:  id,
		AddedAt:     now,
		LastAttempt: now,
		LastSuccess: now,
		GeositeURL:  snap.Compiled.GeositeURL,
		GeoIPURL:    snap.Compiled.GeoIPURL,
		Summary:     snap.Compiled.Summary,
	}
	next := routingMemory{state: &state, compiled: &stored.Compiled, profile: append([]byte(nil), snap.ProfileJSON...)}
	e.setRoutingMemory(next)
	if err := e.activateRoutingMemory(ctx, mode); err != nil {
		rbErr := e.rollbackRoutingMemory(ctx, prev, mode, err, false, persistence)
		_ = persistence.PruneRoutingSnapshots(routingSnapshotID(prev))
		return rbErr
	}
	if err := persistence.SaveRoutingState(state); err != nil {
		cause := fmt.Errorf("persist routing state: %w", err)
		rbErr := e.rollbackRoutingMemory(ctx, prev, mode, cause, false, persistence)
		_ = persistence.PruneRoutingSnapshots(routingSnapshotID(prev))
		return rbErr
	}
	_ = persistence.PruneRoutingSnapshots(id)
	return nil
}

// compileRouting fetches the profile's custom geosite.dat/geoip.dat over
// bounded public HTTPS and compiles the complete block-proxy-direct policy.
func (e *Executor) compileRouting(ctx context.Context, fetcher routing.Fetcher, profileBytes []byte) (*routing.Snapshot, error) {
	profile, err := routing.ParseProfile(profileBytes)
	if err != nil {
		return nil, err
	}
	geositeData, err := fetcher.Fetch(ctx, profile.GeositeURL, routing.MaxGeoBytes)
	if err != nil {
		return nil, fmt.Errorf("fetch geosite.dat: %w", err)
	}
	geoipData, err := fetcher.Fetch(ctx, profile.GeoIPURL, routing.MaxGeoBytes)
	if err != nil {
		return nil, fmt.Errorf("fetch geoip.dat: %w", err)
	}
	snap, err := routing.Compile(profileBytes, geositeData, geoipData)
	if err != nil {
		return nil, err
	}
	return snap, nil
}

// RefreshRouting refetches the active profile and its custom geodata,
// validating everything before switching. Fetch/compile failures keep the last
// good snapshot and record LastAttempt/LastError. Activation or state-commit
// failures roll back memory, PAC overlay, runtime and state; the previous
// snapshot files are never pruned before the transaction commits.
func (e *Executor) RefreshRouting(ctx context.Context) error {
	e.routingOpMu.Lock()
	defer e.routingOpMu.Unlock()
	return e.refreshRoutingLocked(ctx, e.routingNowTime())
}

func (e *Executor) refreshRoutingLocked(ctx context.Context, now time.Time) error {
	e.routingMu.Lock()
	if e.routingState == nil || e.routingCompiled == nil || !e.routingState.Enabled {
		e.routingMu.Unlock()
		return fmt.Errorf("no routing profile enabled")
	}
	state := *e.routingState
	profileCopy := append([]byte(nil), e.routingProfile...)
	fetcher, persistence := e.routingFetcher, e.routingPersistence
	e.routingMu.Unlock()
	if fetcher == nil || persistence == nil {
		return fmt.Errorf("routing refresh is unavailable: missing fetcher or persistence")
	}
	mode, err := e.routingReloadMode()
	if err != nil {
		return err
	}
	prev := e.routingMemorySnapshot()

	var profileBytes []byte
	if state.Source.Kind == routing.SourceHapp {
		if len(profileCopy) == 0 {
			err = fmt.Errorf("embedded Happ profile is missing from the last good snapshot")
		} else {
			profileBytes = profileCopy
		}
	} else {
		profileBytes, err = fetcher.Fetch(ctx, state.Source.Value, routing.MaxProfileBytes)
		if err != nil {
			err = fmt.Errorf("fetch routing profile: %w", err)
		}
	}
	var snap *routing.Snapshot
	if err == nil {
		snap, err = e.compileRouting(ctx, fetcher, profileBytes)
	}
	if err != nil {
		failed := state
		failed.LastAttempt = now
		failed.LastError = err.Error()
		saveErr := persistence.SaveRoutingState(failed)
		e.routingMu.Lock()
		if e.routingState != nil && e.routingState.SnapshotID == state.SnapshotID {
			e.routingState = &failed
		}
		e.routingMu.Unlock()
		return errors.Join(err, saveErr)
	}

	id := routing.NewSnapshotID(now)
	snap.ID = id
	if err := persistence.SaveRoutingSnapshot(id, *snap); err != nil {
		return fmt.Errorf("persist routing snapshot: %w", err)
	}
	stored, err := persistence.LoadRoutingSnapshot(id)
	if err != nil {
		_ = persistence.PruneRoutingSnapshots(routingSnapshotID(prev))
		return fmt.Errorf("load persisted routing snapshot: %w", err)
	}
	next := state
	next.Name = snap.Compiled.Name
	next.SnapshotID = id
	next.LastAttempt = now
	next.LastSuccess = now
	next.LastError = ""
	next.GeositeURL = snap.Compiled.GeositeURL
	next.GeoIPURL = snap.Compiled.GeoIPURL
	next.Summary = snap.Compiled.Summary
	nextMemory := routingMemory{state: &next, compiled: &stored.Compiled, profile: append([]byte(nil), snap.ProfileJSON...)}
	e.setRoutingMemory(nextMemory)
	if err := e.activateRoutingMemory(ctx, mode); err != nil {
		rbErr := e.rollbackRoutingMemory(ctx, prev, mode, err, false, persistence)
		_ = persistence.PruneRoutingSnapshots(routingSnapshotID(prev))
		return rbErr
	}
	if err := persistence.SaveRoutingState(next); err != nil {
		cause := fmt.Errorf("persist routing state: %w", err)
		rbErr := e.rollbackRoutingMemory(ctx, prev, mode, cause, false, persistence)
		_ = persistence.PruneRoutingSnapshots(routingSnapshotID(prev))
		return rbErr
	}
	_ = persistence.PruneRoutingSnapshots(id)
	return nil
}

// RefreshRoutingIfDue runs one automatic daily refresh only when the active
// profile is due. It returns refreshed=false when not due.
func (e *Executor) RefreshRoutingIfDue(ctx context.Context) (bool, error) {
	return e.refreshRoutingIfDueAt(ctx, e.routingNowTime())
}

func (e *Executor) refreshRoutingIfDueAt(ctx context.Context, now time.Time) (bool, error) {
	e.routingOpMu.Lock()
	defer e.routingOpMu.Unlock()
	e.routingMu.Lock()
	var due bool
	if e.routingState != nil {
		due = e.routingState.Due(now)
	}
	e.routingMu.Unlock()
	if !due {
		return false, nil
	}
	err := e.refreshRoutingLocked(ctx, now)
	return true, err
}

// StartRoutingRefresher schedules the daily automatic routing refresh until
// ctx is cancelled. Failures are logged and retain the last good snapshot.
func (e *Executor) StartRoutingRefresher(ctx context.Context) {
	go func() {
		initial := time.NewTimer(5 * time.Second)
		ticker := time.NewTicker(5 * time.Minute)
		defer initial.Stop()
		defer ticker.Stop()
		run := func() {
			fetchCtx, cancel := context.WithTimeout(ctx, 2*time.Minute)
			defer cancel()
			if refreshed, err := e.RefreshRoutingIfDue(fetchCtx); refreshed {
				if err != nil {
					e.appendLog("routing refresh failed (kept last good snapshot): " + err.Error())
				} else {
					e.appendLog("routing profile refreshed")
				}
			}
		}
		for {
			select {
			case <-ctx.Done():
				return
			case <-initial.C:
				run()
			case <-ticker.C:
				run()
			}
		}
	}()
}

// RemoveRouting transactionally deactivates routing (PAC overlay + runtime)
// before deleting durable files. If either activation or persistence removal
// fails, the previous in-memory state, overlay, runtime and state pointer are
// restored and snapshots remain usable.
func (e *Executor) RemoveRouting(ctx context.Context) error {
	e.routingOpMu.Lock()
	defer e.routingOpMu.Unlock()
	prev := e.routingMemorySnapshot()
	if prev.state == nil && prev.compiled == nil {
		return fmt.Errorf("no routing profile enabled")
	}
	e.routingMu.Lock()
	persistence := e.routingPersistence
	e.routingMu.Unlock()
	if persistence == nil {
		return fmt.Errorf("routing removal is unavailable: no persistence store configured")
	}
	mode, err := e.routingReloadMode()
	if err != nil {
		return err
	}
	e.setRoutingMemory(routingMemory{})
	if err := e.activateRoutingMemory(ctx, mode); err != nil {
		return e.rollbackRoutingMemory(ctx, prev, mode, err, false, persistence)
	}
	if err := persistence.RemoveRouting(); err != nil {
		cause := fmt.Errorf("remove routing profile: %w", err)
		return e.rollbackRoutingMemory(ctx, prev, mode, cause, true, persistence)
	}
	return nil
}
