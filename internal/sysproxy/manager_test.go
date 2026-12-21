package sysproxy

import (
	"encoding/json"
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

// fakeNetworkSetup is an in-memory NetworkSetup for Manager tests: no
// `networksetup` binary, no macOS, no root. calls records every method
// invocation in order, so tests can assert exactly what Manager did (and, as
// importantly, did NOT do).
type fakeNetworkSetup struct {
	mu    sync.Mutex
	calls []string

	autoURL       map[string]string
	autoEnabled   map[string]bool
	webEnabled    map[string]bool
	secureEnabled map[string]bool
	bypassDomains map[string][]string
}

type failingNetworkSetup struct {
	*fakeNetworkSetup
	failAuto   bool
	failBypass bool
}

func (f *failingNetworkSetup) SetAutoProxyURL(service, url string) error {
	if f.failAuto {
		return errors.New("injected SetAutoProxyURL failure")
	}
	return f.fakeNetworkSetup.SetAutoProxyURL(service, url)
}

func (f *failingNetworkSetup) SetBypassDomains(service string, domains []string) error {
	if f.failBypass {
		return errors.New("injected SetBypassDomains failure")
	}
	return f.fakeNetworkSetup.SetBypassDomains(service, domains)
}

func newFakeNetworkSetup() *fakeNetworkSetup {
	return &fakeNetworkSetup{
		autoURL:       map[string]string{},
		autoEnabled:   map[string]bool{},
		webEnabled:    map[string]bool{},
		secureEnabled: map[string]bool{},
		bypassDomains: map[string][]string{},
	}
}

func (f *fakeNetworkSetup) record(call string) {
	f.calls = append(f.calls, call)
}

func (f *fakeNetworkSetup) SetAutoProxyURL(service, url string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.record("SetAutoProxyURL " + service + " " + url)
	f.autoURL[service] = url
	f.autoEnabled[service] = true
	return nil
}

func (f *fakeNetworkSetup) DisableAutoProxy(service string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.record("DisableAutoProxy " + service)
	f.autoEnabled[service] = false
	return nil
}

func (f *fakeNetworkSetup) DisableWebProxy(service string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.record("DisableWebProxy " + service)
	f.webEnabled[service] = false
	f.secureEnabled[service] = false
	return nil
}

func (f *fakeNetworkSetup) SetBypassDomains(service string, domains []string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.record("SetBypassDomains " + service + " " + strings.Join(domains, ","))
	if len(domains) == 0 {
		delete(f.bypassDomains, service)
	} else {
		f.bypassDomains[service] = append([]string(nil), domains...)
	}
	return nil
}

func (f *fakeNetworkSetup) Status(service string) (State, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return State{
		AutoProxyEnabled:      f.autoEnabled[service],
		AutoProxyURL:          f.autoURL[service],
		WebProxyEnabled:       f.webEnabled[service],
		SecureWebProxyEnabled: f.secureEnabled[service],
		BypassDomains:         append([]string(nil), f.bypassDomains[service]...),
	}, nil
}

func (f *fakeNetworkSetup) Services() ([]string, error) {
	return []string{"Wi-Fi", "Ethernet"}, nil
}

func (f *fakeNetworkSetup) callLog() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.calls...)
}

func testIncludeConfig() Config {
	return Config{
		Mode: ModeInclude, Host: "127.0.0.1", Port: 2080,
		Proxy:   []string{"google.com", "openai.com"},
		Service: "Wi-Fi", PACPort: 0, // 0: let the test bind an ephemeral port
	}
}

func testExcludeConfig() Config {
	return Config{
		Mode: ModeExclude, Host: "127.0.0.1", Port: 2080,
		Direct:  []string{"vk.com"},
		Service: "Wi-Fi", PACPort: 0,
		BypassPlainHostnames: true,
	}
}

func TestManager_Apply_Off_DisablesAutoAndWebProxy(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)

	// Go through include mode first so there is something to turn off, then
	// verify ModeOff disables BOTH mechanisms (the task's explicit test
	// requirement).
	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply(include): %v", err)
	}
	defer m.Close()

	if err := m.Apply(Config{Mode: ModeOff, Service: "Wi-Fi"}); err != nil {
		t.Fatalf("Apply(off): %v", err)
	}

	calls := ns.callLog()
	var sawDisableAuto, sawDisableWeb bool
	for _, c := range calls {
		if strings.HasPrefix(c, "DisableAutoProxy Wi-Fi") {
			sawDisableAuto = true
		}
		if strings.HasPrefix(c, "DisableWebProxy Wi-Fi") {
			sawDisableWeb = true
		}
	}
	if !sawDisableAuto {
		t.Errorf("Apply(off) did not call DisableAutoProxy; calls = %v", calls)
	}
	if !sawDisableWeb {
		t.Errorf("Apply(off) did not call DisableWebProxy; calls = %v", calls)
	}

	st, _ := ns.Status("Wi-Fi")
	if st.AutoProxyEnabled {
		t.Error("after Apply(off), auto proxy still enabled")
	}
}

func TestManager_Apply_InvalidConfig_AppliesNothing(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)

	bad := Config{Mode: "bogus", Service: "Wi-Fi"}
	if err := m.Apply(bad); err == nil {
		t.Fatal("Apply(invalid) should error")
	}
	if calls := ns.callLog(); len(calls) != 0 {
		t.Errorf("Apply(invalid) touched NetworkSetup: %v", calls)
	}
	if got := m.Config(); got.Mode != ModeOff {
		t.Errorf("Apply(invalid) changed the live config to %+v, want unchanged ModeOff default", got)
	}

	// Same for a structurally-valid-but-incomplete include config (no domains).
	if err := m.Apply(Config{Mode: ModeInclude, Host: "127.0.0.1", Port: 2080, Service: "Wi-Fi", PACPort: 21080}); err == nil {
		t.Fatal("Apply(include, no domains) should error")
	}
	if calls := ns.callLog(); len(calls) != 0 {
		t.Errorf("Apply(include, no domains) touched NetworkSetup: %v", calls)
	}
}

func TestManager_Apply_Include_SetsAutoProxyURLToPACServer(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply: %v", err)
	}

	st, _ := ns.Status("Wi-Fi")
	if !st.AutoProxyEnabled {
		t.Error("auto proxy not enabled after Apply(include)")
	}
	if !strings.HasSuffix(st.AutoProxyURL, "/proxy.pac") {
		t.Errorf("AutoProxyURL = %q, want it to end in /proxy.pac", st.AutoProxyURL)
	}
	if st.WebProxyEnabled {
		t.Error("manual web proxy should be disabled once a PAC is applied")
	}

	// The PAC server should actually be serving the generated PAC.
	status := m.Status()
	if status.PACURL != st.AutoProxyURL {
		t.Errorf("Status().PACURL = %q, want %q", status.PACURL, st.AutoProxyURL)
	}
	if !status.PACServerUp {
		t.Error("Status().PACServerUp = false, want true once Apply(include) has run")
	}
	if status.DomainCount != 2 {
		t.Errorf("Status().DomainCount = %d, want 2", status.DomainCount)
	}
	updated := testIncludeConfig()
	updated.Proxy = []string{"updated.example"}
	if err := m.Apply(updated); err != nil {
		t.Fatalf("Apply(updated include): %v", err)
	}
	if got := m.Status().PACURL; got != status.PACURL {
		t.Errorf("same-port update changed PAC URL from %q to %q", status.PACURL, got)
	}
	resp, err := http.Get(status.PACURL)
	if err != nil {
		t.Fatalf("GET updated PAC: %v", err)
	}
	body, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if !strings.Contains(string(body), "updated.example") {
		t.Errorf("updated PAC body does not contain new rule: %q", string(body))
	}
}

