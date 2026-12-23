package app

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"singctl/internal/core"
	"singctl/internal/sub"
)

func newSelectionExecutor(t *testing.T) (*Executor, *core.FakeFactory) {
	t.Helper()
	ff := core.NewFakeFactory()
	e := NewExecutor(ff.Factory(), testRegistry, fakeProber{}, fakeRoutes{}, make(chan any, 32))
	e.store = newAppStore(filepath.Join(t.TempDir(), "proxied-apps.json"))
	return e, ff
}

func x5Link(host, port, uuid, label string) string {
	return fmt.Sprintf("vless://%s@%s:%s?security=tls#%s", uuid, host, port, label)
}

func linkIdentity(t *testing.T, raw string) string {
	t.Helper()
	p, err := testRegistry.Parse(raw)
	if err != nil {
		t.Fatalf("Parse(%q): %v", raw, err)
	}
	return testRegistry.NodeIdentity(p)
}

func linkExactOnlyIdentity(t *testing.T, raw string) string {
	t.Helper()
	p, err := testRegistry.Parse(raw)
	if err != nil {
		t.Fatalf("Parse(%q): %v", raw, err)
	}
	return testRegistry.NodeFingerprints(p).ExactOnlyToken()
}

func latestProxyConfigDoc(t *testing.T, ff *core.FakeFactory) map[string]any {
	t.Helper()
	built := ff.BuiltFor("proxy")
	if len(built) == 0 {
		t.Fatal("no proxy core was built")
	}
	var doc map[string]any
	if err := json.Unmarshal(built[len(built)-1].Config, &doc); err != nil {
		t.Fatalf("decode generated proxy config: %v", err)
	}
	return doc
}

func selectorOutbound(t *testing.T, doc map[string]any) map[string]any {
	t.Helper()
	outbounds, _ := doc["outbounds"].([]any)
	for _, raw := range outbounds {
		ob, ok := raw.(map[string]any)
		if !ok {
			continue
		}
		if ob["type"] == "selector" && ob["tag"] == "proxy" {
			return ob
		}
	}
	t.Fatalf("no selector outbound tagged proxy in generated config: %v", doc["outbounds"])
	return nil
}

func selectorDefault(t *testing.T, doc map[string]any) string {
	t.Helper()
	s, _ := selectorOutbound(t, doc)["default"].(string)
	return s
}

func selectorMembers(t *testing.T, doc map[string]any) []string {
	t.Helper()
	raw, _ := selectorOutbound(t, doc)["outbounds"].([]any)
	out := make([]string, 0, len(raw))
	for _, v := range raw {
		if s, ok := v.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

func assertConfigCacheDisabled(t *testing.T, doc map[string]any) {
	t.Helper()
	exp, _ := doc["experimental"].(map[string]any)
	cache, _ := exp["cache_file"].(map[string]any)
	enabled, ok := cache["enabled"].(bool)
	if !ok || enabled {
		t.Fatalf("cache_file.enabled = %v (present=%v), want false", cache["enabled"], ok)
	}
}

func assertSelectorInterrupts(t *testing.T, doc map[string]any) {
	t.Helper()
	if got, _ := selectorOutbound(t, doc)["interrupt_exist_connections"].(bool); !got {
		t.Fatalf("selector interrupt_exist_connections = %v, want true", selectorOutbound(t, doc)["interrupt_exist_connections"])
	}
}

func reloadAndEnableProxy(t *testing.T, e *Executor, rawLinks ...string) {
	t.Helper()
	ctx := context.Background()
	if len(rawLinks) > 0 {
		if err := e.LoadLink(ctx, strings.Join(rawLinks, "\n")); err != nil {
			t.Fatalf("LoadLink: %v", err)
		}
	} else if err := e.Reload(ctx); err != nil {
		t.Fatalf("Reload: %v", err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy: %v", err)
	}
}

func TestSelectProxy_PersistsOpaqueNodeIdentity_StableAcrossReorderRenameAndKeyRefresh(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	c := x5Link("192.0.2.3", "443", "11111111-2222-3333-4444-555555555555", "Gamma")
	bID := linkIdentity(t, b)

	var saved []string
	e.SetProxyPinSaver(func(id string) error {
		saved = append(saved, id)
		return nil
	})
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")

	reloadAndEnableProxy(t, e, a, b, c)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default with no pin = %q, want auto", got)
	}
	assertConfigCacheDisabled(t, latestProxyConfigDoc(t, ff))
	assertSelectorInterrupts(t, latestProxyConfigDoc(t, ff))

	if err := e.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy(proxy-1): %v", err)
	}
	if len(puts) != 1 || puts[0].Group != "proxy" || puts[0].Name != "proxy-1" {
		t.Fatalf("PUT calls = %+v, want one PUT proxy/proxy-1", puts)
	}
	if len(saved) != 1 || saved[0] != bID {
		t.Fatalf("saved pins = %v, want [%s]", saved, bID)
	}
	if strings.Contains(saved[0], "192.0.2.2") || strings.Contains(saved[0], "4ce58870") || strings.Contains(saved[0], "vless") {
		t.Fatalf("persisted identity leaked endpoint/credential material: %q", saved[0])
	}

	// Reorder: B moves from proxy-1 to proxy-2; the pin still follows B.
	reloadAndEnableProxy(t, e, c, a, b)
	doc := latestProxyConfigDoc(t, ff)
	if got := selectorDefault(t, doc); got != "proxy-2" {
		t.Fatalf("after reorder default = %q, want proxy-2", got)
	}
	assertSelectorInterrupts(t, doc)

	// Rename B (same real node) while preserving the running mode.
	if err := e.RenameLink(ctx, 2, "Beta Renamed"); err != nil {
		t.Fatalf("RenameLink: %v", err)
	}
	if !strings.Contains(e.CurrentLinks()[2], "Beta%20Renamed") && !strings.Contains(e.CurrentLinks()[2], "Beta Renamed") {
		t.Logf("renamed link = %q", e.CurrentLinks()[2])
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-2" {
		t.Fatalf("after rename default = %q, want proxy-2", got)
	}
	if len(saved) != 1 || saved[0] != bID {
		t.Fatalf("rename rewrote pin: %v, want unchanged [%s]", saved, bID)
	}

	// Subscription refresh: same endpoint with a new UUID and label, placed
	// first; the identity survives and now resolves to proxy-0.
	bRefreshed := x5Link("192.0.2.2", "443", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "Beta refreshed")
	e2, ff2 := newSelectionExecutor(t)
	e2.SetProxyPinSaver(func(string) error { return nil })
	e2.RestoreProxyPin(bID)
	e2.RestoreSubscriptions([]sub.Subscription{{
		URL:   "https://panel.example/sub",
		Links: []string{bRefreshed, c, a},
	}})
	if err := e2.Reload(ctx); err != nil {
		t.Fatalf("Reload subscription set: %v", err)
	}
	if err := e2.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy: %v", err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff2)); got != "proxy-0" {
		t.Fatalf("after subscription key refresh default = %q, want proxy-0", got)
	}
}

