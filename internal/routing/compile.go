package routing

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/netip"
	"regexp"
	"sort"
	"strings"
)

// SnapshotVersion is the persisted snapshot format version.
const SnapshotVersion = 1

// Outcome is one action bucket (block/proxy/direct) compiled from a Happ
// profile: static domain predicates, static CIDRs, and references to local
// sing-box rule-sets generated from the custom geodata files.
type Outcome struct {
	DomainRules    DomainRules `json:"domain_rules"`
	StaticIPCIDR   []string    `json:"static_ip_cidr,omitempty"`
	DomainRuleSets []string    `json:"domain_rule_sets,omitempty"`
	IPRuleSets     []string    `json:"ip_rule_sets,omitempty"`
}

func (o Outcome) hasDomain() bool {
	return !o.DomainRules.empty() || len(o.DomainRuleSets) > 0
}

func (o Outcome) hasIP() bool {
	return len(o.StaticIPCIDR) > 0 || len(o.IPRuleSets) > 0
}

// RuleSetDef describes one local source rule-set file generated from custom
// geosite/geoip data.
type RuleSetDef struct {
	Tag    string `json:"tag"`
	File   string `json:"file"`
	Format string `json:"format"`
}

// PinRoute is a pre-resolved route action for a DnsHosts pin. It lets the
// generated config rewrite the pinned domain to its pinned IP before dialing,
// so direct outbound does not bypass the pin through the system resolver.
type PinRoute struct {
	Domain   string `json:"domain"`
	Address  string `json:"address"`
	Outbound string `json:"outbound"`
}

// PACRules are compact domain-only routing overrides for the system PAC. IP
// and GeoIP rules deliberately never enter the PAC (they stay in the daemon).
type PACRules struct {
	ProxyDomains   []string `json:"proxy_domains,omitempty"`
	ProxyExact     []string `json:"proxy_exact,omitempty"`
	ProxyKeywords  []string `json:"proxy_keywords,omitempty"`
	ProxyRegex     []string `json:"proxy_regex,omitempty"`
	DirectDomains  []string `json:"direct_domains,omitempty"`
	DirectExact    []string `json:"direct_exact,omitempty"`
	DirectKeywords []string `json:"direct_keywords,omitempty"`
	DirectRegex    []string `json:"direct_regex,omitempty"`
}

// Summary is status metadata for UI/control responses.
type Summary struct {
	DirectSites   int `json:"direct_sites"`
	ProxySites    int `json:"proxy_sites"`
	BlockSites    int `json:"block_sites"`
	DirectIP      int `json:"direct_ip"`
	ProxyIP       int `json:"proxy_ip"`
	BlockIP       int `json:"block_ip"`
	GeositeGroups int `json:"geosite_groups"`
	GeoIPGroups   int `json:"geoip_groups"`
	RuleSets      int `json:"rule_sets"`
	DirectDomains int `json:"direct_domains"`
	ProxyDomains  int `json:"proxy_domains"`
	BlockDomains  int `json:"block_domains"`
	DirectCIDRs   int `json:"direct_cidrs"`
	ProxyCIDRs    int `json:"proxy_cidrs"`
	BlockCIDRs    int `json:"block_cidrs"`
	DNSHosts      int `json:"dns_hosts"`
	PACOverrides  int `json:"pac_overrides"`
}

// Compiled is the immutable routing policy consumed by both proxy and VPN
// config generation. RuleSetDir is populated at runtime from the snapshot
// directory and is not serialized.
type Compiled struct {
	Name            string              `json:"name"`
	RouteOrder      string              `json:"route_order"`
	DomainStrategy  string              `json:"domain_strategy"`
	DefaultOutbound string              `json:"default_outbound"`
	Block           Outcome             `json:"block"`
	Proxy           Outcome             `json:"proxy"`
	Direct          Outcome             `json:"direct"`
	RuleSets        []RuleSetDef        `json:"rule_sets,omitempty"`
	RuleSetDir      string              `json:"-"`
	DNSHosts        map[string][]string `json:"dns_hosts,omitempty"`
	PinRoutes       []PinRoute          `json:"pin_routes,omitempty"`
	PAC             PACRules            `json:"pac"`
	Summary         Summary             `json:"summary"`
	GeositeURL      string              `json:"geosite_url,omitempty"`
	GeoIPURL        string              `json:"geoip_url,omitempty"`
}

// Snapshot is a validated profile plus its compiled policy and raw profile.
// RuleSetFiles maps rule-set filename to file content and is only populated by
// Compile for persistence.
type Snapshot struct {
	Version      int               `json:"version"`
	ID           string            `json:"id,omitempty"`
	ProfileJSON  json.RawMessage   `json:"profile_json"`
	Compiled     Compiled          `json:"compiled"`
	RuleSetFiles map[string][]byte `json:"-"`
}

