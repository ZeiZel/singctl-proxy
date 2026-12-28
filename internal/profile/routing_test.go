package profile

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"singctl/internal/routing"
)

func routingTestSnapshot(t *testing.T) routing.Snapshot {
	t.Helper()
	read := func(rel string) []byte {
		data, err := os.ReadFile(filepath.Join("..", "routing", "testdata", rel))
		if err != nil {
			t.Fatal(err)
		}
		return data
	}
	snap, err := routing.Compile(read("happ_default.json"), read("geosite_small.dat"), read("geoip_small.dat"))
	if err != nil {
		t.Fatal(err)
	}
	return *snap
}

func routingTestStore(t *testing.T) (*Store, string) {
	t.Helper()
	home := t.TempDir()
	return NewStore(OSFS{}, home, os.Getuid(), os.Getgid()), home
}

func TestRoutingStateAndSnapshotRoundTripAtomically(t *testing.T) {
	store, home := routingTestStore(t)
	if state, err := store.LoadRoutingState(); err != nil || state != nil {
		t.Fatalf("fresh load = (%v,%v), want nil,nil", state, err)
	}
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	id := routing.NewSnapshotID(now)
	snap := routingTestSnapshot(t)
	snap.ID = id
	if err := store.SaveRoutingSnapshot(id, snap); err != nil {
		t.Fatalf("SaveRoutingSnapshot: %v", err)
	}
	state := routing.State{
		Version: routing.StateVersion, Enabled: true,
		Source:     routing.Source{Kind: routing.SourcePreset, Value: routing.PresetURL},
		Name:       snap.Compiled.Name,
		SnapshotID: id,
		AddedAt:    now, LastAttempt: now, LastSuccess: now,
		GeositeURL: snap.Compiled.GeositeURL, GeoIPURL: snap.Compiled.GeoIPURL,
		Summary: snap.Compiled.Summary,
	}
	if err := store.SaveRoutingState(state); err != nil {
		t.Fatalf("SaveRoutingState: %v", err)
	}
	loaded, err := store.LoadRoutingState()
	if err != nil || loaded == nil {
		t.Fatalf("LoadRoutingState = (%v,%v)", loaded, err)
	}
	if loaded.SnapshotID != id || loaded.Source.Kind != routing.SourcePreset || loaded.Name != routing.PresetName {
		t.Fatalf("loaded state = %+v", loaded)
	}
	loadedSnap, err := store.LoadRoutingSnapshot(id)
	if err != nil {
		t.Fatalf("LoadRoutingSnapshot: %v", err)
	}
	if loadedSnap.ID != id || len(loadedSnap.Compiled.RuleSets) != 22 || loadedSnap.Compiled.RuleSetDir == "" {
		t.Fatalf("loaded snapshot = %+v", loadedSnap)
	}
	if !filepath.IsAbs(loadedSnap.Compiled.RuleSetDir) {
		t.Fatalf("RuleSetDir not absolute: %q", loadedSnap.Compiled.RuleSetDir)
	}
	if _, err := os.Stat(filepath.Join(loadedSnap.Compiled.RuleSetDir, "geosite-github.json")); err != nil {
		t.Fatalf("ruleset file not persisted: %v", err)
	}
	// Files live under the real-user config dir and are private (0600 files,
	// 0700 dirs).
	statePath := filepath.Join(home, ".config", "singctl", "routing", "state.json")
	info, err := os.Stat(statePath)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Errorf("state mode = %o, want 600", info.Mode().Perm())
	}
	// Snapshot profile JSON round-trips so embedded Happ profiles can refresh
	// without the original deep link body.
	if !strings.Contains(string(loadedSnap.ProfileJSON), `"RoscomVPN"`) {
		t.Fatalf("profile JSON not preserved: %s", loadedSnap.ProfileJSON)
	}
	// A duplicate snapshot id never overwrites the last good directory.
	if err := store.SaveRoutingSnapshot(id, snap); err == nil {
		t.Fatal("duplicate snapshot id accepted")
	}
}