func TestSelectProxy_RestartRestoresPinAndExplicitAutoClearsIt(t *testing.T) {
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	bID := linkIdentity(t, b)

	e1, _ := newSelectionExecutor(t)
	var persisted string
	e1.SetProxyPinSaver(func(id string) error { persisted = id; return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e1.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e1, a, b)
	if err := e1.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy: %v", err)
	}
	if persisted != bID {
		t.Fatalf("persisted pin = %q, want %q", persisted, bID)
	}

	// Simulated daemon restart: new Executor, restore the store value before
	// loading the profile set.
	e2, ff2 := newSelectionExecutor(t)
	e2.RestoreProxyPin(persisted)
	reloadAndEnableProxy(t, e2, a, b)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff2)); got != "proxy-1" {
		t.Fatalf("after restart default = %q, want proxy-1", got)
	}
	var saved2 []string
	e2.SetProxyPinSaver(func(id string) error { saved2 = append(saved2, id); return nil })
	e2.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	if err := e2.SelectProxy(ctx, "auto"); err != nil {
		t.Fatalf("SelectProxy(auto): %v", err)
	}
	if len(saved2) != 1 || saved2[0] != "" {
		t.Fatalf("explicit auto saves = %v, want one empty clear", saved2)
	}
	if last := puts[len(puts)-1]; last.Group != "proxy" || last.Name != "auto" {
		t.Fatalf("last PUT = %+v, want proxy/auto", last)
	}
	reloadAndEnableProxy(t, e2)
	doc := latestProxyConfigDoc(t, ff2)
	if got := selectorDefault(t, doc); got != "auto" {
		t.Fatalf("after explicit auto + reload default = %q, want auto", got)
	}
	assertConfigCacheDisabled(t, doc)
}

func TestSelectProxy_NoSaveHookStillAppliesInMemoryForThisRun(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e, a, b)
	// Deliberately no SetProxyPinSaver: --no-save must not block the live
	// selection or its in-memory use on a reload in this process.
	if err := e.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy without saver: %v", err)
	}
	reloadAndEnableProxy(t, e)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after no-save reload = %q, want proxy-1", got)
	}
}