// Compile parses the profile, decodes both custom databases and compiles the
// full block-proxy-direct policy. Any unknown group, malformed database or
// unsupported profile field fails before a snapshot can be adopted.
func Compile(profileJSON, geositeData, geoipData []byte) (*Snapshot, error) {
	p, err := ParseProfile(profileJSON)
	if err != nil {
		return nil, err
	}
	geosite, err := DecodeGeosite(geositeData)
	if err != nil {
		return nil, err
	}
	geoip, err := DecodeGeoIP(geoipData)
	if err != nil {
		return nil, err
	}
	compiled, files, err := compileProfile(p, geosite, geoip)
	if err != nil {
		return nil, err
	}
	return &Snapshot{
		Version:      SnapshotVersion,
		ProfileJSON:  append(json.RawMessage(nil), bytes.TrimSpace(profileJSON)...),
		Compiled:     compiled,
		RuleSetFiles: files,
	}, nil
}

// CompileProfile compiles an already-parsed profile against decoded databases.
func CompileProfile(p Profile, geosite *GeositeDB, geoip *GeoIPDB) (*Compiled, map[string][]byte, error) {
	if err := p.Validate(); err != nil {
		return nil, nil, err
	}
	if geosite == nil || geoip == nil {
		return nil, nil, fmt.Errorf("routing: both geosite and geoip databases are required")
	}
	compiled, files, err := compileProfile(p, geosite, geoip)
	if err != nil {
		return nil, nil, err
	}
	return &compiled, files, nil
}