func TestManager_Apply_Exclude_DomainCountUsesDirect(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testExcludeConfig()); err != nil {
		t.Fatalf("Apply: %v", err)
	}
	if got := m.Status().DomainCount; got != 1 {
		t.Errorf("DomainCount = %d, want 1 (Direct)", got)
	}
}

// TestManager_Apply_SetsBypassDomains_FromDirect pins gap #1: Apply must
// pass the domain/glob-shaped Direct entries to NetworkSetup.SetBypassDomains
// — a CIDR entry (10.0.0.0/8 below) must NOT be forwarded, since macOS
// bypass lists take hosts/domains, not CIDRs.
func TestManager_Apply_SetsBypassDomains_FromDirect(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	cfg := testExcludeConfig()
	cfg.Direct = []string{"vk.com", "*.ru", "10.0.0.0/8"}
	if err := m.Apply(cfg); err != nil {
		t.Fatalf("Apply: %v", err)
	}

	st, _ := ns.Status("Wi-Fi")
	want := []string{"vk.com", "*.ru"}
	if !reflect.DeepEqual(st.BypassDomains, want) {
		t.Errorf("BypassDomains = %v, want %v (CIDR entry excluded)", st.BypassDomains, want)
	}
}

// TestManager_Apply_Off_ClearsBypassDomains pins the other half of gap #1:
// switching to ModeOff must clear the bypass-domain list, not just leave
// whatever a prior include/exclude Apply set.
func TestManager_Apply_Off_ClearsBypassDomains(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	cfg := testExcludeConfig()
	cfg.Direct = []string{"vk.com"}
	if err := m.Apply(cfg); err != nil {
		t.Fatalf("Apply(exclude): %v", err)
	}
	if st, _ := ns.Status("Wi-Fi"); len(st.BypassDomains) == 0 {
		t.Fatal("precondition failed: bypass domains not set after Apply(exclude)")
	}

	if err := m.Apply(Config{Mode: ModeOff, Service: "Wi-Fi"}); err != nil {
		t.Fatalf("Apply(off): %v", err)
	}
	st, _ := ns.Status("Wi-Fi")
	if len(st.BypassDomains) != 0 {
		t.Errorf("BypassDomains after Apply(off) = %v, want empty (cleared)", st.BypassDomains)
	}
}

func TestManager_Import_PlainDomainList_AppliesMergedConfig(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	// Seed a base include config so the import has something to merge onto.
	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply: %v", err)
	}

	if err := m.Import([]byte("newdomain.com\n")); err != nil {
		t.Fatalf("Import: %v", err)
	}
	got := m.Config()
	if got.Mode != ModeInclude || got.Service != "Wi-Fi" {
		t.Errorf("Import(plain list) changed mode/service: %+v", got)
	}
	if want := []string{"newdomain.com"}; len(got.Proxy) != 1 || got.Proxy[0] != want[0] {
		t.Errorf("Import(plain list) Proxy = %v, want %v", got.Proxy, want)
	}
}

// TestManager_Import_INIConfig pins the primary import path: an INI payload
// (as SYSPROXY-IMPORT will typically carry) is decoded as a full config and
// applied.
func TestManager_Import_INIConfig(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	ini := []byte(`[settings]
mode = include
host = 127.0.0.1
port = 2080
service = Wi-Fi
pac_port = 0

[proxy]
openai.com
`)
	if err := m.Import(ini); err != nil {
		t.Fatalf("Import(ini): %v", err)
	}
	got := m.Config()
	if got.Mode != ModeInclude || got.Service != "Wi-Fi" {
		t.Errorf("Import(ini) = %+v", got)
	}
	if want := []string{"openai.com"}; !reflect.DeepEqual(got.Proxy, want) {
		t.Errorf("Import(ini) Proxy = %v, want %v", got.Proxy, want)
	}
}

func TestManager_Import_FullYAMLConfig(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	full := Config{Mode: ModeOff, Service: "Ethernet"}
	data, err := full.YAML()
	if err != nil {
		t.Fatalf("YAML: %v", err)
	}
	if err := m.Import(data); err != nil {
		t.Fatalf("Import: %v", err)
	}
	if got := m.Config(); got.Mode != ModeOff || got.Service != "Ethernet" {
		t.Errorf("Import(full yaml) = %+v, want %+v", got, full)
	}
}

func TestManager_ConfigYAML_RoundTripsThroughManager(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testExcludeConfig()); err != nil {
		t.Fatalf("Apply: %v", err)
	}
	data, err := m.ConfigYAML()
	if err != nil {
		t.Fatalf("ConfigYAML: %v", err)
	}
	got, err := ParseConfigYAML(data)
	if err != nil {
		t.Fatalf("ParseConfigYAML: %v", err)
	}
	if got.Mode != ModeExclude || len(got.Direct) != 1 {
		t.Errorf("round-tripped config = %+v", got)
	}
}

// TestManager_ConfigINI_RoundTripsThroughManager mirrors the YAML round-trip
// test above for the new primary format.
func TestManager_ConfigINI_RoundTripsThroughManager(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testExcludeConfig()); err != nil {
		t.Fatalf("Apply: %v", err)
	}
	data := m.ConfigINI()
	got, err := ParseINI(data)
	if err != nil {
		t.Fatalf("ParseINI: %v", err)
	}
	if got.Mode != ModeExclude || len(got.Direct) != 1 {
		t.Errorf("round-tripped config = %+v", got)
	}
}

// TestStatusJSONFieldNames pins the wire names of SYSPROXY-STATUS.
//
// The macOS app decodes this payload by exact key, and a mismatch does not fail
// loudly on the Go side at all — it surfaces only as a decoding error in the
// GUI. That is precisely what shipped once: the app expected camelCase
// ("pacServerUp"), the daemon sent snake_case, and the System proxy screen
// showed a decoder dump instead of its state. Renaming a field here means
// changing macos/Singctl/App/Core/Models.swift's CodingKeys in the same commit.
func TestStatusJSONFieldNames(t *testing.T) {
	data, err := json.Marshal(Status{Mode: ModeExclude, Service: "Wi-Fi", PACURL: "http://127.0.0.1:21080/x.pac", PACServerUp: true, DomainCount: 7})
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(data, &decoded); err != nil {
		t.Fatal(err)
	}
	for _, key := range []string{"mode", "saved_mode", "service", "pac_url", "pac_server_up", "domain_count"} {
		if _, ok := decoded[key]; !ok {
			t.Errorf("SYSPROXY-STATUS lost the %q key; the macOS client decodes by exact name", key)
		}
	}

	// pac_url is omitempty: it is ABSENT while the proxy is off, so the client
	// must treat it as optional. Pin that too — making it non-optional on
	// either side breaks the common first-open case.
	off, _ := json.Marshal(Status{Mode: ModeOff, Service: "Wi-Fi"})
	var offDecoded map[string]any
	_ = json.Unmarshal(off, &offDecoded)
	if _, present := offDecoded["pac_url"]; present {
		t.Error("pac_url is expected to be omitted when off; the client relies on it being optional")
	}
}

