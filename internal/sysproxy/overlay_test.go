package sysproxy

import (
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"reflect"
	"strings"
	"sync"
	"syscall"
	"testing"
)

func TestGeneratePAC_RoutingOverlayBeatsDirectWildcard(t *testing.T) {
	cfg := DefaultConfig()
	cfg.Mode = ModeExclude
	cfg.Direct = []string{"*", "*.ru"}
	cfg.BypassPlainHostnames = false
	cfg.Overlay = &PACOverlay{
		ProxyDomains:  []string{"youtube.com", "blocked.example"},
		ProxyExact:    []string{"exact.example"},
		ProxyKeywords: []string{"tracker"},
		ProxyRegex:    []string{`^ads[0-9]+\.example$`},
		DirectDomains: []string{"direct.example"},
	}
	pac, err := GeneratePAC(cfg)
	if err != nil {
		t.Fatal(err)
	}
	overridePos := strings.Index(pac, `var RPD = {`)
	if overridePos < 0 {
		t.Fatalf("routing proxy override block missing:\n%s", pac)
	}
	wildcardPos := strings.Index(pac, `shExpMatch(host, "*")`)
	if wildcardPos < 0 || overridePos > wildcardPos {
		t.Fatalf("routing override must be checked before direct wildcard (override=%d wildcard=%d)\n%s", overridePos, wildcardPos, pac)
	}
	for _, want := range []string{
		`"youtube.com": 1`, `"blocked.example": 1`, `return PROXY;`,
		`if (host === "exact.example") return PROXY;`,
		`host.indexOf("tracker")`, `new RegExp("^ads[0-9]+\\.example$", "i")`,
		`var RDD = {`, `"direct.example": 1`, `return DIRECT;`,
	} {
		if !strings.Contains(pac, want) {
			t.Errorf("PAC missing %q\n%s", want, pac)
		}
	}
	// GeoIP/IP entries never enter the PAC: no isInNet from routing overlay
	// (DefaultConfig direct CIDRs are absent here because we replaced Direct).
	if strings.Contains(pac, "isInNet") {
		t.Errorf("unexpected CIDR/GeoIP matching in PAC:\n%s", pac)
	}

}

func TestMatchesOverlayPrecedence(t *testing.T) {
	cfg := DefaultConfig()
	cfg.Mode = ModeExclude
	cfg.Direct = []string{"*", "*.ru"}
	cfg.BypassPlainHostnames = false
	cfg.Overlay = &PACOverlay{
		ProxyDomains:  []string{"youtube.com", "blocked.example"},
		ProxyExact:    []string{"exact.example"},
		ProxyKeywords: []string{"tracker"},
		ProxyRegex:    []string{`^ads[0-9]+\.example$`},
		DirectDomains: []string{"direct.example"},
	}
	// Proxy/block routing profile overrides must not be classified DIRECT,
	// even though "*" would match everything.
	for _, host := range []string{"youtube.com", "www.youtube.com", "blocked.example", "exact.example", "my-tracker.example", "ads42.example"} {
		if MatchesExcludeDirect(cfg, host) {
			t.Errorf("MatchesExcludeDirect(%q) = true, override must go to daemon", host)
		}
	}
	// Other matches, including the direct wildcard and routing-profile direct
	// domains, stay DIRECT.
	for _, host := range []string{"example.ru", "other.example", "direct.example", "sub.direct.example"} {
		if !MatchesExcludeDirect(cfg, host) {
			t.Errorf("MatchesExcludeDirect(%q) = false, want DIRECT", host)
		}
	}
	// Include mode still sends routing proxy overrides to the daemon.
	if !MatchesIncludeProxy(cfg, "youtube.com") || !MatchesIncludeProxy(cfg, "my-tracker.example") {
		t.Error("include mode did not proxy routing override")
	}
	if MatchesIncludeProxy(cfg, "other.example") {
		t.Error("include mode proxied unrelated host")
	}
}

func TestManager_RoutingOverlayUpdatesPACAndBypassList(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()
	m.StageRoutingOverlay(PACOverlay{
		ProxyDomains:  []string{"youtube.example"},
		DirectDomains: []string{"direct.example"},
	})
	cfg := testExcludeConfig()
	cfg.Direct = []string{"*.ru", "*.local"}
	cfg.BypassPlainHostnames = false
	if err := m.Apply(cfg); err != nil {
		t.Fatalf("Apply: %v", err)
	}
	st := m.Status()
	if st.PACURL == "" || !st.PACServerUp {
		t.Fatalf("PAC not up: %+v", st)
	}
	netState, _ := ns.Status("Wi-Fi")
	if len(netState.BypassDomains) != 0 {
		t.Fatalf("routing overlay must disable OS bypass wildcard to avoid bypassing overrides, got %v", netState.BypassDomains)
	}
	fetchPAC := func() string {
		resp, err := http.Get(st.PACURL)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		body, _ := io.ReadAll(resp.Body)
		return string(body)
	}
	body := fetchPAC()
	for _, want := range []string{"youtube.example", "direct.example", `shExpMatch(host, "*.ru")`} {
		if !strings.Contains(body, want) {
			t.Errorf("initial PAC missing %q:\n%s", want, body)
		}
	}
	// Updating the overlay while the proxy is active regenerates the served
	// PAC immediately.
	if err := m.UpdateRoutingOverlay(PACOverlay{ProxyDomains: []string{"new.example"}}); err != nil {
		t.Fatalf("UpdateRoutingOverlay: %v", err)
	}
	body = fetchPAC()
	if !strings.Contains(body, "new.example") || strings.Contains(body, "youtube.example") {
		t.Fatalf("updated PAC did not switch overlay:\n%s", body)
	}
	// Clearing the overlay restores the ordinary bypass list.
	if err := m.UpdateRoutingOverlay(PACOverlay{}); err != nil {
		t.Fatalf("clear overlay: %v", err)
	}
	netState, _ = ns.Status("Wi-Fi")
	if len(netState.BypassDomains) == 0 {
		t.Fatal("clearing overlay did not restore bypass domains")
	}
	body = fetchPAC()
	if strings.Contains(body, "new.example") {
		t.Fatalf("cleared PAC still contains overlay:\n%s", body)
	}
}