func compileProfile(p Profile, geosite *GeositeDB, geoip *GeoIPDB) (Compiled, map[string][]byte, error) {
	var compiled Compiled
	compiled.Name = p.Name
	compiled.RouteOrder = p.RouteOrder
	compiled.DomainStrategy = p.DomainStrategy
	compiled.DefaultOutbound = "proxy"
	compiled.GeositeURL = p.GeositeURL
	compiled.GeoIPURL = p.GeoIPURL

	defs := make([]RuleSetDef, 0, 32)
	defined := map[string]bool{}
	files := map[string][]byte{}
	geositeUsed := map[string]bool{}
	geoipUsed := map[string]bool{}

	// Build in block -> proxy -> direct order so rule-set definitions and PAC
	// override arrays are deterministic and mirror the profile's RouteOrder.
	sources := []struct {
		label string
		sites []string
		ips   []string
		out   *Outcome
	}{
		{"Block", p.BlockSites, p.BlockIP, &compiled.Block},
		{"Proxy", p.ProxySites, p.ProxyIP, &compiled.Proxy},
		{"Direct", p.DirectSites, p.DirectIP, &compiled.Direct},
	}
	effectiveSites := make([]int, 3)
	effectiveCIDRs := make([]int, 3)
	expandedDomain := [3]DomainRules{}
	expandedCIDRs := [3][]netip.Prefix{}
	for idx, src := range sources {
		siteSet, err := parseEntries(src.sites, true)
		if err != nil {
			return Compiled{}, nil, fmt.Errorf("routing: %sSites: %w", src.label, err)
		}
		ipSet, err := parseEntries(src.ips, false)
		if err != nil {
			return Compiled{}, nil, fmt.Errorf("routing: %sIp: %w", src.label, err)
		}
		src.out.DomainRules = siteSet.domainRules
		src.out.StaticIPCIDR = append([]string(nil), ipSet.ipCIDRs...)
		mergeDomainRules(&expandedDomain[idx], siteSet.domainRules)
		expandedCIDRs[idx] = appendPrefixes(expandedCIDRs[idx], ipSet.ipCIDRs)
		effectiveSites[idx] = siteSet.domainRules.count()
		effectiveCIDRs[idx] = len(ipSet.ipCIDRs)

		for _, code := range siteSet.geoSites {
			group, ok := geosite.Groups[code]
			if !ok {
				return Compiled{}, nil, fmt.Errorf("routing: geosite:%s is not present in geosite.dat", code)
			}
			if group.Rules.empty() {
				return Compiled{}, nil, fmt.Errorf("routing: geosite:%s has no domain rules", code)
			}
			tag, file, content, err := geositeRuleSet(code, group.Rules)
			if err != nil {
				return Compiled{}, nil, err
			}
			if !defined[tag] {
				defined[tag] = true
				defs = append(defs, RuleSetDef{Tag: tag, File: file, Format: "source"})
				files[file] = content
			}
			geositeUsed[code] = true
			appendUnique(&src.out.DomainRuleSets, tag)
			mergeDomainRules(&expandedDomain[idx], group.Rules)
			effectiveSites[idx] += group.Rules.count()
		}
		for _, code := range ipSet.geoIPs {
			group, ok := geoip.Groups[code]
			if !ok {
				return Compiled{}, nil, fmt.Errorf("routing: geoip:%s is not present in geoip.dat", code)
			}
			if len(group.CIDRs) == 0 {
				return Compiled{}, nil, fmt.Errorf("routing: geoip:%s has no CIDRs", code)
			}
			tag, file, content, err := geoIPRuleSet(code, group.CIDRs)
			if err != nil {
				return Compiled{}, nil, err
			}
			if !defined[tag] {
				defined[tag] = true
				defs = append(defs, RuleSetDef{Tag: tag, File: file, Format: "source"})
				files[file] = content
			}
			geoipUsed[code] = true
			appendUnique(&src.out.IPRuleSets, tag)
			expandedCIDRs[idx] = appendPrefixes(expandedCIDRs[idx], group.CIDRs)
			effectiveCIDRs[idx] += len(group.CIDRs)
		}
	}
	compiled.RuleSets = defs

	hosts, hostKeys, err := sortedHostPins(p.DNSHosts)
	if err != nil {
		return Compiled{}, nil, fmt.Errorf("routing: DnsHosts: %w", err)
	}
	compiled.DNSHosts = hosts

	// Pre-resolve each DnsHosts pin through the profile/local policy so the
	// generated proxy/forwarder route can apply the pinned IP without asking
	// the system resolver (which does not know the Happ DnsHosts map).
	for _, domain := range hostKeys {
		ips := hosts[domain]
		if len(ips) == 0 {
			continue
		}
		addr, err := netip.ParseAddr(ips[0])
		if err != nil {
			return Compiled{}, nil, fmt.Errorf("routing: DnsHosts pin %q: %w", domain, err)
		}
		compiled.PinRoutes = append(compiled.PinRoutes, PinRoute{
			Domain:   domain,
			Address:  addr.String(),
			Outbound: resolvePinOutcome(expandedDomain, expandedCIDRs, domain, addr),
		})
	}

	// Expand domain rules for the compact PAC overlay (block + proxy are
	// send-to-daemon overrides; direct is bypass). GeoIP/CIDRs are excluded.
	// DNS-pinned domains also go to the daemon so the pin is actually applied
	// instead of being short-circuited by a PAC DIRECT rule.
	var pacPAC PACRules
	var proxyPAC DomainRules
	mergeDomainRules(&proxyPAC, expandedDomain[0])
	mergeDomainRules(&proxyPAC, expandedDomain[1])
	var directPAC DomainRules
	mergeDomainRules(&directPAC, expandedDomain[2])
	pacPAC.ProxyDomains = append([]string(nil), proxyPAC.DomainSuffix...)
	pacPAC.ProxyExact = append([]string(nil), proxyPAC.Domain...)
	for _, domain := range hostKeys {
		appendUnique(&pacPAC.ProxyExact, domain)
	}
	pacPAC.ProxyKeywords = append([]string(nil), proxyPAC.DomainKeyword...)
	pacPAC.ProxyRegex = append([]string(nil), proxyPAC.DomainRegex...)
	pacPAC.DirectDomains = append([]string(nil), directPAC.DomainSuffix...)
	pacPAC.DirectExact = append([]string(nil), directPAC.Domain...)
	pacPAC.DirectKeywords = append([]string(nil), directPAC.DomainKeyword...)
	pacPAC.DirectRegex = append([]string(nil), directPAC.DomainRegex...)
	compiled.PAC = pacPAC

	compiled.Summary = Summary{
		DirectSites:   len(p.DirectSites),
		ProxySites:    len(p.ProxySites),
		BlockSites:    len(p.BlockSites),
		DirectIP:      len(p.DirectIP),
		ProxyIP:       len(p.ProxyIP),
		BlockIP:       len(p.BlockIP),
		GeositeGroups: len(geositeUsed),
		GeoIPGroups:   len(geoipUsed),
		RuleSets:      len(defs),
		DirectDomains: effectiveSites[2],
		ProxyDomains:  effectiveSites[1],
		BlockDomains:  effectiveSites[0],
		DirectCIDRs:   effectiveCIDRs[2],
		ProxyCIDRs:    effectiveCIDRs[1],
		BlockCIDRs:    effectiveCIDRs[0],
		DNSHosts:      len(hostKeys),
		PACOverrides: len(pacPAC.ProxyDomains) + len(pacPAC.ProxyExact) + len(pacPAC.ProxyKeywords) + len(pacPAC.ProxyRegex) +
			len(pacPAC.DirectDomains) + len(pacPAC.DirectExact) + len(pacPAC.DirectKeywords) + len(pacPAC.DirectRegex),
	}
	return compiled, files, nil
}

func appendPrefixes(dst []netip.Prefix, cidrs []string) []netip.Prefix {
	for _, raw := range cidrs {
		if p, err := netip.ParsePrefix(raw); err == nil {
			dst = append(dst, p.Masked())
		}
	}
	return dst
}