func TestManager_StatusSavedModeWhilePaused(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()
	if got := m.Status(); got.Mode != ModeOff || got.SavedMode != ModeOff || got.PACURL != "" {
		t.Fatalf("initial status = %+v, want off with saved off and no PAC", got)
	}
	cfg := testExcludeConfig()
	if err := m.Apply(cfg); err != nil {
		t.Fatal(err)
	}
	if got := m.Status(); got.Mode != ModeExclude || got.SavedMode != ModeExclude || got.PACURL == "" {
		t.Fatalf("active status = %+v, want exclude with PAC", got)
	}
	if err := m.Suspend(); err != nil {
		t.Fatal(err)
	}
	paused := m.Status()
	if paused.Mode != ModeOff || paused.SavedMode != ModeExclude || paused.PACURL != "" ||
		paused.PACServerUp || paused.DomainCount != 0 {
		t.Fatalf("paused status = %+v, want active off, saved exclude, no PAC", paused)
	}
	data, err := json.Marshal(paused)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(data, &decoded); err != nil {
		t.Fatal(err)
	}
	if decoded["mode"] != "off" || decoded["saved_mode"] != "exclude" {
		t.Fatalf("paused status JSON = %s", data)
	}
	if _, present := decoded["pac_url"]; present {
		t.Fatalf("paused status exposed a PAC URL: %s", data)
	}
}

// --- F1: PAC port conflict — see docs/v2-spec.md -----------------------

// fakePortDiagnostics is an in-memory PortDiagnostics for Manager tests — no
// lsof/ps/launchctl, no real process lookup, no real plist on disk.
type fakePortDiagnostics struct {
	holder    PortHolder
	holderOK  bool
	holderErr error

	present   bool
	owned     bool
	path      string
	legacyErr error

	removeCalled bool
	removeErr    error
}

func (f *fakePortDiagnostics) HolderOf(int) (PortHolder, bool, error) {
	return f.holder, f.holderOK, f.holderErr
}

func (f *fakePortDiagnostics) LegacyPACAgent() (bool, bool, string, error) {
	return f.present, f.owned, f.path, f.legacyErr
}

func (f *fakePortDiagnostics) RemoveLegacyPACAgent() error {
	f.removeCalled = true
	return f.removeErr
}

// TestDefaultConfig_PACPortIsEphemeral pins F1 item 1: the default is 0 ("OS
// picks a free port"), not the fixed 21080 the standalone mac-proxy utility
// also hardcodes — that shared fixed port is the whole root cause.
func TestDefaultConfig_PACPortIsEphemeral(t *testing.T) {
	if got := DefaultConfig().PACPort; got != 0 {
		t.Errorf("DefaultConfig().PACPort = %d, want 0 (OS-assigned by default)", got)
	}
}

// TestManager_Apply_DefaultPACPort_PublishesActualBoundPort exercises
// DefaultConfig()'s PACPort=0 end to end: Apply must bind an ephemeral port
// and the URL it hands to NetworkSetup.SetAutoProxyURL — and that
// Status().PACURL reports — must be the port actually bound, not 0 or the
// legacy 21080.
func TestManager_Apply_DefaultPACPort_PublishesActualBoundPort(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	cfg := DefaultConfig()
	cfg.Mode, cfg.Host, cfg.Port, cfg.Service = ModeInclude, "127.0.0.1", 2080, "Wi-Fi"
	cfg.Proxy = []string{"openai.com"}
	if err := m.Apply(cfg); err != nil {
		t.Fatalf("Apply: %v", err)
	}

	status := m.Status()
	if status.PACURL == "" {
		t.Fatal("Status().PACURL is empty after Apply with the default (ephemeral) pac_port")
	}
	if strings.Contains(status.PACURL, ":0/") || strings.Contains(status.PACURL, ":21080/") {
		t.Errorf("Status().PACURL = %q, want the actually-bound ephemeral port, not 0 or the legacy fixed port", status.PACURL)
	}
	st, _ := ns.Status("Wi-Fi")
	if st.AutoProxyURL != status.PACURL {
		t.Errorf("networksetup was told AutoProxyURL=%q, want it to match the actually-bound %q", st.AutoProxyURL, status.PACURL)
	}
}

// TestManager_Apply_PinnedPortOccupied_ErrorNamesHolder pins F1 item 3: a
// pinned pac_port that's genuinely already bound must produce an error
// naming the holder's pid and path. The bind conflict itself is real (a
// second listener on the same loopback port, not faked) — only identifying
// the holder is faked, since a hermetic test can't rely on lsof/ps behaving
// any particular way in CI.
func TestManager_Apply_PinnedPortOccupied_ErrorNamesHolder(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("occupy a port: %v", err)
	}
	defer ln.Close()
	occupied := ln.Addr().(*net.TCPAddr).Port

	ns := newFakeNetworkSetup()
	m := NewManager(ns).WithPortDiagnostics(&fakePortDiagnostics{
		holder: PortHolder{PID: 4242, Path: "/usr/bin/python3"}, holderOK: true,
	})
	defer m.Close()

	cfg := testIncludeConfig()
	cfg.PACPort = occupied
	err = m.Apply(cfg)
	if err == nil {
		t.Fatal("Apply with an occupied pinned pac_port should error")
	}
	if !strings.Contains(err.Error(), "4242") || !strings.Contains(err.Error(), "/usr/bin/python3") {
		t.Errorf("Apply error = %q, want it to name the holder's pid (4242) and path (/usr/bin/python3)", err.Error())
	}
}