type failNextAutoNetwork struct {
	*fakeNetworkSetup
	mu       sync.Mutex
	failNext bool
}

func (n *failNextAutoNetwork) SetAutoProxyURL(service, url string) error {
	n.mu.Lock()
	if n.failNext {
		n.failNext = false
		n.mu.Unlock()
		return errors.New("injected SetAutoProxyURL failure")
	}
	n.mu.Unlock()
	return n.fakeNetworkSetup.SetAutoProxyURL(service, url)
}

func TestManager_UpdateRoutingOverlayIsTransactional(t *testing.T) {
	ns := &failNextAutoNetwork{fakeNetworkSetup: newFakeNetworkSetup()}
	m := NewManager(ns)
	defer m.Close()
	m.StageRoutingOverlay(PACOverlay{ProxyDomains: []string{"old.example"}})
	cfg := testExcludeConfig()
	cfg.Direct = []string{"*.ru"}
	cfg.BypassPlainHostnames = false
	if err := m.Apply(cfg); err != nil {
		t.Fatalf("initial Apply: %v", err)
	}
	oldURL := m.Status().PACURL
	oldBody := func() string {
		resp, err := http.Get(oldURL)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		data, _ := io.ReadAll(resp.Body)
		return string(data)
	}()
	if !strings.Contains(oldBody, "old.example") {
		t.Fatal("baseline PAC missing old overlay")
	}
	netBefore, _ := ns.Status("Wi-Fi")

	ns.mu.Lock()
	ns.failNext = true
	ns.mu.Unlock()
	err := m.UpdateRoutingOverlay(PACOverlay{ProxyDomains: []string{"new.example"}})
	if err == nil || !strings.Contains(err.Error(), "injected SetAutoProxyURL failure") {
		t.Fatalf("UpdateRoutingOverlay error = %v", err)
	}
	if gotURL := m.Status().PACURL; gotURL != oldURL {
		t.Fatalf("failed overlay update changed PAC URL %q -> %q", oldURL, gotURL)
	}
	postFailure := func() string {
		resp, err := http.Get(oldURL)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		data, _ := io.ReadAll(resp.Body)
		return string(data)
	}()
	if strings.Contains(postFailure, "new.example") || !strings.Contains(postFailure, "old.example") {
		t.Fatalf("failed overlay update changed served PAC body:\n%s", postFailure)
	}
	netAfter, _ := ns.Status("Wi-Fi")
	if !reflect.DeepEqual(netAfter, netBefore) {
		t.Fatalf("failed overlay update changed system proxy state:\n got %+v\nwant %+v", netAfter, netBefore)
	}
	// The old overlay must still be the manager's staged overlay: a subsequent
	// valid update succeeds and switches the served body.
	if err := m.UpdateRoutingOverlay(PACOverlay{ProxyDomains: []string{"new.example"}}); err != nil {
		t.Fatalf("subsequent overlay update: %v", err)
	}
	url := m.Status().PACURL
	resp, err := http.Get(url)
	if err != nil {
		t.Fatal(err)
	}
	data, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if !strings.Contains(string(data), "new.example") || strings.Contains(string(data), "old.example") {
		t.Fatalf("valid overlay update did not replace body:\n%s", data)
	}
}

func TestManager_StaleEphemeralPACCleanupWithRoutingOverlayEmptyBypass(t *testing.T) {
	_, closedPort := closedLegacyEphemeralAddr(t)
	staleURL := fmt.Sprintf("http://127.0.0.1:%d/proxy.pac", closedPort)
	ns := newFakeNetworkSetup()
	ns.autoEnabled["Wi-Fi"] = true
	ns.autoURL["Wi-Fi"] = staleURL
	// Routing overlay suppresses the OS bypass list to empty.
	ns.bypassDomains["Wi-Fi"] = nil
	oldDial := dialPACProbe
	dialPACProbe = func(string) (net.Conn, error) { return nil, syscall.ECONNREFUSED }
	defer func() { dialPACProbe = oldDial }()

	m := NewManager(ns)
	defer m.Close()
	m.StageRoutingOverlay(PACOverlay{ProxyDomains: []string{"pinned.example"}})
	cfg := Config{
		Mode: ModeExclude, Host: "127.0.0.1", Port: 2080, Service: "Wi-Fi",
		PACPort: 0, Direct: []string{"*.ru"},
	}
	if err := m.Suspend(); err != nil {
		t.Fatal(err)
	}
	if err := m.Restore(cfg); err != nil {
		t.Fatalf("Restore: %v", err)
	}
	got, _ := ns.Status("Wi-Fi")
	if got.AutoProxyEnabled {
		t.Fatalf("stale PAC with overlay-suppressed empty bypass was not disabled: %+v", got)
	}
	if got.AutoProxyURL != staleURL || len(got.BypassDomains) != 0 {
		t.Fatalf("cleanup did not preserve reversible disabled URL/bypass: %+v", got)
	}
}
