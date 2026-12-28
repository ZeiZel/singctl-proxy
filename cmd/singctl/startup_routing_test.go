package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"singctl/internal/app"
	"singctl/internal/core"
	"singctl/internal/firewall"
	"singctl/internal/profile"
	"singctl/internal/protocol/all"
	"singctl/internal/routing"
)

func TestStartupRestoresRoutingBeforeFirstProxyConfig(t *testing.T) {
	home := t.TempDir()
	store := profile.NewStore(profile.OSFS{}, home, os.Getuid(), os.Getgid())
	read := func(name string) []byte {
		data, err := os.ReadFile(filepath.Join("..", "..", "internal", "routing", "testdata", name))
		if err != nil {
			t.Fatal(err)
		}
		return data
	}
	snap, err := routing.Compile(read("happ_default.json"), read("geosite_small.dat"), read("geoip_small.dat"))
	if err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	id := routing.NewSnapshotID(now)
	snap.ID = id
	if err := store.SaveRoutingSnapshot(id, *snap); err != nil {
		t.Fatal(err)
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
		t.Fatal(err)
	}
	fw := []firewall.Rule{{ID: "fw-boot", Action: firewall.ActionBlock, Domain: "blocked.example"}}
	if err := store.SaveFirewallRules(fw); err != nil {
		t.Fatal(err)
	}

	ff := core.NewFakeFactory()
	executor := app.NewExecutor(ff.Factory(), all.Registry(), stubProber{}, stubRoutes{}, make(chan any, 32))
	if err := store.Save("vless://00000000-0000-4000-8000-000000000173@192.0.2.10:443?security=none#Synthetic"); err != nil {
		t.Fatal(err)
	}
	// Same ordering as main(): restore persisted firewall + routing before
	// sysproxy restore and before LoadLink builds the first proxy manager/config.
	rules, err := store.LoadFirewallRules()
	if err != nil {
		t.Fatal(err)
	}
	executor.RestoreFirewallRules(rules)
	restorePersistedRouting(executor, store)
	link, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if len(ff.BuiltFor("proxy")) != 0 {
		t.Fatal("proxy built before initial LoadLink")
	}
	if err := executor.LoadLink(context.Background(), link); err != nil {
		t.Fatal(err)
	}
	if err := executor.EnableProxy(context.Background()); err != nil {
		t.Fatal(err)
	}
	built := ff.BuiltFor("proxy")
	if len(built) != 1 {
		t.Fatalf("initial proxy builds = %d, want 1", len(built))
	}
	var cfg struct {
		Outbounds []map[string]any `json:"outbounds"`
		Route     struct {
			Rules   []map[string]any `json:"rules"`
			RuleSet []map[string]any `json:"rule_set"`
		} `json:"route"`
	}
	if err := json.Unmarshal(built[0].Config, &cfg); err != nil {
		t.Fatal(err)
	}
	if len(cfg.Route.RuleSet) != 22 {
		t.Fatalf("initial proxy config rule_set count = %d, want 22", len(cfg.Route.RuleSet))
	}
	if !strings.Contains(string(built[0].Config), `"blocked.example"`) ||
		!strings.Contains(string(built[0].Config), `"lkfl2.nalog.ru"`) ||
		!strings.Contains(string(built[0].Config), `"action": "resolve"`) {
		t.Fatalf("initial proxy config did not use restored routing/firewall:\n%s", built[0].Config)
	}
}