// TestManager_Apply_PinnedPortOccupied_PreservesExistingPAC verifies that a
// rejected bind during an import/config update preserves the active PAC. The
// old listener must stay available when the newly requested pinned port cannot
// be bound; otherwise macOS remains pointed at a dead PAC URL.
func TestManager_Apply_PinnedPortOccupied_PreservesExistingPAC(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("initial Apply: %v", err)
	}
	oldURL := m.Status().PACURL
	if oldURL == "" || !m.Status().PACServerUp {
		t.Fatalf("initial PAC server is not up: %+v", m.Status())
	}
	oldConfig := m.Config()

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("occupy a port: %v", err)
	}
	defer ln.Close()
	occupied := ln.Addr().(*net.TCPAddr).Port

	updated := oldConfig
	updated.PACPort = occupied
	updated.Proxy = []string{"different.example"}
	if err := m.Apply(updated); err == nil {
		t.Fatal("Apply with an occupied pinned pac_port should error")
	}

	if got := m.Status().PACURL; got != oldURL {
		t.Errorf("failed Apply changed PAC URL to %q, want previous %q", got, oldURL)
	}
	if !m.Status().PACServerUp {
		t.Error("failed Apply took down the previously live PAC server")
	}
	if got := m.Config(); !reflect.DeepEqual(got, oldConfig) {
		t.Errorf("failed Apply changed config to %+v, want %+v", got, oldConfig)
	}
	st, _ := ns.Status("Wi-Fi")
	if st.AutoProxyURL != oldURL || !st.AutoProxyEnabled {
		t.Errorf("failed Apply changed network proxy state: %+v, want URL %q enabled", st, oldURL)
	}
}

// TestManager_Apply_LegacyPinnedPortFallsBack verifies compatibility with
// imported pre-2.0 configs. A legacy 21080 pin is migrated to an ephemeral
// listener when that port is occupied, without touching the occupying
// process, and the effective config records pac_port = 0 for persistence.
func TestManager_Apply_LegacyPinnedPortFallsBack(t *testing.T) {
	oldListen := pacListen
	pacListen = func(network, address string) (net.Listener, error) {
		if address == fmt.Sprintf("127.0.0.1:%d", LegacyPACPort) {
			return nil, syscall.EADDRINUSE
		}
		return net.Listen(network, address)
	}
	t.Cleanup(func() { pacListen = oldListen })

	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()
	cfg := testIncludeConfig()
	cfg.PACPort = LegacyPACPort
	if err := m.Apply(cfg); err != nil {
		t.Fatalf("Apply should migrate an occupied legacy PAC pin: %v", err)
	}
	if got := m.Config().PACPort; got != 0 {
		t.Errorf("effective PACPort = %d, want 0 after legacy migration", got)
	}
	if url := m.Status().PACURL; url == "" || strings.Contains(url, fmt.Sprintf(":%d/", LegacyPACPort)) {
		t.Errorf("PACURL = %q, want a live ephemeral URL", url)
	}
	st, _ := ns.Status("Wi-Fi")
	if st.AutoProxyURL != m.Status().PACURL || !st.AutoProxyEnabled {
		t.Errorf("network proxy state = %+v, want enabled URL %q", st, m.Status().PACURL)
	}
}

func TestManager_Apply_Off_StopsOwnedPACAndAllowsRestart(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply(include): %v", err)
	}
	oldURL := m.Status().PACURL
	if err := m.Apply(Config{Mode: ModeOff, Service: "Wi-Fi"}); err != nil {
		t.Fatalf("Apply(off): %v", err)
	}
	if got := m.Status(); got.PACURL != "" || got.PACServerUp {
		t.Errorf("Apply(off) left PAC running: %+v", got)
	}
	st, _ := ns.Status("Wi-Fi")
	if st.AutoProxyEnabled || st.AutoProxyURL != oldURL {
		t.Errorf("Apply(off) network state = %+v, want disabled with prior URL retained", st)
	}

	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply(include) after off: %v", err)
	}
	if got := m.Status(); got.PACURL == "" || !got.PACServerUp {
		t.Errorf("re-Apply(include) did not restart PAC: %+v", got)
	}
}

func TestManager_Apply_Off_DisablesPreviouslyOwnedService(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply(Wi-Fi include): %v", err)
	}
	if err := m.Apply(Config{Mode: ModeOff, Service: "Ethernet"}); err != nil {
		t.Fatalf("Apply(Ethernet off): %v", err)
	}
	for _, service := range []string{"Wi-Fi", "Ethernet"} {
		st, _ := ns.Status(service)
		if st.AutoProxyEnabled || st.WebProxyEnabled {
			t.Errorf("%s remains enabled after off migration: %+v", service, st)
		}
	}
	if got := m.Status(); got.PACURL != "" || got.PACServerUp {
		t.Errorf("off migration left PAC running: %+v", got)
	}
}

func TestManager_Apply_ActiveServiceMigrationDisablesPreviousService(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply(Wi-Fi include): %v", err)
	}
	updated := testIncludeConfig()
	updated.Service = "Ethernet"
	updated.Proxy = []string{"ethernet.example"}
	if err := m.Apply(updated); err != nil {
		t.Fatalf("Apply(Ethernet include): %v", err)
	}
	old, _ := ns.Status("Wi-Fi")
	if old.AutoProxyEnabled || old.WebProxyEnabled {
		t.Errorf("previous Wi-Fi service remains enabled: %+v", old)
	}
	current, _ := ns.Status("Ethernet")
	if !current.AutoProxyEnabled || current.WebProxyEnabled {
		t.Errorf("new Ethernet service state = %+v", current)
	}
	if got := m.Config().Service; got != "Ethernet" {
		t.Errorf("Manager config service = %q, want Ethernet", got)
	}
}

func TestManager_Apply_SetAutoFailurePreservesPACAndConfig(t *testing.T) {
	ns := &failingNetworkSetup{fakeNetworkSetup: newFakeNetworkSetup(), failAuto: true}
	m := NewManager(ns)
	defer m.Close()

	// Establish the old live state before injecting the failing operation.
	ns.failAuto = false
	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("initial Apply: %v", err)
	}
	ns.failAuto = true
	oldURL, oldConfig := m.Status().PACURL, m.Config()
	portListener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("reserve candidate port: %v", err)
	}
	port := portListener.Addr().(*net.TCPAddr).Port
	_ = portListener.Close()
	updated := oldConfig
	updated.PACPort = port
	if err := m.Apply(updated); err == nil {
		t.Fatal("Apply should report injected SetAutoProxyURL failure")
	}
	if got := m.Status(); got.PACURL != oldURL || !got.PACServerUp {
		t.Errorf("failed Apply changed PAC state: %+v, want live URL %q", got, oldURL)
	}
	if got := m.Config(); got.PACPort != oldConfig.PACPort {
		t.Errorf("failed Apply changed config PACPort to %d, want %d", got.PACPort, oldConfig.PACPort)
	}
}

func TestManager_Apply_BypassFailureRestoresOldPACURL(t *testing.T) {
	ns := &failingNetworkSetup{fakeNetworkSetup: newFakeNetworkSetup()}
	m := NewManager(ns)
	defer m.Close()
	if err := m.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("initial Apply: %v", err)
	}
	oldURL := m.Status().PACURL
	oldConfig := m.Config()
	ns.failBypass = true
	updated := oldConfig
	updated.Proxy = []string{"new.example"}
	if err := m.Apply(updated); err == nil {
		t.Fatal("Apply should report injected SetBypassDomains failure")
	}
	if got := m.Status(); got.PACURL != oldURL || !got.PACServerUp {
		t.Errorf("bypass failure changed PAC state: %+v, want live URL %q", got, oldURL)
	}
	resp, err := http.Get(oldURL)
	if err != nil {
		t.Fatalf("GET old PAC after rollback: %v", err)
	}
	body, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if !strings.Contains(string(body), "google.com") || strings.Contains(string(body), "new.example") {
		t.Errorf("PAC body after rollback = %q, want old rules only", string(body))
	}
}

