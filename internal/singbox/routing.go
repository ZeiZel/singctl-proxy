package singbox

import (
	"fmt"
	"path/filepath"
	"sort"
	"strings"

	"singctl/internal/routing"
)

const routingHostsTag = "routing-hosts"

type routingRoutePlan struct {
	pinnedRules []RouteRule
	domainRules []RouteRule
	ipRules     []RouteRule
	ruleSets    []RouteRuleSet
	hasIP       bool
	hasBlock    bool
}

func planRouting(c *routing.Compiled, proxyOutbound string) (routingRoutePlan, error) {
	var plan routingRoutePlan
	if c == nil {
		return plan, nil
	}
	if proxyOutbound == "" {
		return plan, fmt.Errorf("singbox: routing profile requires a proxy outbound tag")
	}
	for _, def := range c.RuleSets {
		if def.Tag == "" || def.File == "" || filepath.Base(def.File) != def.File || strings.Contains(def.File, "..") {
			return plan, fmt.Errorf("singbox: routing rule-set has invalid tag/file")
		}
		format := def.Format
		if format == "" {
			format = "source"
		}
		path := def.File
		if c.RuleSetDir != "" {
			path = filepath.Join(c.RuleSetDir, def.File)
		}
		plan.ruleSets = append(plan.ruleSets, RouteRuleSet{
			Type: "local", Tag: def.Tag, Format: format, Path: path,
		})
	}
	// DnsHosts pins run immediately after the local firewall. Each rule
	// rewrites the pinned domain to the pinned IP and applies the pre-resolved
	// block/proxy/direct outcome, so a direct outbound never bypasses Happ's
	// DNS pin through the system resolver.
	for _, pin := range c.PinRoutes {
		if pin.Domain == "" || pin.Address == "" {
			return plan, fmt.Errorf("singbox: routing pin route is incomplete")
		}
		target := ""
		switch pin.Outbound {
		case blockTag:
			target = blockTag
			plan.hasBlock = true
		case "proxy":
			target = proxyOutbound
		case directTag:
			target = directTag
		default:
			return plan, fmt.Errorf("singbox: routing pin route has unknown outbound %q", pin.Outbound)
		}
		plan.pinnedRules = append(plan.pinnedRules, RouteRule{
			Domain: []string{pin.Domain}, OverrideAddress: pin.Address, Outbound: target,
		})
	}
	// Happ's block-proxy-direct RouteOrder: each outcome is checked in this
	// order. Domain rules run first (IPIfNonMatch); if none match, the route
	// resolves the destination and then evaluates IP rules in the same order.
	outcomes := []struct {
		out    routing.Outcome
		target string
	}{
		{c.Block, blockTag},
		{c.Proxy, proxyOutbound},
		{c.Direct, directTag},
	}
	for _, item := range outcomes {
		o := item.out
		if len(o.DomainRules.Domain) > 0 || len(o.DomainRules.DomainSuffix) > 0 ||
			len(o.DomainRules.DomainKeyword) > 0 || len(o.DomainRules.DomainRegex) > 0 {
			plan.domainRules = append(plan.domainRules, RouteRule{
				Domain:        append([]string(nil), o.DomainRules.Domain...),
				DomainSuffix:  append([]string(nil), o.DomainRules.DomainSuffix...),
				DomainKeyword: append([]string(nil), o.DomainRules.DomainKeyword...),
				DomainRegex:   append([]string(nil), o.DomainRules.DomainRegex...),
				Outbound:      item.target,
			})
		}
		if len(o.DomainRuleSets) > 0 {
			plan.domainRules = append(plan.domainRules, RouteRule{
				RuleSet: append([]string(nil), o.DomainRuleSets...), Outbound: item.target,
			})
		}
		if len(o.StaticIPCIDR) > 0 {
			plan.ipRules = append(plan.ipRules, RouteRule{
				IPCIDR: append([]string(nil), o.StaticIPCIDR...), Outbound: item.target,
			})
			plan.hasIP = true
		}
		if len(o.IPRuleSets) > 0 {
			plan.ipRules = append(plan.ipRules, RouteRule{
				RuleSet: append([]string(nil), o.IPRuleSets...), Outbound: item.target,
			})
			plan.hasIP = true
		}
		if len(o.DomainRuleSets) > 0 || len(o.IPRuleSets) > 0 ||
			len(o.DomainRules.Domain)+len(o.DomainRules.DomainSuffix)+len(o.DomainRules.DomainKeyword)+len(o.DomainRules.DomainRegex) > 0 ||
			len(o.StaticIPCIDR) > 0 {
			if item.target == blockTag {
				plan.hasBlock = true
			}
		}
	}
	return plan, nil
}

func routingDNSHosts(c *routing.Compiled) (*DNSServer, *DNSRule) {
	if c == nil || len(c.DNSHosts) == 0 {
		return nil, nil
	}
	predefined := make(map[string][]string, len(c.DNSHosts))
	domains := make([]string, 0, len(c.DNSHosts))
	for host, ips := range c.DNSHosts {
		domains = append(domains, host)
		predefined[host] = append([]string(nil), ips...)
	}
	sort.Strings(domains)
	server := &DNSServer{Type: "hosts", Tag: routingHostsTag, Predefined: predefined}
	rule := &DNSRule{Domain: domains, Server: routingHostsTag}
	return server, rule
}

func filterPinnedBootHosts(hosts []string, c *routing.Compiled) []string {
	if c == nil || len(c.DNSHosts) == 0 {
		return hosts
	}
	out := make([]string, 0, len(hosts))
	for _, host := range hosts {
		key := strings.ToLower(strings.TrimSuffix(host, "."))
		if _, pinned := c.DNSHosts[key]; pinned {
			continue
		}
		out = append(out, host)
	}
	return out
}
