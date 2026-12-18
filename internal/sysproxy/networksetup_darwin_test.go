//go:build darwin

package sysproxy

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestDarwinRestoresSwitchesWithoutReplacingManualAddresses(t *testing.T) {
	dir := t.TempDir()
	log := filepath.Join(dir, "calls")
	t.Setenv("PATH", dir)
	t.Setenv("CALLS", log)
	const fake = `#!/bin/sh
case "$1" in
  -getwebproxy) echo "Enabled: Yes" ;;
  -getsecurewebproxy) echo "Enabled: No" ;;
  -getautoproxyurl) echo "URL: (null)"; echo "Enabled: No" ;;
  -getproxybypassdomains) echo "There aren't any bypass domains set on Wi-Fi." ;;
  *) echo "$*" >> "$CALLS" ;;
esac
`
	if err := os.WriteFile(filepath.Join(dir, "networksetup"), []byte(fake), 0700); err != nil {
		t.Fatal(err)
	}
	// Force the command adapter even when cgo is enabled.
	m := NewManager(struct{ NetworkSetup }{New()})
	state, err := m.ns.Status("Wi-Fi")
	if err != nil {
		t.Fatal(err)
	}
	if err := m.restoreSettings("Wi-Fi", state); err != nil {
		t.Fatal(err)
	}
	calls, err := os.ReadFile(log)
	if err != nil {
		t.Fatal(err)
	}
	want := []string{
		"-setautoproxystate Wi-Fi off",
		"-setwebproxystate Wi-Fi on",
		"-setsecurewebproxystate Wi-Fi off",
		"-setproxybypassdomains Wi-Fi Empty",
	}
	if string(calls) != strings.Join(want, "\n")+"\n" {
		t.Fatalf("unexpected networksetup commands:\n%s", calls)
	}
}

type atomicSetup struct {
	*fakeNetworkSetup
	writes []State
}

func (n *atomicSetup) SetProxyState(service string, state State) error {
	n.writes = append(n.writes, state)
	n.autoURL[service], n.autoEnabled[service] = state.AutoProxyURL, state.AutoProxyEnabled
	n.webEnabled[service], n.secureEnabled[service] = state.WebProxyEnabled, state.SecureWebProxyEnabled
	n.bypassDomains[service] = state.BypassDomains
	return nil
}

func TestProxyOnlyWritesOnActivationAndRelease(t *testing.T) {
	ns := &atomicSetup{fakeNetworkSetup: newFakeNetworkSetup()}
	ns.webEnabled["Wi-Fi"] = true
	ns.bypassDomains["Wi-Fi"] = []string{"office.test"}
	m := NewManager(ns)
	defer m.Close()
	cfg := testExcludeConfig()
	for i := 0; i < 2; i++ {
		if i == 0 {
			if err := m.Apply(cfg); err != nil {
				t.Fatal(err)
			}
		} else if err := m.Resume(); err != nil {
			t.Fatal(err)
		}
		if !m.Status().PACServerUp {
			t.Fatal("PAC missing")
		}
		if err := m.Suspend(); err != nil {
			t.Fatal(err)
		}
	}
	if len(ns.callLog()) != 0 || len(ns.writes) != 4 {
		t.Fatalf("proxy change could reset transient VPN DNS through networksetup: calls=%v writes=%v", ns.callLog(), ns.writes)
	}
	for i, w := range ns.writes {
		if i%2 == 0 {
			if !w.AutoProxyEnabled || w.AutoProxyURL == "" || w.WebProxyEnabled {
				t.Fatalf("invalid activation: %+v", w)
			}
		} else if w.AutoProxyEnabled || w.AutoProxyURL != "" || !w.WebProxyEnabled || len(w.BypassDomains) != 1 || w.BypassDomains[0] != "office.test" {
			t.Fatalf("invalid restoration: %+v", w)
		}
	}
}
