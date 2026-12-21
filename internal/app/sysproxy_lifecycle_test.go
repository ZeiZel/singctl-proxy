package app

import (
	"context"
	"net"
	"reflect"
	"testing"

	"singctl/internal/sysproxy"
)

type lifecycleNetwork struct {
	state sysproxy.State
}

func (n *lifecycleNetwork) SetAutoProxyURL(_ string, url string) error {
	n.state.AutoProxyURL = url
	n.state.AutoProxyEnabled = true
	return nil
}
func (n *lifecycleNetwork) DisableAutoProxy(string) error {
	n.state.AutoProxyEnabled = false
	return nil
}
func (n *lifecycleNetwork) DisableWebProxy(service string) error {
	return n.SetWebProxyStates(service, false, false)
}
func (n *lifecycleNetwork) SetBypassDomains(_ string, domains []string) error {
	n.state.BypassDomains = append([]string(nil), domains...)
	return nil
}
func (n *lifecycleNetwork) Status(string) (sysproxy.State, error) { return n.state, nil }
func (n *lifecycleNetwork) Services() ([]string, error)           { return []string{"Wi-Fi"}, nil }

func TestStopAndRestartRestoreSystemProxy(t *testing.T) {
	ctx := context.Background()
	e, _ := newExecutor()
	n := &lifecycleNetwork{}
	e.sysProxy = sysproxy.NewManager(n)
	e.sysProxyBuilt = true
	t.Cleanup(func() { _ = e.sysProxy.Close() })
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.Service = "Wi-Fi"
	cfg.Host = "127.0.0.1"
	cfg.Port = 2080
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if err := e.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if n.state.AutoProxyEnabled {
		t.Fatal("system PAC remains enabled after proxy stops")
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if !n.state.AutoProxyEnabled {
		t.Fatal("system PAC was not restored when proxy restarted")
	}
}

func TestStopPreservesProxyChangedByAnotherApplication(t *testing.T) {
	ctx := context.Background()
	e, _ := newExecutor()
	n := &lifecycleNetwork{}
	e.sysProxy = sysproxy.NewManager(n)
	e.sysProxyBuilt = true
	t.Cleanup(func() { _ = e.sysProxy.Close() })
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.Service = "Wi-Fi"
	cfg.Host = "127.0.0.1"
	cfg.Port = 2080
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	n.state.AutoProxyURL = "https://example.test/other.pac"
	if err := e.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if !n.state.AutoProxyEnabled || n.state.AutoProxyURL != "https://example.test/other.pac" {
		t.Fatalf("another application's PAC was changed: %+v", n.state)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if !n.state.AutoProxyEnabled || n.state.AutoProxyURL != "https://example.test/other.pac" {
		t.Fatalf("another application's PAC was overwritten on restart: %+v", n.state)
	}
}

func (n *lifecycleNetwork) SetWebProxyStates(_ string, http, https bool) error {
	n.state.WebProxyEnabled = http
	n.state.SecureWebProxyEnabled = https
	return nil
}

func TestRestoreWhileStoppedDefersPACUntilListenersStart(t *testing.T) {
	ctx := context.Background()
	e, _ := newExecutor()
	n := &lifecycleNetwork{}
	e.sysProxy = sysproxy.NewManager(n)
	e.sysProxyBuilt = true
	t.Cleanup(func() { _ = e.Shutdown(ctx) })
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	if err := e.RestoreSysProxyConfig(cfg.INI()); err != nil {
		t.Fatal(err)
	}
	stopped := e.SysProxyStatus()
	if n.state.AutoProxyURL != "" || stopped.PACServerUp || len(n.state.BypassDomains) > 0 ||
		stopped.Mode != sysproxy.ModeOff || stopped.SavedMode != sysproxy.ModeExclude || stopped.PACURL != "" {
		t.Fatalf("startup wrote proxy settings before listeners started: %+v status=%+v", n.state, stopped)
	}
	if err := e.SysProxyImport([]byte("test.example\n")); err != nil {
		t.Fatal(err)
	}
	stopped = e.SysProxyStatus()
	if n.state.AutoProxyURL != "" || stopped.PACServerUp ||
		stopped.Mode != sysproxy.ModeOff || stopped.SavedMode != sysproxy.ModeExclude || stopped.PACURL != "" {
		t.Fatalf("import while stopped activated PAC: %+v status=%+v", n.state, stopped)
	}
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableVPN(ctx); err != nil {
		t.Fatal(err)
	}
	if !n.state.AutoProxyEnabled || n.state.AutoProxyURL != e.SysProxyStatus().PACURL || !e.SysProxyStatus().PACServerUp {
		t.Fatalf("VPN start did not publish the saved proxy: %+v", n.state)
	}
	if err := e.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if n.state.AutoProxyEnabled || len(n.state.BypassDomains) > 0 || e.SysProxyStatus().PACServerUp {
		t.Fatalf("daemon shutdown left PAC active: %+v", n.state)
	}
}

func TestStopRestoresExistingProxySettings(t *testing.T) {
	ctx := context.Background()
	e, _ := newExecutor()
	original := sysproxy.State{
		AutoProxyURL: "https://example.test/office.pac", AutoProxyEnabled: true,
		WebProxyEnabled: true, SecureWebProxyEnabled: true,
		BypassDomains: []string{"*.office.test", "intranet"},
	}
	n := &lifecycleNetwork{state: original}
	e.sysProxy = sysproxy.NewManager(n)
	e.sysProxyBuilt = true
	t.Cleanup(func() { _ = e.Shutdown(ctx) })
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if n.state.AutoProxyURL == original.AutoProxyURL || n.state.WebProxyEnabled || n.state.SecureWebProxyEnabled {
		t.Fatalf("test setup did not activate singctl's PAC: %+v", n.state)
	}
	cfg.Direct = []string{"*.example.net"}
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if err := e.Stop(ctx); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(n.state, original) {
		t.Fatalf("got %+v after Off, want %+v", n.state, original)
	}
	if err := e.EnableProxy(ctx); err != nil {
		t.Fatal(err)
	}
	if !n.state.AutoProxyEnabled || n.state.AutoProxyURL != e.SysProxyStatus().PACURL {
		t.Fatalf("re-enable did not reapply singctl PAC: %+v", n.state)
	}
	cfg.Mode = sysproxy.ModeOff
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(n.state, original) {
		t.Fatalf("settings lost on explicit PAC off: %+v", n.state)
	}
}

func TestCorrectedRulesAfterFailedResumeApplyImmediately(t *testing.T) {
	ctx := context.Background()
	e, _ := newExecutor()
	n := &lifecycleNetwork{}
	e.sysProxy = sysproxy.NewManager(n)
	e.sysProxyBuilt = true
	t.Cleanup(func() { _ = e.Shutdown(ctx) })
	if err := e.LoadLink(ctx, validLink); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	cfg := sysproxy.DefaultConfig()
	cfg.Mode = sysproxy.ModeExclude
	cfg.PACPort = ln.Addr().(*net.TCPAddr).Port
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if err := e.EnableProxy(ctx); err == nil {
		t.Fatal("expected a PAC bind failure")
	}
	if n.state.AutoProxyEnabled {
		t.Fatal("installed a dead PAC")
	}
	cfg.PACPort = 0
	if err := e.SysProxySet(cfg); err != nil {
		t.Fatal(err)
	}
	if !e.SysProxyStatus().PACServerUp || !n.state.AutoProxyEnabled {
		t.Fatal("corrected config was left pending despite running proxy")
	}
}