// TestManager_Apply_PinnedPortOccupiedByLegacyAgent_ErrorNamesRemoval pins
// the rest of F1 item 3: when the holder is verifiably singctl's own legacy
// PAC LaunchAgent, the error must say so explicitly and state the exact
// command that removes it (or point at SYSPROXY-RECLAIM-PORT).
func TestManager_Apply_PinnedPortOccupiedByLegacyAgent_ErrorNamesRemoval(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("occupy a port: %v", err)
	}
	defer ln.Close()
	occupied := ln.Addr().(*net.TCPAddr).Port

	const plistPath = "/Users/tester/Library/LaunchAgents/com.singctl.pacserver.plist"
	ns := newFakeNetworkSetup()
	m := NewManager(ns).WithPortDiagnostics(&fakePortDiagnostics{
		holder: PortHolder{PID: 111, Path: "/usr/bin/python3"}, holderOK: true,
		present: true, owned: true, path: plistPath,
	})
	defer m.Close()

	cfg := testIncludeConfig()
	cfg.PACPort = occupied
	err = m.Apply(cfg)
	if err == nil {
		t.Fatal("Apply with an occupied pinned pac_port should error")
	}
	if !strings.Contains(err.Error(), plistPath) {
		t.Errorf("Apply error = %q, want it to name the legacy plist path", err.Error())
	}
	if !strings.Contains(err.Error(), "launchctl bootout") && !strings.Contains(err.Error(), "SYSPROXY-RECLAIM-PORT") {
		t.Errorf("Apply error = %q, want it to state the exact removal command or point at SYSPROXY-RECLAIM-PORT", err.Error())
	}
}

// TestManager_Apply_PinnedPortOccupiedByForeignProcess_NeverSuggestsRemoval
// pins the flip side: when the holder is NOT singctl's legacy agent, the
// error names the holder but must never suggest removing anything.
func TestManager_Apply_PinnedPortOccupiedByForeignProcess_NeverSuggestsRemoval(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("occupy a port: %v", err)
	}
	defer ln.Close()
	occupied := ln.Addr().(*net.TCPAddr).Port

	ns := newFakeNetworkSetup()
	m := NewManager(ns).WithPortDiagnostics(&fakePortDiagnostics{
		holder: PortHolder{PID: 555, Path: "/Applications/Slack.app/Contents/MacOS/Slack"}, holderOK: true,
		present: false,
	})
	defer m.Close()

	cfg := testIncludeConfig()
	cfg.PACPort = occupied
	err = m.Apply(cfg)
	if err == nil {
		t.Fatal("Apply with an occupied pinned pac_port should error")
	}
	if strings.Contains(err.Error(), "launchctl bootout") || strings.Contains(err.Error(), "SYSPROXY-RECLAIM-PORT") {
		t.Errorf("Apply error = %q, must not suggest a removal command for a foreign process", err.Error())
	}
}

// TestIsLegacyPACAgentPlist pins the ownership check reused from
// packaging/macos/scripts/preinstall: both "http.server" AND
// ".config/singctl" must be present, mirroring that script's
// `grep -q "http.server" ... && grep -q "\.config/singctl" ...`.
func TestIsLegacyPACAgentPlist(t *testing.T) {
	ours := []byte(`<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>com.singctl.pacserver</string>
	<key>ProgramArguments</key>
	<array>
		<string>/usr/bin/python3</string>
		<string>-m</string>
		<string>http.server</string>
		<string>21080</string>
		<string>--bind</string>
		<string>127.0.0.1</string>
		<string>--directory</string>
		<string>/Users/tester/.config/singctl</string>
	</array>
</dict>
</plist>`)
	if !IsLegacyPACAgentPlist(ours) {
		t.Error("IsLegacyPACAgentPlist should accept singctl's own legacy plist shape")
	}

	foreignHTTPServer := []byte(`<key>ProgramArguments</key><array>
	<string>/usr/bin/python3</string><string>-m</string><string>http.server</string>
	<string>8000</string><string>--directory</string><string>/Users/tester/Sites</string>
</array>`)
	if IsLegacyPACAgentPlist(foreignHTTPServer) {
		t.Error("IsLegacyPACAgentPlist should reject an http.server LaunchAgent that doesn't serve out of .config/singctl")
	}

	unrelated := []byte(`<key>Label</key><string>com.apple.something</string>`)
	if IsLegacyPACAgentPlist(unrelated) {
		t.Error("IsLegacyPACAgentPlist should reject an unrelated plist")
	}
}

// TestManager_ReclaimPort_NoDiagnostics pins F1 item 4's safety: with no
// PortDiagnostics attached at all, ReclaimPort must refuse rather than
// silently no-op or panic.
func TestManager_ReclaimPort_NoDiagnostics(t *testing.T) {
	m := NewManager(newFakeNetworkSetup())
	defer m.Close()
	if err := m.ReclaimPort(); err == nil {
		t.Fatal("ReclaimPort with no PortDiagnostics should error, not silently succeed")
	}
}

// TestManager_ReclaimPort_NothingPresent pins the "nothing to remove" case.
func TestManager_ReclaimPort_NothingPresent(t *testing.T) {
	diag := &fakePortDiagnostics{present: false}
	m := NewManager(newFakeNetworkSetup()).WithPortDiagnostics(diag)
	defer m.Close()
	if err := m.ReclaimPort(); err == nil {
		t.Fatal("ReclaimPort should error when no legacy PAC LaunchAgent exists")
	}
	if diag.removeCalled {
		t.Error("ReclaimPort must not call RemoveLegacyPACAgent when nothing is present")
	}
}

// TestManager_ReclaimPort_DeclinesForeignAgent pins the core safety
// requirement: RECLAIM-PORT must decline when the ownership check fails,
// and must NEVER call RemoveLegacyPACAgent in that case.
func TestManager_ReclaimPort_DeclinesForeignAgent(t *testing.T) {
	diag := &fakePortDiagnostics{present: true, owned: false, path: "/Users/tester/Library/LaunchAgents/com.singctl.pacserver.plist"}
	m := NewManager(newFakeNetworkSetup()).WithPortDiagnostics(diag)
	defer m.Close()
	if err := m.ReclaimPort(); err == nil {
		t.Fatal("ReclaimPort should decline a plist that fails the ownership check")
	}
	if diag.removeCalled {
		t.Error("ReclaimPort must never call RemoveLegacyPACAgent when ownership doesn't verify")
	}
}

