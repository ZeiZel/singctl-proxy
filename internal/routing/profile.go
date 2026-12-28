// Package routing imports Happ-compatible routing profiles (including the
// mandatory RoscomVPN DEFAULT.JSON preset), converts their custom geosite.dat
// and geoip.dat protobuf databases into sing-box source rule-sets, and exposes
// a compiled, immutable routing policy for both the proxy and VPN/TUN configs.
//
// The package is pure apart from the explicitly bounded HTTPS fetcher in
// fetch.go: validation, protobuf decoding and compilation never read files or
// touch the network.
package routing

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/netip"
	"regexp"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"
)

// PresetURL is the mandatory RoscomVPN Happ routing profile.
const PresetURL = "https://raw.githubusercontent.com/hydraponique/roscomvpn-routing/main/HAPP/DEFAULT.JSON"

// PresetName is the profile name used for the one-click preset.
const PresetName = "RoscomVPN"

const (
	maxProfileBytes = 1 << 20
	maxListEntries  = 5000
	maxHostsEntries = 256
	maxEntryLength  = 512
)

// FlexBool decodes Happ's habit of encoding booleans as either JSON booleans
// or strings ("true"/"false").
type FlexBool bool

func (b *FlexBool) UnmarshalJSON(data []byte) error {
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 {
		return fmt.Errorf("empty boolean")
	}
	if trimmed[0] == '"' {
		var s string
		if err := json.Unmarshal(trimmed, &s); err != nil {
			return err
		}
		switch strings.ToLower(strings.TrimSpace(s)) {
		case "true", "1", "yes", "on":
			*b = true
			return nil
		case "false", "0", "no", "off", "":
			*b = false
			return nil
		default:
			return fmt.Errorf("invalid boolean %q", s)
		}
	}
	switch string(trimmed) {
	case "true":
		*b = true
	case "false":
		*b = false
	default:
		return fmt.Errorf("invalid boolean %s", string(trimmed))
	}
	return nil
}

// Profile is the Happ routing JSON profile shape. It accepts the fields seen in
// real profiles (including the RoscomVPN preset) and ignores display-only or
// unimplemented metadata fields.
type Profile struct {
	Name              string            `json:"Name,omitempty"`
	GlobalProxy       FlexBool          `json:"GlobalProxy"`
	UseChunkFiles     string            `json:"UseChunkFiles,omitempty"`
	RemoteDNS         string            `json:"RemoteDns,omitempty"`
	DomesticDNS       string            `json:"DomesticDns,omitempty"`
	RemoteDNSType     string            `json:"RemoteDNSType,omitempty"`
	RemoteDNSDomain   string            `json:"RemoteDNSDomain,omitempty"`
	RemoteDNSIP       string            `json:"RemoteDNSIP,omitempty"`
	DomesticDNSType   string            `json:"DomesticDNSType,omitempty"`
	DomesticDNSDomain string            `json:"DomesticDNSDomain,omitempty"`
	DomesticDNSIP     string            `json:"DomesticDNSIP,omitempty"`
	GeoIPURL          string            `json:"Geoipurl"`
	GeositeURL        string            `json:"Geositeurl"`
	LastUpdated       string            `json:"LastUpdated,omitempty"`
	DNSHosts          map[string]string `json:"DnsHosts,omitempty"`
	RouteOrder        string            `json:"RouteOrder,omitempty"`
	DirectSites       []string          `json:"DirectSites,omitempty"`
	DirectIP          []string          `json:"DirectIp,omitempty"`
	ProxySites        []string          `json:"ProxySites,omitempty"`
	ProxyIP           []string          `json:"ProxyIp,omitempty"`
	BlockSites        []string          `json:"BlockSites,omitempty"`
	BlockIP           []string          `json:"BlockIp,omitempty"`
	DomainStrategy    string            `json:"DomainStrategy,omitempty"`
	FakeDNS           FlexBool          `json:"FakeDNS"`
}

