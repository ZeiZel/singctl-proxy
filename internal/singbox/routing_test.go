package singbox

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"singctl/internal/firewall"
	"singctl/internal/protocol"
	"singctl/internal/routing"
)

func routingTestCompiled(t *testing.T) *routing.Compiled {
	t.Helper()
	read := func(rel string) []byte {
		data, err := os.ReadFile(filepath.Join("..", "routing", "testdata", rel))
		if err != nil {
			t.Fatalf("read %s: %v", rel, err)
		}
		return data
	}
	snap, err := routing.Compile(read("happ_default.json"), read("geosite_small.dat"), read("geoip_small.dat"))
	if err != nil {
		t.Fatalf("compile routing fixture: %v", err)
	}
	dir := t.TempDir()
	for _, def := range snap.Compiled.RuleSets {
		if err := os.WriteFile(filepath.Join(dir, def.File), snap.RuleSetFiles[def.File], 0o600); err != nil {
			t.Fatal(err)
		}
	}
	snap.Compiled.RuleSetDir = dir
	return &snap.Compiled
}

func ruleOutbounds(rules []RouteRule) []string {
	out := make([]string, len(rules))
	for i, r := range rules {
		if r.Action != "" {
			out[i] = r.Action
		} else {
			out[i] = r.Outbound
		}
	}
	return out
}

func TestProxyConfig_RoutingProfileAndFirewallPrecedence(t *testing.T) {
	reg := fakeRegistry(t)
	compiled := routingTestCompiled(t)
	fw := []firewall.Rule{{ID: "fw", Action: firewall.ActionBlock, Domain: "ads.example.com"}}
	cfg, err := GenerateProxyConfigOpts(reg, []protocol.Profile{fakeProfile()}, ProxyOpts{
		Firewall: fw,
		Routing:  compiled,
	})
	if err != nil {
		t.Fatalf("GenerateProxyConfigOpts: %v", err)
	}
	if cfg.Route == nil || cfg.Route.Final != "proxy" {
		t.Fatalf("route final = %+v", cfg.Route)
	}
	if len(cfg.Route.RuleSet) != 22 {
		t.Fatalf("route rule_set count = %d, want 22", len(cfg.Route.RuleSet))
	}
	for _, rs := range cfg.Route.RuleSet {
		if rs.Type != "local" || rs.Format != "source" || !filepath.IsAbs(rs.Path) {
			t.Fatalf("bad rule_set def %+v", rs)
		}
		if _, err := os.Stat(rs.Path); err != nil {
			t.Fatalf("rule_set file missing: %v", err)
		}
	}
	rules := cfg.Route.Rules
	// sniff, firewall block, two DnsHosts pin rules, profile block/proxy/direct
	// domain, local ru direct, resolve, profile direct IP, local private direct.
	want := []string{"sniff", "block", "direct", "direct", "block", "proxy", "direct", "direct", "resolve", "direct", "direct"}
	if got := ruleOutbounds(rules); !reflect.DeepEqual(got, want) {
		t.Fatalf("rule order/outbounds = %v, want %v\n%+v", got, want, rules)
	}
	if rules[1].DomainSuffix == nil || rules[1].DomainSuffix[0] != "ads.example.com" {
		t.Fatalf("firewall rule not first: %+v", rules[1])
	}
	if len(rules[2].Domain) != 1 || rules[2].Domain[0] != "lkfl2.nalog.ru" || rules[2].OverrideAddress != "213.24.64.175" || rules[2].Outbound != "direct" {
		t.Fatalf("first DnsHosts pin route = %+v", rules[2])
	}
	if !reflect.DeepEqual(rules[4].RuleSet, []string{"geosite-win-spy", "geosite-torrent", "geosite-category-ads"}) {
		t.Fatalf("profile block groups = %v", rules[4].RuleSet)
	}
	if !reflect.DeepEqual(rules[5].RuleSet, []string{"geosite-google-play", "geosite-github", "geosite-twitch-ads", "geosite-youtube", "geosite-telegram"}) {
		t.Fatalf("profile proxy groups = %v", rules[5].RuleSet)
	}
	if len(rules[6].RuleSet) != 12 {
		t.Fatalf("profile direct groups = %v", rules[6].RuleSet)
	}
	if rules[7].DomainRegex == nil || rules[8].Action != "resolve" {
		t.Fatalf("local ru/resolve missing: %+v %+v", rules[7], rules[8])
	}
	if !reflect.DeepEqual(rules[9].RuleSet, []string{"geoip-private", "geoip-direct"}) || rules[9].Outbound != "direct" {
		t.Fatalf("profile IP rules = %+v", rules[9])
	}
	if !rules[10].IPIsPrivate || rules[10].Outbound != "direct" {
		t.Fatalf("local private rule = %+v", rules[10])
	}
	// DNS pins and default proxy DNS.
	var hosts *DNSServer
	for i := range cfg.DNS.Servers {
		if cfg.DNS.Servers[i].Type == "hosts" {
			hosts = &cfg.DNS.Servers[i]
		}
	}
	if hosts == nil || hosts.Tag != routingHostsTag || !reflect.DeepEqual(hosts.Predefined["lkfl2.nalog.ru"], []string{"213.24.64.175"}) ||
		!reflect.DeepEqual(hosts.Predefined["lknpd.nalog.ru"], []string{"213.24.64.181"}) {
		t.Fatalf("DNS host pins = %+v", hosts)
	}
	if len(cfg.DNS.Rules) == 0 || cfg.DNS.Rules[0].Server != routingHostsTag || len(cfg.DNS.Rules[0].Domain) != 2 {
		t.Fatalf("DNS pin rule not first: %+v", cfg.DNS.Rules)
	}
	if cfg.DNS.Final != proxyDNSTag {
		t.Fatalf("DNS final = %q", cfg.DNS.Final)
	}
	// Block outbound exists exactly once despite firewall + profile blocks.
	blocks := 0
	for _, ob := range cfg.Outbounds {
		if _, ok := ob.(BlockOutbound); ok {
			blocks++
		}
	}
	if blocks != 1 {
		t.Fatalf("block outbounds = %d, want 1", blocks)
	}
}