func resolvePinOutcome(domains [3]DomainRules, cidrs [3][]netip.Prefix, host string, addr netip.Addr) string {
	names := [3]string{"block", "proxy", "direct"}
	for i := range names {
		if matchesDomainRules(domains[i], host) {
			return names[i]
		}
	}
	if matchesLocalRUDomain(host) {
		return "direct"
	}
	for i := range names {
		for _, prefix := range cidrs[i] {
			if prefix.Contains(addr) {
				return names[i]
			}
		}
	}
	if isLocalPrivateAddr(addr) {
		return "direct"
	}
	return "proxy"
}

func matchesDomainRules(rules DomainRules, host string) bool {
	host = strings.ToLower(host)
	for _, d := range rules.Domain {
		if host == d {
			return true
		}
	}
	for _, s := range rules.DomainSuffix {
		if host == s || strings.HasSuffix(host, "."+s) {
			return true
		}
	}
	for _, keyword := range rules.DomainKeyword {
		if strings.Contains(host, strings.ToLower(keyword)) {
			return true
		}
	}
	for _, expr := range rules.DomainRegex {
		if re, err := regexp.Compile("(?i)" + expr); err == nil && re.MatchString(host) {
			return true
		}
	}
	return false
}

func matchesLocalRUDomain(host string) bool {
	host = strings.ToLower(strings.TrimSuffix(host, "."))
	for _, base := range []string{"ru", "xn--p1ai", "xn--p1acf", "xn--80asehdb", "xn--c1avg", "xn--80aswg", "xn--80adxhks", "moscow", "xn--d1acj3b"} {
		if host == base || strings.HasSuffix(host, "."+base) {
			return true
		}
	}
	return false
}

func isLocalPrivateAddr(addr netip.Addr) bool {
	addr = addr.Unmap()
	return !addr.IsGlobalUnicast() || addr.IsPrivate() || addr.IsLoopback() ||
		addr.IsLinkLocalUnicast() || addr.IsLinkLocalMulticast() || addr.IsUnspecified() || addr.IsMulticast()
}

type sourceRuleSet struct {
	Version int            `json:"version"`
	Rules   []headlessRule `json:"rules"`
}

type headlessRule struct {
	Domain        []string `json:"domain,omitempty"`
	DomainSuffix  []string `json:"domain_suffix,omitempty"`
	DomainKeyword []string `json:"domain_keyword,omitempty"`
	DomainRegex   []string `json:"domain_regex,omitempty"`
	IPCIDR        []string `json:"ip_cidr,omitempty"`
}

func geositeRuleSet(code string, rules DomainRules) (tag, file string, content []byte, err error) {
	tag = "geosite-" + code
	file = tag + ".json"
	if rules.empty() {
		return "", "", nil, fmt.Errorf("routing: geosite:%s is empty", code)
	}
	doc := sourceRuleSet{Version: 3, Rules: []headlessRule{{
		Domain:        append([]string(nil), rules.Domain...),
		DomainSuffix:  append([]string(nil), rules.DomainSuffix...),
		DomainKeyword: append([]string(nil), rules.DomainKeyword...),
		DomainRegex:   append([]string(nil), rules.DomainRegex...),
	}}}
	content, err = marshalRuleSet(doc)
	if err != nil {
		return "", "", nil, fmt.Errorf("routing: encode %s: %w", tag, err)
	}
	return tag, file, content, nil
}

func geoIPRuleSet(code string, cidrs []string) (tag, file string, content []byte, err error) {
	tag = "geoip-" + code
	file = tag + ".json"
	if len(cidrs) == 0 {
		return "", "", nil, fmt.Errorf("routing: geoip:%s is empty", code)
	}
	// Sort CIDRs? Preserve database order for deterministic output matching
	// source order.
	doc := sourceRuleSet{Version: 3, Rules: []headlessRule{{IPCIDR: append([]string(nil), cidrs...)}}}
	content, err = marshalRuleSet(doc)
	if err != nil {
		return "", "", nil, fmt.Errorf("routing: encode %s: %w", tag, err)
	}
	return tag, file, content, nil
}

func marshalRuleSet(doc sourceRuleSet) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(doc); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

// SortedTags returns the generated rule-set tags in order.
func (c *Compiled) SortedTags() []string {
	out := make([]string, len(c.RuleSets))
	for i, rs := range c.RuleSets {
		out[i] = rs.Tag
	}
	return out
}

// HostDomains returns DNS-pinned domains sorted.
func (c *Compiled) HostDomains() []string {
	if c == nil {
		return nil
	}
	out := make([]string, 0, len(c.DNSHosts))
	for host := range c.DNSHosts {
		out = append(out, host)
	}
	sort.Strings(out)
	return out
}