func TestSelectProxy_PinSurvivesProxyRebindAfterLiveSwitch(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	e.SetProxyPinSaver(func(string) error { return nil })
	reloadAndEnableProxy(t, e, a, b)
	// Live-select B after the initial manager/config were built (initially
	// auto). A later rebind must regenerate the config with B pinned, not
	// revert to the stale auto/previous default.
	if err := e.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy: %v", err)
	}
	if err := e.manager().BindProxyToPhysical(ctx, "en0"); err != nil {
		t.Fatalf("BindProxyToPhysical: %v", err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after proxy rebind = %q, want proxy-1", got)
	}
	if err := e.manager().UnbindProxy(ctx); err != nil {
		t.Fatalf("UnbindProxy: %v", err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after proxy unbind = %q, want proxy-1", got)
	}
	// Manual Stop/disable then re-enable in the same run keeps the durable pin.
	if err := e.Stop(ctx); err != nil {
		t.Fatalf("Stop: %v", err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy after Stop: %v", err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after Stop/EnableProxy = %q, want proxy-1", got)
	}
}

func TestPinnedServerDisappears_SwitchesToAutoWarnsClearsPinAndAcksOnSelection(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	bID := linkIdentity(t, b)
	aID := linkIdentity(t, a)
	logPath := filepath.Join(t.TempDir(), "singbox.log")
	e.SetLogPath(logPath)

	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	e.RestoreProxyPin(bID)

	// Initially the pinned node exists -> selector defaults to it.
	reloadAndEnableProxy(t, e, a, b)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("initial pinned default = %q, want proxy-1", got)
	}

	// B disappears, only A remains: the pin is cleared/persisted and actual
	// state becomes Auto, with no fail-closed block member or fake pin.
	reloadAndEnableProxy(t, e, a)
	if len(saved) != 1 || saved[0] != "" {
		t.Fatalf("saved pins on disappearance = %v, want one empty clear", saved)
	}
	doc := latestProxyConfigDoc(t, ff)
	if got := selectorDefault(t, doc); got != "auto" {
		t.Fatalf("missing-pin default = %q, want auto", got)
	}
	members := selectorMembers(t, doc)
	if len(members) != 2 || members[0] != "auto" || members[1] != "proxy-0" {
		t.Fatalf("selector members = %v, want [auto proxy-0] (single remaining node, no block)", members)
	}
	outbounds, _ := doc["outbounds"].([]any)
	for _, raw := range outbounds {
		ob, _ := raw.(map[string]any)
		if ob["type"] == "block" {
			t.Fatalf("disappearance config must not contain obsolete block member: %v", outbounds)
		}
	}
	assertConfigCacheDisabled(t, doc)
	assertSelectorInterrupts(t, doc)

	// Reporting does not depend on the Clash API being reachable, and the
	// warning (with known replacement name/tag) persists across polling.
	for poll := 0; poll < 2; poll++ {
		gOffline, err := e.ProxyGroup(ctx)
		if err != nil {
			t.Fatalf("ProxyGroup poll %d with no Clash API: %v", poll, err)
		}
		if !gOffline.Available || !gOffline.Auto || gOffline.Selected != "proxy-0" {
			t.Fatalf("offline ProxyGroup poll %d = %+v, want Available+Auto Selected proxy-0", poll, gOffline)
		}
		if gOffline.Warning == "" || !strings.Contains(gOffline.Warning, "Alpha") || !strings.Contains(gOffline.Warning, "proxy-0") {
			t.Fatalf("offline warning = %q, want replacement name+tag", gOffline.Warning)
		}
		data, err := json.Marshal(gOffline)
		if err != nil {
			t.Fatal(err)
		}
		if strings.Contains(string(data), "pin_missing") {
			t.Fatalf("PROXY-GROUP must not emit pin_missing key: %s", data)
		}
	}

	// A reload of the same surviving set keeps the warning and does not
	// rewrite/clear anything again.
	reloadAndEnableProxy(t, e, a)
	if len(saved) != 1 {
		t.Fatalf("reload while warning active rewrote pins: %v", saved)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after warning reload = %q, want auto", got)
	}

	// Live Clash report also shows Auto + warning + replacement member.
	const proxiesJSON = `{"proxies":{
		"proxy":{"type":"Selector","now":"auto","all":["auto","proxy-0"]},
		"auto":{"type":"URLTest","now":"proxy-0","all":["proxy-0"]},
		"proxy-0":{"history":[{"delay":17}]}
	}}`
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, proxiesJSON, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	g, err := e.ProxyGroup(ctx)
	if err != nil {
		t.Fatalf("ProxyGroup: %v", err)
	}
	if !g.Available || !g.Auto || g.Selected != "proxy-0" || g.Warning == "" {
		t.Fatalf("ProxyGroup = %+v, want Available+Auto Selected proxy-0 + Warning", g)
	}
	if !strings.Contains(g.Warning, "Alpha") || !strings.Contains(g.Warning, "proxy-0") {
		t.Fatalf("Warning = %q, want replacement name+tag", g.Warning)
	}
	if len(g.Members) != 1 || g.Members[0].Tag != "proxy-0" || g.Members[0].Index != 0 || g.Members[0].Name != "Alpha" {
		t.Fatalf("Members = %+v, want only proxy-0 mapped to Alpha", g.Members)
	}

	// Logged notification is sanitized: no host/UUID/label/credential text.
	e.CloseLog()
	logData, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read log: %v", err)
	}
	logText := string(logData)
	if !strings.Contains(logText, "Pinned server is no longer available") {
		t.Fatalf("log missing sanitized warning: %q", logText)
	}
	for _, leaked := range []string{"192.0.2.2", "4ce58870", "Beta", "vless://"} {
		if strings.Contains(logText, leaked) {
			t.Fatalf("log leaked %q: %q", leaked, logText)
		}
	}

	// Next explicit selection acknowledges the warning and pins replacement.
	if err := e.SelectProxy(ctx, "proxy-0"); err != nil {
		t.Fatalf("SelectProxy(proxy-0): %v", err)
	}
	if len(puts) != 1 || puts[0].Name != "proxy-0" {
		t.Fatalf("PUTs = %+v, want proxy-0", puts)
	}
	if len(saved) != 2 || saved[1] != aID {
		t.Fatalf("saved pins = %v, want clear then %s", saved, aID)
	}
	gAfter, err := e.ProxyGroup(ctx)
	if err != nil {
		t.Fatalf("ProxyGroup after selection: %v", err)
	}
	if gAfter.Warning != "" {
		t.Fatalf("warning not cleared by explicit selection: %q", gAfter.Warning)
	}
	reloadAndEnableProxy(t, e)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-0" {
		t.Fatalf("default after replacement selection = %q, want proxy-0", got)
	}
}