// ParseProfile parses and validates a Happ routing profile. It rejects
// unsupported semantics (direct default, non-IPIfNonMatch strategy, FakeDNS,
// other route orders, non-HTTPS geo URLs) instead of silently changing routing.
func ParseProfile(data []byte) (Profile, error) {
	if len(bytes.TrimSpace(data)) == 0 {
		return Profile{}, fmt.Errorf("routing: empty profile")
	}
	if len(data) > maxProfileBytes {
		return Profile{}, fmt.Errorf("routing: profile exceeds %d bytes", maxProfileBytes)
	}
	var p Profile
	dec := json.NewDecoder(bytes.NewReader(data))
	if err := dec.Decode(&p); err != nil {
		return Profile{}, fmt.Errorf("routing: parse profile JSON: %w", err)
	}
	if err := p.Validate(); err != nil {
		return Profile{}, err
	}
	return p, nil
}

// Validate checks p and normalizes the route order/name in place.
func (p *Profile) Validate() error {
	if p == nil {
		return fmt.Errorf("routing: nil profile")
	}
	p.Name = strings.TrimSpace(p.Name)
	if p.Name == "" {
		p.Name = "Happ routing"
	}
	if utf8.RuneCountInString(p.Name) > 120 || hasControl(p.Name) {
		return fmt.Errorf("routing: invalid profile name")
	}
	if !p.GlobalProxy {
		return fmt.Errorf("routing: profile must use GlobalProxy=true (default proxy)")
	}
	if p.FakeDNS {
		return fmt.Errorf("routing: FakeDNS=true is not supported")
	}
	if !strings.EqualFold(strings.TrimSpace(p.DomainStrategy), "IPIfNonMatch") {
		return fmt.Errorf("routing: DomainStrategy %q is not supported (need IPIfNonMatch)", p.DomainStrategy)
	}
	p.DomainStrategy = "IPIfNonMatch"
	order := strings.ToLower(strings.TrimSpace(p.RouteOrder))
	if order == "" {
		order = "block-proxy-direct"
	}
	if order != "block-proxy-direct" {
		return fmt.Errorf("routing: RouteOrder %q is not supported (need block-proxy-direct)", p.RouteOrder)
	}
	p.RouteOrder = order
	if err := ValidateHTTPSURL(p.GeoIPURL); err != nil {
		return fmt.Errorf("routing: Geoipurl: %w", err)
	}
	if err := ValidateHTTPSURL(p.GeositeURL); err != nil {
		return fmt.Errorf("routing: Geositeurl: %w", err)
	}
	if p.RemoteDNSIP != "" {
		if _, err := netip.ParseAddr(strings.TrimSpace(p.RemoteDNSIP)); err != nil {
			return fmt.Errorf("routing: RemoteDNSIP: %w", err)
		}
	}
	if p.RemoteDNSDomain != "" {
		if err := ValidateHTTPSURL(strings.TrimSpace(p.RemoteDNSDomain)); err != nil {
			return fmt.Errorf("routing: RemoteDNSDomain: %w", err)
		}
	}
	if err := validateHosts(p.DNSHosts); err != nil {
		return err
	}
	if err := validateEntryLists(p); err != nil {
		return err
	}
	// Validate every entry now, including references not yet resolved against a
	// geodata database (Compile checks the referenced codes exist).
	for _, spec := range []struct {
		label string
		items []string
		sites bool
	}{
		{"DirectSites", p.DirectSites, true},
		{"ProxySites", p.ProxySites, true},
		{"BlockSites", p.BlockSites, true},
		{"DirectIp", p.DirectIP, false},
		{"ProxyIp", p.ProxyIP, false},
		{"BlockIp", p.BlockIP, false},
	} {
		if _, err := parseEntries(spec.items, spec.sites); err != nil {
			return fmt.Errorf("routing: %s: %w", spec.label, err)
		}
	}
	return nil
}

func hasControl(s string) bool {
	for _, r := range s {
		if unicode.IsControl(r) {
			return true
		}
	}
	return false
}

func validateEntryLists(p *Profile) error {
	for label, list := range map[string][]string{
		"DirectSites": p.DirectSites, "ProxySites": p.ProxySites, "BlockSites": p.BlockSites,
		"DirectIp": p.DirectIP, "ProxyIp": p.ProxyIP, "BlockIp": p.BlockIP,
	} {
		if len(list) > maxListEntries {
			return fmt.Errorf("routing: %s has too many entries (%d > %d)", label, len(list), maxListEntries)
		}
		for _, raw := range list {
			if len(raw) > maxEntryLength || hasControl(raw) {
				return fmt.Errorf("routing: %s contains an invalid entry", label)
			}
		}
	}
	return nil
}