func TestRoutingFailedRefreshPersistsErrorWithoutMovingLastGood(t *testing.T) {
	store, _ := routingTestStore(t)
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	id := routing.NewSnapshotID(now)
	snap := routingTestSnapshot(t)
	snap.ID = id
	if err := store.SaveRoutingSnapshot(id, snap); err != nil {
		t.Fatal(err)
	}
	state := routing.State{
		Version: routing.StateVersion, Enabled: true,
		Source: routing.Source{Kind: routing.SourcePreset, Value: routing.PresetURL},
		Name:   snap.Compiled.Name, SnapshotID: id,
		AddedAt: now, LastAttempt: now, LastSuccess: now,
	}
	if err := store.SaveRoutingState(state); err != nil {
		t.Fatal(err)
	}
	// Simulate the daemon recording a failed daily attempt: pointer/success
	// stay untouched, error/attempt move; last good snapshot still loads.
	failed := state
	failed.LastAttempt = now.Add(24 * time.Hour)
	failed.LastError = "fetch geosite.dat: network unreachable"
	if err := store.SaveRoutingState(failed); err != nil {
		t.Fatalf("save failed-attempt state: %v", err)
	}
	got, err := store.LoadRoutingState()
	if err != nil {
		t.Fatal(err)
	}
	if got.SnapshotID != id || !got.LastSuccess.Equal(now) || got.LastError == "" || !got.LastAttempt.Equal(now.Add(24*time.Hour)) {
		t.Fatalf("failed state = %+v", got)
	}
	if _, err := store.LoadRoutingSnapshot(got.SnapshotID); err != nil {
		t.Fatalf("last good snapshot lost after failure: %v", err)
	}
}

func TestRoutingPersistenceCorruptionAndPruneAndRemove(t *testing.T) {
	store, home := routingTestStore(t)
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	snap := routingTestSnapshot(t)
	id1 := routing.NewSnapshotID(now)
	id2 := routing.NewSnapshotID(now.Add(time.Second))
	if id1 == id2 {
		t.Fatal("snapshot ids collided")
	}
	for _, id := range []string{id1, id2} {
		s := snap
		s.ID = id
		if err := store.SaveRoutingSnapshot(id, s); err != nil {
			t.Fatalf("save %s: %v", id, err)
		}
	}
	if err := store.PruneRoutingSnapshots(id2); err != nil {
		t.Fatal(err)
	}
	if _, err := store.LoadRoutingSnapshot(id1); err == nil {
		t.Fatal("pruned snapshot still loads")
	}
	if _, err := store.LoadRoutingSnapshot(id2); err != nil {
		t.Fatalf("kept snapshot missing: %v", err)
	}
	// Corrupt state is reported without echoing a raw credential-like value.
	statePath := filepath.Join(home, ".config", "singctl", "routing", "state.json")
	if err := os.WriteFile(statePath, []byte(`{"Version":1,"Enabled":true,"SnapshotID":"../../secret"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := store.LoadRoutingState(); err == nil {
		t.Fatal("corrupt/invalid state accepted")
	}
	// Remove deletes the pointer first and all snapshots.
	state := routing.State{
		Version: routing.StateVersion, Enabled: true,
		Source:     routing.Source{Kind: routing.SourcePreset, Value: routing.PresetURL},
		SnapshotID: id2, AddedAt: now, LastAttempt: now, LastSuccess: now,
	}
	if err := store.SaveRoutingState(state); err != nil {
		t.Fatal(err)
	}
	if err := store.RemoveRouting(); err != nil {
		t.Fatalf("RemoveRouting: %v", err)
	}
	if got, err := store.LoadRoutingState(); err != nil || got != nil {
		t.Fatalf("state after remove = (%v,%v)", got, err)
	}
	if _, err := store.LoadRoutingSnapshot(id2); err == nil {
		t.Fatal("snapshot after remove still loads")
	}
}

func TestRoutingStateRejectsInvalidState(t *testing.T) {
	store, _ := routingTestStore(t)
	base := routing.State{
		Version: routing.StateVersion, Enabled: true,
		Source:     routing.Source{Kind: routing.SourcePreset, Value: routing.PresetURL},
		SnapshotID: "snap-20261228t120000z-abcdef",
		AddedAt:    time.Now(), LastAttempt: time.Now(), LastSuccess: time.Now(),
	}
	if err := store.SaveRoutingState(base); err != nil {
		t.Fatalf("baseline state rejected: %v", err)
	}
	bad := []routing.State{
		func() routing.State { s := base; s.Version = 99; return s }(),
		func() routing.State { s := base; s.Enabled = false; return s }(),
		func() routing.State { s := base; s.SnapshotID = "../escape"; return s }(),
		func() routing.State { s := base; s.Source.Value = ""; return s }(),
		func() routing.State { s := base; s.Source.Kind = "evil"; return s }(),
	}
	for _, s := range bad {
		if err := store.SaveRoutingState(s); err == nil {
			t.Errorf("invalid state accepted: %+v", s)
		}
	}
	// The good state file survived every rejected write.
	data, err := os.ReadFile(filepath.Join(store.dir, "routing", "state.json"))
	if err != nil {
		t.Fatal(err)
	}
	var decoded routing.State
	if err := json.Unmarshal(data, &decoded); err != nil || decoded.SnapshotID != base.SnapshotID {
		t.Fatalf("good state corrupted after rejected writes: %v %+v", err, decoded)
	}
}
