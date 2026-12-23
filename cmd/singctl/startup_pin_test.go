package main

import (
	"context"
	"encoding/json"
	"os"
	"testing"

	"singctl/internal/app"
	"singctl/internal/core"
	"singctl/internal/profile"
	"singctl/internal/protocol/all"
	"singctl/internal/sub"
)

type startupFetcher struct{ links []string }

func (f startupFetcher) Fetch(context.Context, string) (sub.Result, error) {
	return sub.Result{Links: f.links}, nil
}

func TestStartupSubBootstrap_DoesNotOverwriteProfileOrClearDeferredPin(t *testing.T) {
	ctx := context.Background()
	home := t.TempDir()
	store := profile.NewStore(profile.OSFS{}, home, os.Getuid(), os.Getgid())
	manual := "vless://4ce58870-27d3-489b-87a0-3109db4fb919@192.0.2.9:443?security=tls#Manual"
	subA := "vless://4ce58870-27d3-489b-87a0-3109db4fb919@192.0.2.1:443?security=tls#SubA"
	subB := "vless://4ce58870-27d3-489b-87a0-3109db4fb919@192.0.2.2:443?security=tls#SubB"
	reg := all.Registry()
	pSubB, err := reg.Parse(subB)
	if err != nil {
		t.Fatal(err)
	}
	pin := reg.NodeIdentity(pSubB)
	if len(pin) != 128 {
		t.Fatalf("pin token length = %d, want 128", len(pin))
	}
	if err := store.Save(manual); err != nil {
		t.Fatal(err)
	}
	if err := store.SaveProxyPin(pin); err != nil {
		t.Fatal(err)
	}

	ff := core.NewFakeFactory()
	executor := app.NewExecutor(ff.Factory(), reg, stubProber{}, stubRoutes{}, make(chan any, 32))
	executor.SetSubscriptionDeps(startupFetcher{links: []string{subA, subB}}, nil)

	// --sub bootstrap runs before persistence hooks are installed and before
	// the stored pin is restored: it must not overwrite the saved manual key
	// or treat the intermediate subscription-only list as a missing pin.
	bootstrapSubscriptions(executor, []string{"https://panel.example/sub"})
	if got, err := store.Load(); err != nil || got != manual {
		t.Fatalf("saved manual profile after --sub bootstrap = (%q,%v), want %q", got, err, manual)
	}
	if got, err := store.LoadProxyPin(); err != nil || got != pin {
		t.Fatalf("stored pin after --sub bootstrap = (%q,%v), want %q", got, err, pin)
	}

	restoreStartupPersistence(executor, store, false, pin)
	if got, err := store.LoadProxyPin(); err != nil || got != pin {
		t.Fatalf("restored pin unexpectedly changed: (%q,%v)", got, err)
	}

	// First combined load (manual + restored subscriptions) applies the pin to
	// SubB at proxy-2 and keeps the pin stored.
	if err := executor.LoadLink(ctx, manual); err != nil {
		t.Fatalf("LoadLink manual: %v", err)
	}
	if err := executor.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy: %v", err)
	}
	if got, err := store.LoadProxyPin(); err != nil || got != pin {
		t.Fatalf("pin after combined load = (%q,%v), want %q", got, err, pin)
	}
	if got, err := store.Load(); err != nil || got != manual {
		t.Fatalf("manual profile after combined load = (%q,%v), want %q", got, err, manual)
	}
	built := ff.BuiltFor("proxy")
	if len(built) == 0 {
		t.Fatal("no proxy config built")
	}
	var doc struct {
		Outbounds []map[string]any `json:"outbounds"`
	}
	if err := json.Unmarshal(built[len(built)-1].Config, &doc); err != nil {
		t.Fatalf("decode built proxy config: %v", err)
	}
	defaultTag := ""
	for _, ob := range doc.Outbounds {
		if ob["type"] == "selector" && ob["tag"] == "proxy" {
			defaultTag, _ = ob["default"].(string)
		}
	}
	if defaultTag != "proxy-2" {
		t.Fatalf("combined startup selector default = %q, want proxy-2 (pinned SubB)", defaultTag)
	}
}