func validateHosts(hosts map[string]string) error {
	if len(hosts) > maxHostsEntries {
		return fmt.Errorf("routing: DnsHosts has too many entries (%d > %d)", len(hosts), maxHostsEntries)
	}
	for host, ip := range hosts {
		if _, err := normalizeDomain(host); err != nil {
			return fmt.Errorf("routing: DnsHosts host %q: %w", host, err)
		}
		if _, err := netip.ParseAddr(strings.TrimSpace(ip)); err != nil {
			return fmt.Errorf("routing: DnsHosts pin %q for %q is not an IP address", ip, host)
		}
	}
	return nil
}

func normalizeDomain(raw string) (string, error) {
	d := strings.ToLower(strings.TrimSpace(raw))
	d = strings.TrimSuffix(d, ".")
	if d == "" || len(d) > 253 {
		return "", fmt.Errorf("invalid domain %q", raw)
	}
	if strings.ContainsAny(d, " \t\r\n/:@") {
		return "", fmt.Errorf("invalid domain %q", raw)
	}
	for _, label := range strings.Split(d, ".") {
		if len(label) == 0 || len(label) > 63 {
			return "", fmt.Errorf("invalid domain %q", raw)
		}
		if label[0] == '-' || label[len(label)-1] == '-' {
			return "", fmt.Errorf("invalid domain %q", raw)
		}
		for _, r := range label {
			if (r < 'a' || r > 'z') && (r < '0' || r > '9') && r != '-' && r != '_' {
				return "", fmt.Errorf("invalid domain %q", raw)
			}
		}
	}
	return d, nil
}

// DomainRules are sing-box source-rule-set domain predicates in original,
// deterministic order (deduplicated).
type DomainRules struct {
	Domain        []string `json:"domain,omitempty"`
	DomainSuffix  []string `json:"domain_suffix,omitempty"`
	DomainKeyword []string `json:"domain_keyword,omitempty"`
	DomainRegex   []string `json:"domain_regex,omitempty"`
}

func (d *DomainRules) empty() bool {
	return len(d.Domain) == 0 && len(d.DomainSuffix) == 0 && len(d.DomainKeyword) == 0 && len(d.DomainRegex) == 0
}

func (d *DomainRules) count() int {
	return len(d.Domain) + len(d.DomainSuffix) + len(d.DomainKeyword) + len(d.DomainRegex)
}

type entrySet struct {
	geoSites    []string
	geoIPs      []string
	domainRules DomainRules
	ipCIDRs     []string
}