func TestPinnedServerDisappears_NoAutoRepinWhenRemovedNodeReturns(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	bID := linkIdentity(t, b)
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	e.RestoreProxyPin(bID)
	reloadAndEnableProxy(t, e, a, b)

	// B disappears -> clear + warn.
	reloadAndEnableProxy(t, e, a)
	if len(saved) != 1 || saved[0] != "" {
		t.Fatalf("saved on disappearance = %v, want one empty clear", saved)
	}
	// B returns: it must NOT be automatically re-pinned; auto remains actual
	// and the warning remains until an explicit selection/ack.
	reloadAndEnableProxy(t, e, a, b)
	doc := latestProxyConfigDoc(t, ff)
	if got := selectorDefault(t, doc); got != "auto" {
		t.Fatalf("default after removed node returned = %q, want auto (no auto-repin)", got)
	}
	if len(saved) != 1 {
		t.Fatalf("returning node rewrote pins: %v", saved)
	}
	g, err := e.ProxyGroup(ctx)
	if err != nil {
		t.Fatalf("ProxyGroup: %v", err)
	}
	if !g.Auto || g.Warning == "" {
		t.Fatalf("ProxyGroup after node returned = %+v, want Auto + retained warning", g)
	}
	// Explicit auto acknowledges the warning without creating a pin.
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	if err := e.SelectProxy(ctx, "auto"); err != nil {
		t.Fatalf("SelectProxy(auto): %v", err)
	}
	g, err = e.ProxyGroup(ctx)
	if err != nil {
		t.Fatalf("ProxyGroup after auto ack: %v", err)
	}
	if g.Warning != "" {
		t.Fatalf("warning after explicit auto ack = %q, want empty", g.Warning)
	}
	reloadAndEnableProxy(t, e)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after auto ack reload = %q, want auto", got)
	}
}

func TestPinnedServerDisappears_SubscriptionFailedFetchPreservesSuccessfulRemovalClears(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	subURL := "https://panel.example/sub"
	bID := linkIdentity(t, b)
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	e.RestoreProxyPin(bID)
	fetcher := newFakeSubFetcher()
	e.SetSubscriptionDeps(fetcher, nil)
	e.RestoreSubscriptions([]sub.Subscription{{URL: subURL, Links: []string{a, b}}})
	if err := e.Reload(ctx); err != nil {
		t.Fatalf("Reload: %v", err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatalf("EnableProxy: %v", err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("initial subscription pin default = %q, want proxy-1", got)
	}

	// Failed fetch: cached link set stays pinned, pin/warning untouched.
	fetcher.set(subURL, sub.Result{}, errors.New("panel timeout"))
	if _, err := e.RefreshSubscriptions(ctx); err == nil {
		t.Fatal("RefreshSubscriptions succeeded on programmed fetch failure")
	}
	if len(saved) != 0 {
		t.Fatalf("failed fetch cleared pin: %v", saved)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after failed fetch = %q, want proxy-1", got)
	}
	if w := e.proxyWarningSnapshot(); w != "" {
		t.Fatalf("failed fetch set warning %q, want none", w)
	}

	// Successful fetch that removes B clears pin + warns and switches auto.
	fetcher.set(subURL, sub.Result{Links: []string{a}}, nil)
	if changed, err := e.RefreshSubscriptions(ctx); err != nil || changed != 1 {
		t.Fatalf("RefreshSubscriptions successful removal = (%d,%v), want (1,nil)", changed, err)
	}
	if len(saved) != 1 || saved[0] != "" {
		t.Fatalf("saved pins after subscription removal = %v, want one empty clear", saved)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after successful subscription removal = %q, want auto", got)
	}
	g, err := e.ProxyGroup(ctx)
	if err != nil {
		t.Fatalf("ProxyGroup after removal: %v", err)
	}
	if !g.Auto || g.Warning == "" {
		t.Fatalf("ProxyGroup after removal = %+v, want Auto + warning", g)
	}
}

func TestZeroNodesDoesNotClearPin_TemporaryEmptyStartupPreserves(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	subURL := "https://panel.example/sub"
	bID := linkIdentity(t, b)
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	e.RestoreProxyPin(bID)
	e.RestoreSubscriptions([]sub.Subscription{{URL: subURL, Links: []string{a, b}}})
	if err := e.Reload(ctx); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("initial default = %q, want proxy-1", got)
	}

	// Empty startup / temporary zero effective nodes: safe no-traffic (no
	// manager links) but the pin is neither cleared nor warned.
	e.RestoreSubscriptions(nil)
	if err := e.Reload(ctx); err != nil {
		t.Fatalf("Reload to zero nodes: %v", err)
	}
	if got := e.CurrentLinks(); len(got) != 0 {
		t.Fatalf("links after zero nodes = %v, want empty", got)
	}
	if len(saved) != 0 {
		t.Fatalf("zero nodes cleared pin: %v", saved)
	}
	if g, err := e.ProxyGroup(ctx); err != nil {
		t.Fatalf("ProxyGroup zero nodes: %v", err)
	} else if g.Available || g.Warning != "" {
		t.Fatalf("ProxyGroup zero nodes = %+v, want unavailable/no warning", g)
	}
	if got := e.StateLabel(); got != "off" {
		t.Fatalf("state after zero nodes = %q, want off (safe no traffic)", got)
	}

	// Subscriptions restored after temporary empty startup: pin still applies.
	e.RestoreSubscriptions([]sub.Subscription{{URL: subURL, Links: []string{a, b}}})
	if err := e.Reload(ctx); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after restore from zero nodes = %q, want proxy-1", got)
	}
	if len(saved) != 0 {
		t.Fatalf("restored pin should not be rewritten: %v", saved)
	}
	if w := e.proxyWarningSnapshot(); w != "" {
		t.Fatalf("restored pin set warning %q, want none", w)
	}
}

