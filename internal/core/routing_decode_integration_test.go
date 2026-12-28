//go:build integration && singbox

package core

import (
	"os"
	"path/filepath"
	"testing"

	"singctl/internal/firewall"
	"singctl/internal/protocol"
	"singctl/internal/routing"
	"singctl/internal/singbox"
)

func TestDecodeOptions_RoutingProfileProxyAndForwarder(t *testing.T) {
	read := func(name string) []byte {
		data, err := os.ReadFile(filepath.Join("..", "routing", "testdata", name))
		if err != nil {
			t.Fatal(err)
		}
		return data
	}
	snap, err := routing.Compile(read("happ_default.json"), read("geosite_small.dat"), read("geoip_small.dat"))
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	for _, def := range snap.Compiled.RuleSets {
		if err := os.WriteFile(filepath.Join(dir, def.File), snap.RuleSetFiles[def.File], 0o600); err != nil {
			t.Fatal(err)
		}
	}
	snap.Compiled.RuleSetDir = dir
	// Fully synthetic test-only endpoint: reserved TEST-NET-1 address, all-zero
	// synthetic UUID, no TLS/REALITY credentials and no real remote.
	p, err := integrationReg.Parse("vless://00000000-0000-4000-8000-000000000173@192.0.2.10:443?type=tcp&security=none#routing-synthetic")
	if err != nil {
		t.Fatal(err)
	}
	profiles := []protocol.Profile{p}
	fw := []firewall.Rule{{ID: "1", Action: firewall.ActionBlock, Domain: "ads.example.com"}}

	proxy, err := singbox.GenerateProxyConfigOpts(integrationReg, profiles, singbox.ProxyOpts{
		Ports:    singbox.Ports{Socks: freePort(t), HTTP: freePort(t)},
		Routing:  &snap.Compiled,
		Firewall: fw,
	})
	if err != nil {
		t.Fatal(err)
	}
	proxyJSON, _ := singbox.MarshalIndented(proxy)
	decodeOptions(t, proxyJSON)

	fwd, err := singbox.GenerateForwarderConfigOpts(integrationReg, profiles, singbox.ForwarderOpts{
		Routing:  &snap.Compiled,
		Firewall: fw,
	})
	if err != nil {
		t.Fatal(err)
	}
	fwdJSON, _ := singbox.MarshalIndented(fwd)
	decodeOptions(t, fwdJSON)
}
