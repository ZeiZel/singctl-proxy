//go:build integration

package app

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"

	"singctl/internal/core"
	"singctl/internal/profile"
	"singctl/internal/routing"
)

// TestRoutingLiveRoscomFetchCompileSmoke is opt-in and performs real network
// fetches against the current GitHub RoscomVPN DEFAULT.JSON and its custom
// geosite.dat/geoip.dat. It uses only isolated temporary directories and an
// in-memory fake core/prober/routes: no live daemon, system proxy, user
// profile, or machine settings are read or written.
//
// Run with:
//
//	SINGCTL_ROUTING_LIVE=1 go test -tags integration ./internal/app -run TestRoutingLiveRoscomFetchCompileSmoke -v
func TestRoutingLiveRoscomFetchCompileSmoke(t *testing.T) {
	if os.Getenv("SINGCTL_ROUTING_LIVE") != "1" {
		t.Skip("opt-in live network smoke: set SINGCTL_ROUTING_LIVE=1")
	}
	home := t.TempDir()
	store := profile.NewStore(profile.OSFS{}, home, os.Getuid(), os.Getgid())
	// Construct only the fields routing needs; notably do not touch the real
	// /Library proxied-apps store or any user config.
	e := &Executor{
		factory:  core.NewFakeFactory().Factory(),
		registry: testRegistry,
		prober:   fakeProber{},
		routes:   fakeRoutes{},
		notes:    make(chan any, 32),
		store:    newAppStore(filepath.Join(t.TempDir(), "proxied-apps.json")),
	}
	defer e.CloseLog()
	e.SetRoutingDeps(routing.NewHTTPFetcher(), store)

	importCtx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	err := e.ImportRouting(importCtx, "preset")
	cancel()
	if err != nil {
		t.Fatalf("live ImportRouting(preset): %v", err)
	}
	first := e.RoutingStatus()
	if !first.Active || !first.Fresh || first.Name == "" || first.Source != routing.PresetURL || first.SourceKind != "preset" {
		t.Fatalf("live import status = %+v", first)
	}
	if first.Summary.GeositeGroups < 1 || first.Summary.GeoIPGroups < 1 ||
		first.Summary.RuleSets < 2 || first.Summary.DNSHosts < 1 || first.Summary.PACOverrides < 1 {
		t.Fatalf("live compiled summary looks empty: %+v", first.Summary)
	}
	snap, err := store.LoadRoutingSnapshot(first.SnapshotID)
	if err != nil {
		t.Fatalf("load live snapshot: %v", err)
	}
	if len(snap.Compiled.PinRoutes) != len(snap.Compiled.DNSHosts) {
		t.Fatalf("pin routes = %d, DNS hosts = %d", len(snap.Compiled.PinRoutes), len(snap.Compiled.DNSHosts))
	}
	for _, pin := range snap.Compiled.PinRoutes {
		if pin.Domain == "" || pin.Address == "" || (pin.Outbound != "block" && pin.Outbound != "proxy" && pin.Outbound != "direct") {
			t.Fatalf("invalid live pin route: %+v", pin)
		}
	}
	// PAC overlay must stay domain-only (no CIDR/GeoIP entries).
	for _, domain := range append(append([]string{}, snap.Compiled.PAC.ProxyDomains...), snap.Compiled.PAC.DirectDomains...) {
		if domain == "" || containsSlash(domain) {
			t.Fatalf("unexpected non-domain PAC entry %q", domain)
		}
	}

	// Repeated real refresh: each run fetches current profile + geodata,
	// compiles a fresh snapshot, switches, and prunes the previous one.
	prevID := first.SnapshotID
	for round := 1; round <= 2; round++ {
		refreshCtx, cancelRefresh := context.WithTimeout(context.Background(), 2*time.Minute)
		err := e.RefreshRouting(refreshCtx)
		cancelRefresh()
		if err != nil {
			t.Fatalf("live RefreshRouting round %d: %v", round, err)
		}
		st := e.RoutingStatus()
		if !st.Active || !st.Fresh || st.LastError != "" || st.SnapshotID == prevID {
			t.Fatalf("live refresh round %d status = %+v (prev snapshot %s)", round, st, prevID)
		}
		if _, err := store.LoadRoutingSnapshot(st.SnapshotID); err != nil {
			t.Fatalf("live refresh round %d snapshot missing: %v", round, err)
		}
		if _, err := store.LoadRoutingSnapshot(prevID); err == nil {
			t.Fatalf("live refresh round %d left previous snapshot %s on disk", round, prevID)
		}
		if n := routingSnapshotCount(t, home); n != 1 {
			t.Fatalf("live refresh round %d snapshot dirs = %d, want 1", round, n)
		}
		persisted, err := store.LoadRoutingState()
		if err != nil || persisted == nil || persisted.SnapshotID != st.SnapshotID {
			t.Fatalf("live refresh round %d persisted state = (%+v,%v)", round, persisted, err)
		}
		prevID = st.SnapshotID
	}
}

func containsSlash(s string) bool {
	for _, r := range s {
		if r == '/' || r == ' ' || r == '\t' || r == '\n' {
			return true
		}
	}
	return false
}