func TestRestartWithCombinedManualAndSubscriptionSetsKeepsPin(t *testing.T) {
	manual := x5Link("192.0.2.9", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Manual")
	subA := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "SubA")
	subB := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "SubB")
	pinSubB := linkIdentity(t, subB)
	pinManual := linkIdentity(t, manual)
	for _, tc := range []struct {
		name       string
		pin        string
		wantTag    string
		wantPinned string
	}{
		{"pin in subscription", pinSubB, "proxy-2", subB},
		{"pin in manual", pinManual, "proxy-0", manual},
	} {
		t.Run(tc.name, func(t *testing.T) {
			e, ff := newSelectionExecutor(t)
			var saved []string
			e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
			e.RestoreProxyPin(tc.pin)
			e.RestoreSubscriptions([]sub.Subscription{{URL: "https://panel.example/sub", Links: []string{subA, subB}}})
			reloadAndEnableProxy(t, e, manual)
			if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != tc.wantTag {
				t.Fatalf("default after combined restart = %q, want %s", got, tc.wantTag)
			}
			if len(saved) != 0 {
				t.Fatalf("combined restart rewrote/cleared pin: %v", saved)
			}
			if w := e.proxyWarningSnapshot(); w != "" {
				t.Fatalf("combined restart set warning %q, want none", w)
			}
		})
	}
}

func TestSelectProxy_PersistFailureLeavesRunningSelectionUntouched(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	reloadAndEnableProxy(t, e, a, b)

	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	diskErr := errors.New("disk full")
	saveCalls := 0
	e.SetProxyPinSaver(func(id string) error {
		saveCalls++
		if id != "" {
			return diskErr
		}
		return nil
	})
	err := e.SelectProxy(ctx, "proxy-1")
	if !errors.Is(err, diskErr) {
		t.Fatalf("SelectProxy error = %v, want wrapped %v", err, diskErr)
	}
	if saveCalls != 1 {
		t.Fatalf("save calls = %d, want 1 failed attempt", saveCalls)
	}
	if len(puts) != 0 {
		t.Fatalf("PUT happened despite persist failure: %+v", puts)
	}
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after failed save = %q, want auto", got)
	}
	// A subsequent reload must still see no pin.
	reloadAndEnableProxy(t, e)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after reload = %q, want auto", got)
	}
}

func TestSelectProxy_ClashFailureRollsBackPersistedPin(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	aID := linkIdentity(t, a)
	bID := linkIdentity(t, b)
	e.RestoreProxyPin(aID)
	reloadAndEnableProxy(t, e, a, b)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-0" {
		t.Fatalf("precondition default = %q, want proxy-0", got)
	}

	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPut {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.WriteHeader(http.StatusNotFound)
	}))
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")

	if err := e.SelectProxy(ctx, "proxy-1"); err == nil {
		t.Fatal("SelectProxy succeeded despite Clash API 500")
	}
	if len(saved) != 2 || saved[0] != bID || saved[1] != aID {
		t.Fatalf("persisted sequence = %v, want [%s %s] (new then rollback old)", saved, bID, aID)
	}
	reloadAndEnableProxy(t, e)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-0" {
		t.Fatalf("default after failed live switch = %q, want old pin proxy-0", got)
	}
}