func parseEntries(list []string, sites bool) (entrySet, error) {
	var out entrySet
	seenSites := map[string]bool{}
	seenIPs := map[string]bool{}
	seenDomains := map[string]bool{}
	seenCIDRs := map[string]bool{}
	seenKeyword := map[string]bool{}
	seenRegex := map[string]bool{}
	for _, raw := range list {
		s := strings.TrimSpace(raw)
		if s == "" {
			return entrySet{}, fmt.Errorf("empty entry")
		}
		if hasControl(s) {
			return entrySet{}, fmt.Errorf("entry contains control characters")
		}
		lower := strings.ToLower(s)
		if sites {
			if code, ok := strings.CutPrefix(lower, "geosite:"); ok {
				code = strings.TrimSpace(code)
				if !validGeoCode(code) {
					return entrySet{}, fmt.Errorf("invalid geosite code %q", code)
				}
				if !seenSites[code] {
					seenSites[code] = true
					out.geoSites = append(out.geoSites, code)
				}
				continue
			}
			prefix, rest, hasPrefix := strings.Cut(lower, ":")
			if hasPrefix {
				if !isKnownSitePrefix(prefix) {
					return entrySet{}, fmt.Errorf("unsupported site entry %q", s)
				}
				rest = strings.TrimSpace(rest)
				switch prefix {
				case "domain", "domain-suffix", "domain_suffix":
					d, err := normalizeDomain(rest)
					if err != nil {
						return entrySet{}, err
					}
					if !seenDomains["s:"+d] {
						seenDomains["s:"+d] = true
						out.domainRules.DomainSuffix = append(out.domainRules.DomainSuffix, d)
					}
				case "full", "exact":
					d, err := normalizeDomain(rest)
					if err != nil {
						return entrySet{}, err
					}
					if !seenDomains["d:"+d] {
						seenDomains["d:"+d] = true
						out.domainRules.Domain = append(out.domainRules.Domain, d)
					}
				case "keyword", "plain":
					kw := strings.ToLower(rest)
					if kw == "" || len(kw) > 256 {
						return entrySet{}, fmt.Errorf("invalid domain keyword %q", s)
					}
					if !seenKeyword[kw] {
						seenKeyword[kw] = true
						out.domainRules.DomainKeyword = append(out.domainRules.DomainKeyword, kw)
					}
				case "regexp", "regex":
					if rest == "" || len(rest) > maxEntryLength {
						return entrySet{}, fmt.Errorf("invalid domain regexp")
					}
					if _, err := regexp.Compile(rest); err != nil {
						return entrySet{}, fmt.Errorf("invalid domain regexp: %w", err)
					}
					if !seenRegex[rest] {
						seenRegex[rest] = true
						out.domainRules.DomainRegex = append(out.domainRules.DomainRegex, rest)
					}
				}
				continue
			}
			// Bare domain or "*.domain" — suffixed match.
			rest = strings.TrimPrefix(lower, "*.")
			d, err := normalizeDomain(rest)
			if err != nil {
				return entrySet{}, err
			}
			if !seenDomains["s:"+d] {
				seenDomains["s:"+d] = true
				out.domainRules.DomainSuffix = append(out.domainRules.DomainSuffix, d)
			}
			continue
		}
		if code, ok := strings.CutPrefix(lower, "geoip:"); ok {
			code = strings.TrimSpace(code)
			if !validGeoCode(code) {
				return entrySet{}, fmt.Errorf("invalid geoip code %q", code)
			}
			if !seenIPs[code] {
				seenIPs[code] = true
				out.geoIPs = append(out.geoIPs, code)
			}
			continue
		}
		if strings.Contains(s, ":") {
			// IPv6 literal or unsupported prefix; ParseAddr/ParsePrefix below
			// will validate the former and reject the latter.
			if _, err := netip.ParseAddr(s); err != nil {
				return entrySet{}, fmt.Errorf("unsupported IP entry %q", s)
			}
		}
		var prefix netip.Prefix
		if pref, err := netip.ParsePrefix(s); err == nil {
			prefix = pref.Masked()
		} else if addr, err := netip.ParseAddr(s); err == nil {
			bits := 32
			if addr.Is6() {
				bits = 128
			}
			prefix = netip.PrefixFrom(addr, bits).Masked()
		} else {
			return entrySet{}, fmt.Errorf("invalid IP/CIDR %q: %v", s, err)
		}
		cidr := prefix.String()
		if !seenCIDRs[cidr] {
			seenCIDRs[cidr] = true
			out.ipCIDRs = append(out.ipCIDRs, cidr)
		}
	}
	return out, nil
}

func isKnownSitePrefix(p string) bool {
	switch p {
	case "domain", "domain-suffix", "domain_suffix", "full", "exact", "keyword", "plain", "regexp", "regex":
		return true
	}
	return false
}

func validGeoCode(code string) bool {
	if code == "" || len(code) > 64 {
		return false
	}
	for _, r := range code {
		if (r < 'a' || r > 'z') && (r < '0' || r > '9') && r != '-' && r != '_' {
			return false
		}
	}
	return true
}

// sortedHostPins normalizes and returns the profile DNS pin map in sorted
// domain order with canonical IP strings. Each domain maps to one IP (Happ's
// DnsHosts shape); duplicates differing only in case are merged.
func sortedHostPins(hosts map[string]string) (map[string][]string, []string, error) {
	out := make(map[string][]string, len(hosts))
	for host, rawIP := range hosts {
		domain, err := normalizeDomain(host)
		if err != nil {
			return nil, nil, err
		}
		addr, err := netip.ParseAddr(strings.TrimSpace(rawIP))
		if err != nil {
			return nil, nil, err
		}
		ip := addr.String()
		found := false
		for _, existing := range out[domain] {
			if existing == ip {
				found = true
				break
			}
		}
		if !found {
			out[domain] = append(out[domain], ip)
		}
	}
	keys := make([]string, 0, len(out))
	for key := range out {
		sort.Strings(out[key])
		keys = append(keys, key)
	}
	sort.Strings(keys)
	return out, keys, nil
}