// TestManager_ReclaimPort_SucceedsForOwnAgent pins the success path: when
// present AND owned, ReclaimPort performs the removal.
func TestManager_ReclaimPort_SucceedsForOwnAgent(t *testing.T) {
	diag := &fakePortDiagnostics{present: true, owned: true, path: "/Users/tester/Library/LaunchAgents/com.singctl.pacserver.plist"}
	m := NewManager(newFakeNetworkSetup()).WithPortDiagnostics(diag)
	defer m.Close()
	if err := m.ReclaimPort(); err != nil {
		t.Fatalf("ReclaimPort: %v", err)
	}
	if !diag.removeCalled {
		t.Error("ReclaimPort should have called RemoveLegacyPACAgent for a verifiably-owned legacy agent")
	}
}

// --- Restore (F1b in docs/v2-spec.md) ---

// TestManager_Restore_Off_TouchesNoNetworkSetup pins F1b item 4: a persisted
// mode = off config restores nothing and must not call ANY NetworkSetup
// method — not even the idempotent Disable* calls Apply's own ModeOff branch
// makes for an explicit user "turn it off" action.
func TestManager_Restore_Off_TouchesNoNetworkSetup(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	off := Config{Mode: ModeOff, Service: "Wi-Fi"}
	if err := m.Restore(off); err != nil {
		t.Fatalf("Restore(off): %v", err)
	}
	if calls := ns.callLog(); len(calls) != 0 {
		t.Errorf("Restore(off) touched NetworkSetup: %v", calls)
	}
	if got := m.Config(); got.Mode != ModeOff {
		t.Errorf("Restore(off) left Config().Mode = %q, want %q", got.Mode, ModeOff)
	}
	if url := m.Status().PACURL; url != "" {
		t.Errorf("Restore(off) should never start the PAC server; PACURL = %q", url)
	}
}

// TestManager_Restore_NonOff_RebindsFreshPort simulates a daemon restart: the
// original Manager (m1, standing in for the process that exited) applied an
// include config with pac_port = 0 and bound some ephemeral port; the
// persisted Config (what would have been written to disk, via INI round
// trip) still has pac_port = 0, because Config.PACPort is never rewritten
// with the actually-bound port. A fresh Manager (m2, standing in for the
// restarted daemon) restoring that same Config must bind its OWN fresh
// ephemeral port and re-apply `networksetup` with THAT port's URL — not the
// one m1 was using. This is the whole point of F1b item 2.
func TestManager_Restore_NonOff_RebindsFreshPort(t *testing.T) {
	ns1 := newFakeNetworkSetup()
	m1 := NewManager(ns1)
	defer m1.Close() // kept alive so its port stays reserved — proves m2 can't reuse it

	if err := m1.Apply(testIncludeConfig()); err != nil {
		t.Fatalf("Apply on the pre-restart manager: %v", err)
	}
	originalURL := m1.Status().PACURL
	if originalURL == "" {
		t.Fatal("pre-restart manager never bound a PAC URL")
	}

	// Round-trip exactly what gets persisted: the applied Config, rendered to
	// INI (Config.INI, the on-disk format) and parsed back (ParseINI) — same
	// as profile.Store.SaveSysproxyConfig/LoadSysproxyConfig would do.
	persisted := m1.Config()
	if persisted.PACPort != 0 {
		t.Fatalf("test setup: expected the persisted PACPort to stay 0, got %d", persisted.PACPort)
	}
	parsed, err := ParseINI(persisted.INI())
	if err != nil {
		t.Fatalf("ParseINI(persisted.INI()): %v", err)
	}

	ns2 := newFakeNetworkSetup()
	m2 := NewManager(ns2)
	defer m2.Close()

	if err := m2.Restore(parsed); err != nil {
		t.Fatalf("Restore on the post-restart manager: %v", err)
	}
	newURL := m2.Status().PACURL
	if newURL == "" {
		t.Fatal("Restore never bound a PAC URL")
	}
	if newURL == originalURL {
		t.Fatalf("Restore reused the pre-restart URL %q — it must bind a fresh port", originalURL)
	}

	st, _ := ns2.Status("Wi-Fi")
	if st.AutoProxyURL != newURL {
		t.Errorf("networksetup AutoProxyURL = %q, want the newly-bound %q", st.AutoProxyURL, newURL)
	}
	if !st.AutoProxyEnabled {
		t.Error("Restore should have enabled the automatic proxy on the network service")
	}

	var sawSetAutoProxyURL bool
	for _, c := range ns2.callLog() {
		if strings.HasPrefix(c, "SetAutoProxyURL Wi-Fi "+newURL) {
			sawSetAutoProxyURL = true
		}
	}
	if !sawSetAutoProxyURL {
		t.Errorf("Restore did not call SetAutoProxyURL with the newly-bound URL; calls = %v", ns2.callLog())
	}
}

// TestManager_Restore_InvalidConfig_AppliesNothing mirrors
// TestManager_Apply_InvalidConfig_AppliesNothing: a malformed persisted
// config (e.g. the store file was hand-edited into garbage) must leave the
// Manager untouched rather than half-adopting it — F1b item 3's "best
// effort" is the caller's (cmd/singctl/main.go) job of logging and
// continuing, not license for Restore itself to leave a broken half-state.
func TestManager_Restore_InvalidConfig_AppliesNothing(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()

	bad := Config{Mode: "bogus", Service: "Wi-Fi"}
	if err := m.Restore(bad); err == nil {
		t.Fatal("Restore(invalid) should error")
	}
	if calls := ns.callLog(); len(calls) != 0 {
		t.Errorf("Restore(invalid) touched NetworkSetup: %v", calls)
	}
	if got := m.Config(); got.Mode != ModeOff {
		t.Errorf("Restore(invalid) changed the live config to %+v, want unchanged ModeOff default", got)
	}
}

func (f *fakeNetworkSetup) SetWebProxyStates(service string, web, secure bool) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.webEnabled[service] = web
	f.secureEnabled[service] = secure
	return nil
}

func TestManager_ReleaseOriginalSettingsOnMigration(t *testing.T) {
	ns := newFakeNetworkSetup()
	ns.autoURL["Wi-Fi"] = "https://office.example/disabled.pac"
	ns.webEnabled["Wi-Fi"] = true
	ns.bypassDomains["Wi-Fi"] = []string{"*.office.example"}
	ns.autoEnabled["Ethernet"] = true
	ns.autoURL["Ethernet"] = "https://ethernet.example/old.pac"
	ns.secureEnabled["Ethernet"] = true
	before, _ := ns.Status("Wi-Fi")
	ethernet, _ := ns.Status("Ethernet")
	m := NewManager(ns)
	defer m.Close()
	cfg := testExcludeConfig()
	if err := m.Apply(cfg); err != nil {
		t.Fatal(err)
	}
	cfg.Service = "Ethernet"
	if err := m.Apply(cfg); err != nil {
		t.Fatal(err)
	}
	if got, _ := ns.Status("Wi-Fi"); !reflect.DeepEqual(got, before) {
		t.Errorf("Wi-Fi after migration: %+v, want %+v", got, before)
	}
	if err := m.Suspend(); err != nil {
		t.Fatal(err)
	}
	if got, _ := ns.Status("Ethernet"); !reflect.DeepEqual(got, ethernet) {
		t.Errorf("Ethernet after suspend: %+v, want %+v", got, ethernet)
	}
}