func TestSelectProxy_RejectsNonCanonicalOrOutOfRangeTagsWithoutSideEffects(t *testing.T) {
	e, _ := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e, a, b)

	for _, tag := range []string{"proxy-2", "proxy-9", "proxy-01", "proxy--1", "other", ""} {
		if err := e.SelectProxy(ctx, tag); err == nil {
			t.Errorf("SelectProxy(%q) succeeded, want rejection", tag)
		}
	}
	if len(puts) != 0 || len(saved) != 0 {
		t.Fatalf("invalid tags caused side effects: puts=%+v saves=%v", puts, saved)
	}
}

func TestIdentityCollisionsSameHostPort_ExactAndUnambiguousRotation(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	host := "192.0.2.5"
	a := fmt.Sprintf("vless://4ce58870-27d3-489b-87a0-3109db4fb919@%s:443?type=ws&security=tls&path=%%2Fa#One", host)
	b := fmt.Sprintf("vless://4ce58870-27d3-489b-87a0-3109db4fb919@%s:443?type=ws&security=tls&path=%%2Fb#Two", host)
	bRotated := fmt.Sprintf("vless://aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee@%s:443?type=ws&security=tls&path=%%2Fb#Two-rotated", host)
	if linkIdentity(t, a) == linkIdentity(t, b) {
		t.Fatal("same host:port/protocol with different transport path produced identical identity")
	}
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e, a, b)
	if err := e.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy(proxy-1): %v", err)
	}
	if len(saved) != 1 || saved[0] != linkIdentity(t, b) {
		t.Fatalf("saved pin = %v, want B identity", saved)
	}
	// Reorder: exact match must follow B, not first same-host:port profile.
	reloadAndEnableProxy(t, e, b, a)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-0" {
		t.Fatalf("default after same-host reorder = %q, want proxy-0 (B)", got)
	}
	if g, err := e.ProxyGroup(ctx); err != nil || g.Warning != "" {
		t.Fatalf("warning after same-host reorder = (%+v,%v), want none", g, err)
	}
	// Credential rotation of B while A differs by path: structural match is
	// unambiguous and keeps pin on B (index 1), rebasing the persisted token
	// to B's new exact fingerprint.
	rotatedID := linkIdentity(t, bRotated)
	if rotatedID == linkIdentity(t, b) {
		t.Fatal("rotation should change exact identity token")
	}
	reloadAndEnableProxy(t, e, a, bRotated)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after path-scoped credential rotation = %q, want proxy-1", got)
	}
	if len(saved) != 2 || saved[1] != rotatedID {
		t.Fatalf("rotation saved pins = %v, want rebased %s", saved, rotatedID)
	}
	if g, err := e.ProxyGroup(ctx); err != nil || g.Warning != "" {
		t.Fatalf("warning after rotation = (%+v,%v), want none", g, err)
	}
}

func TestIdentityCollisionsSameHostPort_SameTransportDifferentCredentialsNeverFirst(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	host := "192.0.2.6"
	d1 := fmt.Sprintf("vless://11111111-1111-1111-1111-111111111111@%s:443?type=ws&security=tls&path=%%2Fsame#D1", host)
	d2 := fmt.Sprintf("vless://22222222-2222-2222-2222-222222222222@%s:443?type=ws&security=tls&path=%%2Fsame#D2", host)
	d2Rotated := fmt.Sprintf("vless://33333333-3333-3333-3333-333333333333@%s:443?type=ws&security=tls&path=%%2Fsame#D2-rotated", host)
	if linkIdentity(t, d1) == linkIdentity(t, d2) {
		t.Fatal("different credentials on same host/port/path must have distinct exact identity")
	}
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e, d1, d2)
	if err := e.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy(d2): %v", err)
	}
	if len(saved) != 1 || saved[0] != linkExactOnlyIdentity(t, d2) {
		t.Fatalf("saved pin for shared structural sibling = %v, want exact-only %s", saved, linkExactOnlyIdentity(t, d2))
	}
	// Exact match picks D2 (index 1), never the first duplicate.
	reloadAndEnableProxy(t, e, d1, d2)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("same host/port/path exact match default = %q, want proxy-1", got)
	}
	// Credential rotation makes the structural fingerprint shared by D1 and
	// D2-rotated: the exact-only persisted token cannot fall back, so pin
	// clears and switches to auto with warning, never first/guess.
	reloadAndEnableProxy(t, e, d1, d2Rotated)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("ambiguous collision default = %q, want auto", got)
	}
	if len(saved) != 2 || saved[1] != "" {
		t.Fatalf("saved pins on ambiguous collision = %v, want clear after initial pin", saved)
	}
	if g, err := e.ProxyGroup(ctx); err != nil || g.Warning == "" || !g.Auto {
		t.Fatalf("ProxyGroup after ambiguous collision = (%+v,%v), want Auto + warning", g, err)
	}
}