func TestForwarderConfig_RoutingProfileAndFirewall(t *testing.T) {
	reg := fakeRegistry(t)
	compiled := routingTestCompiled(t)
	fw := []firewall.Rule{{ID: "fw", Action: firewall.ActionBlock, Domain: "ads.example.com"}}
	cfg, err := GenerateForwarderConfigOpts(reg, []protocol.Profile{fakeProfile()}, ForwarderOpts{
		Routing:  compiled,
		Firewall: fw,
	})
	if err != nil {
		t.Fatalf("GenerateForwarderConfigOpts: %v", err)
	}
	if cfg.Route.Final != socksOutTag || len(cfg.Route.RuleSet) != 22 {
		t.Fatalf("forwarder route = %+v", cfg.Route)
	}
	// sniff, hijack-dns, firewall block, two DnsHosts pins, profile
	// block/proxy/direct domain, local ru direct, resolve, profile direct IP,
	// local private direct.
	want := []string{"sniff", "hijack-dns", "block", "direct", "direct", "block", "socks-out", "direct", "direct", "resolve", "direct", "direct"}
	if got := ruleOutbounds(cfg.Route.Rules); !reflect.DeepEqual(got, want) {
		t.Fatalf("forwarder rule order = %v, want %v\n%+v", got, want, cfg.Route.Rules)
	}
	if cfg.Route.Rules[2].DomainSuffix == nil {
		t.Fatalf("firewall must precede routing rules: %+v", cfg.Route.Rules[2])
	}
	if cfg.Route.Rules[3].OverrideAddress != "213.24.64.175" || cfg.Route.Rules[3].Outbound != directTag {
		t.Fatalf("VPN DnsHosts pin route = %+v", cfg.Route.Rules[3])
	}
	if cfg.Route.Rules[6].Outbound != socksOutTag {
		t.Fatalf("VPN profile proxy outcome must target socks-out: %+v", cfg.Route.Rules[6])
	}
	var hasSocks, hasDirect, hasBlock bool
	for _, ob := range cfg.Outbounds {
		switch v := ob.(type) {
		case SocksOutbound:
			hasSocks = v.Tag == socksOutTag
		case DirectOutbound:
			hasDirect = v.Tag == directTag
		case BlockOutbound:
			hasBlock = v.Tag == blockTag
		}
	}
	if !hasSocks || !hasDirect || !hasBlock {
		t.Fatalf("forwarder outbounds missing: socks=%v direct=%v block=%v", hasSocks, hasDirect, hasBlock)
	}
	var hosts *DNSServer
	for i := range cfg.DNS.Servers {
		if cfg.DNS.Servers[i].Type == "hosts" {
			hosts = &cfg.DNS.Servers[i]
		}
	}
	if hosts == nil || !reflect.DeepEqual(hosts.Predefined["lknpd.nalog.ru"], []string{"213.24.64.181"}) {
		t.Fatalf("forwarder DNS pins = %+v", hosts)
	}
	if len(cfg.DNS.Rules) != 1 || cfg.DNS.Rules[0].Server != routingHostsTag {
		t.Fatalf("forwarder DNS rules = %+v", cfg.DNS.Rules)
	}
	// Marshal must use the real sing-box field names.
	data, err := MarshalIndented(cfg)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(data, &decoded); err != nil {
		t.Fatal(err)
	}
	route := decoded["route"].(map[string]any)
	if _, ok := route["rule_set"].([]any); !ok {
		t.Fatalf("rule_set missing from JSON: %s", data)
	}
	if !strings.Contains(string(data), `"predefined"`) || !strings.Contains(string(data), `"action": "resolve"`) {
		t.Fatalf("DNS/dynamic routing JSON missing:\n%s", data)
	}
}

func TestForwarderConfig_NoProfileNoFirewallUnchangedShape(t *testing.T) {
	reg := fakeRegistry(t)
	cfg, err := GenerateForwarderConfigOpts(reg, []protocol.Profile{fakeProfile()}, ForwarderOpts{})
	if err != nil {
		t.Fatal(err)
	}
	if len(cfg.Route.RuleSet) != 0 {
		t.Fatalf("rule_set unexpectedly present: %+v", cfg.Route.RuleSet)
	}
	for _, ob := range cfg.Outbounds {
		if _, ok := ob.(BlockOutbound); ok {
			t.Fatalf("block outbound unexpectedly present without firewall/routing")
		}
	}
	if len(cfg.DNS.Servers) != 1 || len(cfg.DNS.Rules) != 0 {
		t.Fatalf("DNS unexpectedly changed: %+v", cfg.DNS)
	}
}