func TestManager_ChangesDuringPauseWin(t *testing.T) {
	ns := newFakeNetworkSetup()
	m := NewManager(ns)
	defer m.Close()
	if err := m.Apply(testExcludeConfig()); err != nil {
		t.Fatal(err)
	}
	if err := m.Suspend(); err != nil {
		t.Fatal(err)
	}
	ns.webEnabled["Wi-Fi"] = true
	if err := m.Resume(); err != nil {
		t.Fatal(err)
	}
	if ns.autoEnabled["Wi-Fi"] || !ns.webEnabled["Wi-Fi"] {
		t.Fatal("resume replaced a manual proxy set while off")
	}
}

func TestManager_FirstApplyFailureRestoresPriorState(t *testing.T) {
	ns := &failingNetworkSetup{fakeNetworkSetup: newFakeNetworkSetup(), failBypass: true}
	ns.autoURL["Wi-Fi"] = "https://office.example/pac"
	ns.autoEnabled["Wi-Fi"] = true
	ns.secureEnabled["Wi-Fi"] = true
	before, _ := ns.Status("Wi-Fi")
	m := NewManager(ns)
	defer m.Close()
	if err := m.Apply(testExcludeConfig()); err == nil {
		t.Fatal("expected bypass error")
	}
	if got, _ := ns.Status("Wi-Fi"); !reflect.DeepEqual(got, before) {
		t.Errorf("failed apply left %+v, want %+v", got, before)
	}
}

func TestManager_ReleaseFailureKeepsPACAndAllowsRetry(t *testing.T) {
	ns := &failingNetworkSetup{fakeNetworkSetup: newFakeNetworkSetup()}
	ns.bypassDomains["Wi-Fi"] = []string{"office.test"}
	m := NewManager(ns)
	defer m.Close()
	if err := m.Apply(testExcludeConfig()); err != nil {
		t.Fatal(err)
	}
	active, _ := ns.Status("Wi-Fi")
	ns.failBypass = true
	if err := m.Suspend(); err == nil {
		t.Fatal("expected failure")
	}
	if got, _ := ns.Status("Wi-Fi"); !reflect.DeepEqual(got, active) || !m.Status().PACServerUp {
		t.Fatalf("failed Off left half-restored settings: %+v", got)
	}
	ns.failBypass = false
	if err := m.Suspend(); err != nil {
		t.Fatal(err)
	}
	if got, _ := ns.Status("Wi-Fi"); got.AutoProxyEnabled || !reflect.DeepEqual(got.BypassDomains, []string{"office.test"}) {
		t.Fatalf("retry failed: %+v", got)
	}
}

func TestManager_StartupWithPinnedPAC(t *testing.T) {
	for _, tc := range []struct {
		name                       string
		live, otherRules, otherURL bool
	}{
		{name: "stale"}, {name: "live", live: true}, {name: "different rules", otherRules: true}, {name: "different URL", otherURL: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ln, err := net.Listen("tcp", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			cfg := testExcludeConfig()
			cfg.PACPort = ln.Addr().(*net.TCPAddr).Port
			if tc.live {
				defer ln.Close()
			} else {
				ln.Close()
			}
			ns := newFakeNetworkSetup()
			ns.autoURL[cfg.Service] = fmt.Sprintf("http://127.0.0.1:%d/proxy.pac", cfg.PACPort)
			ns.autoEnabled[cfg.Service] = true
			ns.bypassDomains[cfg.Service] = bypassDomainsFor(cfg.Direct)
			if tc.otherRules {
				ns.bypassDomains[cfg.Service] = []string{"other.test"}
			}
			if tc.otherURL {
				ns.autoURL[cfg.Service] = "https://other.test/proxy.pac"
			}
			m := NewManager(ns)
			defer m.Close()
			if err := m.Suspend(); err != nil {
				t.Fatal(err)
			}
			if err := m.Restore(cfg); err != nil {
				t.Fatal(err)
			}
			if tc.live || tc.otherRules || tc.otherURL {
				if calls := ns.callLog(); len(calls) != 0 {
					t.Fatalf("unowned PAC modified: %v", calls)
				}
				return
			}
			if got, _ := ns.Status(cfg.Service); got.AutoProxyEnabled || len(got.BypassDomains) != 0 {
				t.Fatalf("left a dead pinned PAC active on upgrade: %+v", got)
			}
			if m.Status().Mode != ModeOff || m.Config().Mode != cfg.Mode {
				t.Fatal("effective mode must be off while retaining saved rules")
			}
			if err := m.Resume(); err != nil {
				t.Fatal(err)
			}
			if err := m.Suspend(); err != nil {
				t.Fatal(err)
			}
			if got, _ := ns.Status(cfg.Service); got.AutoProxyEnabled {
				t.Fatalf("reactivated the stale PAC on Off: %+v", got)
			}
		})
	}
}

func closedLegacyEphemeralAddr(t *testing.T) (string, int) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := ln.Addr().(*net.TCPAddr).Port
	if err := ln.Close(); err != nil {
		t.Fatal(err)
	}
	if port < legacyEphemeralPACPortMin {
		t.Skipf("OS assigned non-high ephemeral port %d", port)
	}
	return fmt.Sprintf("127.0.0.1:%d", port), port
}

func TestManager_LegacyEphemeralPACMigration(t *testing.T) {
	ns := newFakeNetworkSetup()
	m1 := NewManager(ns)
	cfg := testExcludeConfig()
	cfg.Direct = []string{"vk.com"}
	if err := m1.Apply(cfg); err != nil {
		t.Fatalf("Apply on pre-upgrade manager: %v", err)
	}
	staleURL := m1.Status().PACURL
	initial, _ := ns.Status("Wi-Fi")
	savedBypass := append([]string(nil), initial.BypassDomains...)
	if staleURL == "" || len(savedBypass) == 0 {
		t.Fatalf("setup did not install a PAC: url=%q bypass=%v", staleURL, savedBypass)
	}
	if err := m1.Close(); err != nil {
		t.Fatalf("close pre-upgrade listener: %v", err)
	}
	persisted, err := ParseINI(m1.Config().INI())
	if err != nil {
		t.Fatal(err)
	}

	m2 := NewManager(ns)
	defer m2.Close()
	if err := m2.Suspend(); err != nil {
		t.Fatal(err)
	}
	if err := m2.Restore(persisted); err != nil {
		t.Fatalf("Restore on post-upgrade manager: %v", err)
	}
	got, _ := ns.Status("Wi-Fi")
	if got.AutoProxyEnabled {
		t.Fatalf("stale legacy PAC remained enabled: %+v", got)
	}
	if got.AutoProxyURL != staleURL || !reflect.DeepEqual(got.BypassDomains, savedBypass) {
		t.Fatalf("legacy PAC disabled state lost URL/bypass: url=%q bypass=%v, want url=%q bypass=%v",
			got.AutoProxyURL, got.BypassDomains, staleURL, savedBypass)
	}
	status := m2.Status()
	if status.Mode != ModeOff || status.SavedMode != ModeExclude || status.PACURL != "" || status.PACServerUp {
		t.Fatalf("paused status after migration = %+v", status)
	}
	if m2.Config().Mode != ModeExclude {
		t.Fatalf("migration discarded saved mode: %+v", m2.Config())
	}

	if err := m2.Resume(); err != nil {
		t.Fatalf("Resume after migration: %v", err)
	}
	got, _ = ns.Status("Wi-Fi")
	if !got.AutoProxyEnabled || got.AutoProxyURL == staleURL || got.AutoProxyURL != m2.Status().PACURL ||
		!m2.Status().PACServerUp || !reflect.DeepEqual(got.BypassDomains, savedBypass) {
		t.Fatalf("Resume did not install a fresh PAC: state=%+v status=%+v", got, m2.Status())
	}

	if err := m2.Suspend(); err != nil {
		t.Fatalf("Suspend after migration: %v", err)
	}
	got, _ = ns.Status("Wi-Fi")
	if got.AutoProxyEnabled || got.AutoProxyURL != staleURL || !reflect.DeepEqual(got.BypassDomains, savedBypass) {
		t.Fatalf("Off did not preserve disabled legacy PAC: %+v, want url=%q bypass=%v", got, staleURL, savedBypass)
	}
	if status := m2.Status(); status.Mode != ModeOff || status.SavedMode != ModeExclude || status.PACURL != "" {
		t.Fatalf("status after Suspend = %+v", status)
	}
}