func TestPinnedSelection_NotClearedByLatencyChangeOrTimeout(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	ctx := context.Background()
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	bID := linkIdentity(t, b)
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	e.RestoreProxyPin(bID)
	reloadAndEnableProxy(t, e, a, b)

	proxiesJSON := `{"proxies":{
		"proxy":{"type":"Selector","now":"proxy-1","all":["auto","proxy-0","proxy-1"]},
		"auto":{"type":"URLTest","now":"proxy-0","all":["proxy-0","proxy-1"]},
		"proxy-0":{"history":[{"delay":10}]},
		"proxy-1":{"history":[{"delay":400,"error":"timeout"}]}
	}}`
	srv := clashProxiesServer(t, proxiesJSON, nil)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	for i := 0; i < 2; i++ {
		g, err := e.ProxyGroup(ctx)
		if err != nil {
			t.Fatalf("ProxyGroup %d: %v", i, err)
		}
		if g.Warning != "" || g.Auto || g.Selected != "proxy-1" {
			t.Fatalf("ProxyGroup %d = %+v, want pinned proxy-1 no warning", i, g)
		}
	}
	if len(saved) != 0 {
		t.Fatalf("latency changes touched pin: %v", saved)
	}
	reloadAndEnableProxy(t, e)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default after latency changes = %q, want proxy-1", got)
	}
}

func TestSharedStructuralPin_ExactOnlySurvivesRestartAndNeverPinsRemainingSibling(t *testing.T) {
	ctx := context.Background()
	host := "192.0.2.7"
	a := fmt.Sprintf("vless://11111111-1111-1111-1111-111111111111@%s:443?type=ws&security=tls&path=%%2Fsame#Alpha", host)
	b := fmt.Sprintf("vless://22222222-2222-2222-2222-222222222222@%s:443?type=ws&security=tls&path=%%2Fsame#Beta", host)
	exactOnlyB := linkExactOnlyIdentity(t, b)
	if exactOnlyB == linkIdentity(t, b) {
		t.Fatal("shared structural selection must persist exact-only, not fallback-capable token")
	}

	e1, _ := newSelectionExecutor(t)
	var saved []string
	e1.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e1.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e1, a, b)
	if err := e1.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy(B): %v", err)
	}
	if len(saved) != 1 || saved[0] != exactOnlyB {
		t.Fatalf("persisted shared-structural selection = %v, want exact-only %s", saved, exactOnlyB)
	}
	persisted := saved[0]

	// Restart with B removed, leaving only A (same host/port/path/structural,
	// different credentials): exact-only token must not fall back to A.
	e2, ff2 := newSelectionExecutor(t)
	var saved2 []string
	e2.SetProxyPinSaver(func(id string) error { saved2 = append(saved2, id); return nil })
	e2.RestoreProxyPin(persisted)
	reloadAndEnableProxy(t, e2, a)
	if len(saved2) != 1 || saved2[0] != "" {
		t.Fatalf("saved after persisted shared-structural disappearance = %v, want [\"\"]", saved2)
	}
	doc := latestProxyConfigDoc(t, ff2)
	if got := selectorDefault(t, doc); got != "auto" {
		t.Fatalf("default after persisted shared-structural disappearance = %q, want auto", got)
	}
	g, err := e2.ProxyGroup(ctx)
	if err != nil {
		t.Fatalf("ProxyGroup: %v", err)
	}
	if !g.Auto || g.Warning == "" || g.Selected != "proxy-0" || len(g.Members) != 1 || g.Members[0].Name != "Alpha" {
		t.Fatalf("ProxyGroup = %+v, want Auto + warning + only Alpha as automatic result", g)
	}
}

func TestSharedStructuralSiblingAddedLater_RebasesPersistedPinToExactOnly(t *testing.T) {
	ctx := context.Background()
	host := "192.0.2.8"
	b := fmt.Sprintf("vless://22222222-2222-2222-2222-222222222222@%s:443?type=ws&security=tls&path=%%2Fsame#Beta", host)
	aSibling := fmt.Sprintf("vless://11111111-1111-1111-1111-111111111111@%s:443?type=ws&security=tls&path=%%2Fsame#Alpha", host)
	c := x5Link("192.0.2.9", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Gamma")

	e, ff := newSelectionExecutor(t)
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")

	// Initially B is structurally unique among B+C -> full fallback-capable pin.
	reloadAndEnableProxy(t, e, b, c)
	if err := e.SelectProxy(ctx, "proxy-0"); err != nil {
		t.Fatalf("SelectProxy(B): %v", err)
	}
	if len(saved) != 1 || saved[0] != linkIdentity(t, b) {
		t.Fatalf("initial unique pin = %v, want full %s", saved, linkIdentity(t, b))
	}
	// A sibling with same structural shape and different credentials arrives.
	// Exact match still finds B uniquely, but persisted pin must be downgraded
	// to exact-only before restart.
	reloadAndEnableProxy(t, e, aSibling, b, c)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "proxy-1" {
		t.Fatalf("default with new sibling = %q, want proxy-1 (B)", got)
	}
	exactOnlyB := linkExactOnlyIdentity(t, b)
	if len(saved) != 2 || saved[1] != exactOnlyB {
		t.Fatalf("saved after sibling arrival = %v, want rebased exact-only %s", saved, exactOnlyB)
	}
	if g, err := e.ProxyGroup(ctx); err != nil || g.Warning != "" {
		t.Fatalf("warning after sibling arrival = (%+v,%v), want none", g, err)
	}
	// B leaves; A sibling remains. Exact-only cannot fall back to A.
	reloadAndEnableProxy(t, e, aSibling, c)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after B leaves with sibling remaining = %q, want auto", got)
	}
	if len(saved) != 3 || saved[2] != "" {
		t.Fatalf("saved after B leaves = %v, want clear", saved)
	}
}

func TestDuplicateExactIdentity_NeverChoosesFirst(t *testing.T) {
	ctx := context.Background()
	a := x5Link("192.0.2.10", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "DupOne")
	b := x5Link("192.0.2.10", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "DupTwo")
	e, ff := newSelectionExecutor(t)
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	var puts []struct{ Group, Name string }
	srv := clashProxiesServer(t, `{"proxies":{}}`, &puts)
	defer srv.Close()
	e.SetClashAPI(strings.TrimPrefix(srv.URL, "http://"), "")
	reloadAndEnableProxy(t, e, a, b)
	if err := e.SelectProxy(ctx, "proxy-1"); err != nil {
		t.Fatalf("SelectProxy(duplicate): %v", err)
	}
	if len(saved) != 1 || saved[0] != linkExactOnlyIdentity(t, b) {
		t.Fatalf("saved duplicate pin = %v, want exact-only", saved)
	}
	// Both profiles share exact identity too: matching is ambiguous and must
	// switch to Auto + warning instead of choosing either position.
	reloadAndEnableProxy(t, e, a, b)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("duplicate exact identity default = %q, want auto", got)
	}
	if len(saved) != 2 || saved[1] != "" {
		t.Fatalf("saved after duplicate ambiguity = %v, want clear", saved)
	}
	if g, err := e.ProxyGroup(ctx); err != nil || !g.Auto || g.Warning == "" {
		t.Fatalf("ProxyGroup after duplicate ambiguity = (%+v,%v), want Auto + warning", g, err)
	}
}

func TestRestoreProxyPin_IgnoresNonActualTokenFormat(t *testing.T) {
	e, ff := newSelectionExecutor(t)
	a := x5Link("192.0.2.1", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Alpha")
	b := x5Link("192.0.2.2", "443", "4ce58870-27d3-489b-87a0-3109db4fb919", "Beta")
	var saved []string
	e.SetProxyPinSaver(func(id string) error { saved = append(saved, id); return nil })
	// Old hypothetical 64-hex coarse token is not the 1.17.0 format.
	e.RestoreProxyPin(strings.Repeat("a", 64))
	reloadAndEnableProxy(t, e, a, b)
	if got := selectorDefault(t, latestProxyConfigDoc(t, ff)); got != "auto" {
		t.Fatalf("default after invalid restored token = %q, want auto", got)
	}
	if len(saved) != 0 || e.proxyWarningSnapshot() != "" {
		t.Fatalf("invalid token caused pin write/warning: saved=%v warning=%q", saved, e.proxyWarningSnapshot())
	}
}

func TestProxyGroup_MarshalWarningOnly_NoPinMissingKey(t *testing.T) {
	base, err := json.Marshal(ProxyGroup{Available: true, Auto: true, Selected: "proxy-0"})
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(base), "pin_missing") || strings.Contains(string(base), "warning") {
		t.Fatalf("unexpected optional fields in normal ProxyGroup JSON: %s", base)
	}
	warned, err := json.Marshal(ProxyGroup{Available: true, Auto: true, Selected: "proxy-0", Warning: proxyPinMissingAutoWarning, Members: []ProxyMember{}})
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(warned, &decoded); err != nil {
		t.Fatal(err)
	}
	if decoded["warning"] != proxyPinMissingAutoWarning {
		t.Fatalf("warning JSON = %s", warned)
	}
	if _, has := decoded["pin_missing"]; has {
		t.Fatalf("pin_missing key unexpectedly present: %s", warned)
	}
	// The remote client mirror must accept the same optional warning field.
	var remoteGroup struct {
		Warning string `json:"warning"`
	}
	if err := json.Unmarshal(warned, &remoteGroup); err != nil {
		t.Fatalf("decode remote mirror: %v", err)
	}
	if remoteGroup.Warning != proxyPinMissingAutoWarning {
		t.Fatalf("remote mirror = %+v", remoteGroup)
	}
}