func TestManager_LegacyEphemeralPACMigrationCases(t *testing.T) {
	closedAddr, closedPort := closedLegacyEphemeralAddr(t)
	liveLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = liveLn.Close() })
	livePort := liveLn.Addr().(*net.TCPAddr).Port
	if livePort < legacyEphemeralPACPortMin {
		t.Skipf("OS assigned non-high live port %d", livePort)
	}
	canonical := "http://" + closedAddr + "/proxy.pac"
	saved := []string{"vk.com"}
	defaultConfig := func() Config {
		return Config{Mode: ModeExclude, Host: "127.0.0.1", Port: 2080, Service: "Wi-Fi",
			PACPort: 0, Direct: append([]string(nil), saved...)}
	}
	emptySavedConfig := func() Config {
		cfg := defaultConfig()
		cfg.Direct = nil
		return cfg
	}
	tests := []struct {
		name      string
		cfg       Config
		url       string
		bypass    []string
		web       bool
		secure    bool
		dialErr   error
		wantClean bool
	}{
		{name: "stale", cfg: defaultConfig(), url: canonical, bypass: saved, wantClean: true},
		{name: "live", cfg: defaultConfig(), url: fmt.Sprintf("http://127.0.0.1:%d/proxy.pac", livePort), bypass: saved},
		{name: "mismatched bypass", cfg: defaultConfig(), url: canonical, bypass: []string{"other.test"}},
		{name: "empty saved bypass", cfg: emptySavedConfig(), url: canonical, bypass: nil},
		{name: "empty current bypass", cfg: defaultConfig(), url: canonical, bypass: nil},
		{name: "manual web proxy", cfg: defaultConfig(), url: canonical, bypass: saved, web: true},
		{name: "manual secure proxy", cfg: defaultConfig(), url: canonical, bypass: saved, secure: true},
		{name: "foreign https", cfg: defaultConfig(), url: "https://example.test/proxy.pac", bypass: saved},
		{name: "foreign localhost", cfg: defaultConfig(), url: fmt.Sprintf("http://localhost:%d/proxy.pac", closedPort), bypass: saved},
		{name: "foreign loopback alias", cfg: defaultConfig(), url: fmt.Sprintf("http://127.0.0.2:%d/proxy.pac", closedPort), bypass: saved},
		{name: "foreign query", cfg: defaultConfig(), url: canonical + "?x=1", bypass: saved},
		{name: "foreign wrong path", cfg: defaultConfig(), url: fmt.Sprintf("http://127.0.0.1:%d/other.pac", closedPort), bypass: saved},
		{name: "malformed low port", cfg: defaultConfig(), url: "http://127.0.0.1:80/proxy.pac", bypass: saved},
		{name: "malformed legacy fixed port", cfg: defaultConfig(), url: fmt.Sprintf("http://127.0.0.1:%d/proxy.pac", LegacyPACPort), bypass: saved},
		{name: "malformed leading zero", cfg: defaultConfig(), url: fmt.Sprintf("http://127.0.0.1:0%d/proxy.pac", closedPort), bypass: saved},
		{name: "malformed out of range", cfg: defaultConfig(), url: "http://127.0.0.1:65536/proxy.pac", bypass: saved},
		{name: "malformed userinfo", cfg: defaultConfig(), url: fmt.Sprintf("http://user@127.0.0.1:%d/proxy.pac", closedPort), bypass: saved},
		{name: "malformed empty port", cfg: defaultConfig(), url: "http://127.0.0.1:/proxy.pac", bypass: saved},
		{name: "ambiguous dial error", cfg: defaultConfig(), url: canonical, bypass: saved,
			dialErr: fmt.Errorf("probe: %w", syscall.ETIMEDOUT)},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if tc.dialErr != nil {
				oldDial := dialPACProbe
				dialPACProbe = func(string) (net.Conn, error) { return nil, tc.dialErr }
				defer func() { dialPACProbe = oldDial }()
			}
			ns := newFakeNetworkSetup()
			ns.autoEnabled["Wi-Fi"] = true
			ns.autoURL["Wi-Fi"] = tc.url
			ns.bypassDomains["Wi-Fi"] = append([]string(nil), tc.bypass...)
			ns.webEnabled["Wi-Fi"] = tc.web
			ns.secureEnabled["Wi-Fi"] = tc.secure
			m := NewManager(ns)
			defer m.Close()
			if err := m.Suspend(); err != nil {
				t.Fatal(err)
			}
			if err := m.Restore(tc.cfg); err != nil {
				t.Fatal(err)
			}
			got, _ := ns.Status("Wi-Fi")
			calls := ns.callLog()
			if tc.wantClean {
				if got.AutoProxyEnabled || got.AutoProxyURL != tc.url ||
					!reflect.DeepEqual(got.BypassDomains, tc.bypass) {
					t.Fatalf("stale legacy PAC not disabled reversibly: %+v", got)
				}
				if len(calls) != 1 || calls[0] != "DisableAutoProxy Wi-Fi" {
					t.Fatalf("unexpected writes cleaning stale PAC: %v", calls)
				}
				return
			}
			if !got.AutoProxyEnabled || got.AutoProxyURL != tc.url ||
				!reflect.DeepEqual(got.BypassDomains, tc.bypass) ||
				got.WebProxyEnabled != tc.web || got.SecureWebProxyEnabled != tc.secure {
				t.Fatalf("unowned settings changed: %+v", got)
			}
			if len(calls) != 0 {
				t.Fatalf("unowned settings touched NetworkSetup: %v", calls)
			}
		})
	}
}
