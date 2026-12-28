package routing

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"net/http"
	"net/url"
	"os"
	"strings"
	"testing"
	"time"
)

func testdata(t *testing.T, name string) []byte {
	t.Helper()
	data, err := os.ReadFile("testdata/" + name)
	if err != nil {
		t.Fatalf("read testdata/%s: %v", name, err)
	}
	return data
}

func encodeVarint(v uint64) []byte {
	var out []byte
	for {
		b := byte(v & 0x7f)
		v >>= 7
		if v != 0 {
			out = append(out, b|0x80)
		} else {
			out = append(out, b)
			return out
		}
	}
}

func pbFieldVarint(num int, v uint64) []byte {
	return append(encodeVarint(uint64(num<<3)), encodeVarint(v)...)
}

func pbFieldBytes(num int, payload []byte) []byte {
	out := encodeVarint(uint64(num<<3 | 2))
	out = append(out, encodeVarint(uint64(len(payload)))...)
	return append(out, payload...)
}

func pbDomain(typ uint64, value string) []byte {
	var b []byte
	b = append(b, pbFieldVarint(1, typ)...)
	b = append(b, pbFieldBytes(2, []byte(value))...)
	return pbFieldBytes(2, b)
}

func pbGeoIPGroup(code string, cidr []byte) []byte {
	return pbFieldBytes(1, append(pbFieldBytes(1, []byte(code)), cidr...))
}

func pbGeoIP(ip []byte, prefix uint64, reverse bool) []byte {
	var b []byte
	b = append(b, pbFieldBytes(1, ip)...)
	b = append(b, pbFieldVarint(2, prefix)...)
	if reverse {
		b = append(b, pbFieldVarint(3, 1)...)
	}
	return pbFieldBytes(2, b)
}

func TestActualPresetProfileCompilesAllGroups(t *testing.T) {
	raw := testdata(t, "happ_default.json")
	profile, err := ParseProfile(raw)
	if err != nil {
		t.Fatalf("ParseProfile: %v", err)
	}
	if profile.Name != PresetName || profile.RouteOrder != "block-proxy-direct" || profile.DomainStrategy != "IPIfNonMatch" {
		t.Fatalf("profile basics = %+v", profile)
	}
	if !profile.GlobalProxy || profile.FakeDNS {
		t.Fatalf("GlobalProxy/FakeDNS not enforced: %+v", profile)
	}
	if profile.GeositeURL != "https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geosite@202612050717/release/geosite.dat" {
		t.Fatalf("Geositeurl = %q", profile.GeositeURL)
	}
	if profile.GeoIPURL != "https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geoip@202612281116/release/geoip.dat" {
		t.Fatalf("Geoipurl = %q", profile.GeoIPURL)
	}

	snap, err := Compile(raw, testdata(t, "geosite_small.dat"), testdata(t, "geoip_small.dat"))
	if err != nil {
		t.Fatalf("Compile: %v", err)
	}
	c := snap.Compiled
	if c.Name != PresetName || c.DefaultOutbound != "proxy" || c.RouteOrder != "block-proxy-direct" || c.DomainStrategy != "IPIfNonMatch" {
		t.Fatalf("compiled basics = %+v", c)
	}
	if got, want := len(c.RuleSets), 22; got != want {
		t.Fatalf("rule sets = %d, want %d (%v)", got, want, c.SortedTags())
	}
	wantBlock := []string{"geosite-win-spy", "geosite-torrent", "geosite-category-ads"}
	if strings.Join(c.Block.DomainRuleSets, ",") != strings.Join(wantBlock, ",") {
		t.Fatalf("block rule sets = %v, want %v", c.Block.DomainRuleSets, wantBlock)
	}
	wantProxy := []string{"geosite-google-play", "geosite-github", "geosite-twitch-ads", "geosite-youtube", "geosite-telegram"}
	if strings.Join(c.Proxy.DomainRuleSets, ",") != strings.Join(wantProxy, ",") {
		t.Fatalf("proxy rule sets = %v, want %v", c.Proxy.DomainRuleSets, wantProxy)
	}
	if len(c.Direct.DomainRuleSets) != 12 {
		t.Fatalf("direct rule sets = %v, want all 12 DirectSites groups", c.Direct.DomainRuleSets)
	}
	if strings.Join(c.Direct.IPRuleSets, ",") != "geoip-private,geoip-direct" {
		t.Fatalf("direct IP rule sets = %v", c.Direct.IPRuleSets)
	}
	if len(c.Block.IPRuleSets) != 0 || len(c.Proxy.IPRuleSets) != 0 {
		t.Fatalf("unexpected IP rule sets: block=%v proxy=%v", c.Block.IPRuleSets, c.Proxy.IPRuleSets)
	}
	// Every geosite/geoip group referenced by the profile must have a
	// generated source rule-set with the expected content.
	seenTags := map[string]bool{}
	for _, def := range c.RuleSets {
		seenTags[def.Tag] = true
		if def.Format != "source" || def.File != def.Tag+".json" {
			t.Fatalf("bad definition %+v", def)
		}
		content, ok := snap.RuleSetFiles[def.File]
		if !ok {
			t.Fatalf("missing content for %s", def.File)
		}
		var doc struct {
			Version int `json:"version"`
			Rules   []struct {
				Domain        []string `json:"domain"`
				DomainSuffix  []string `json:"domain_suffix"`
				DomainKeyword []string `json:"domain_keyword"`
				DomainRegex   []string `json:"domain_regex"`
				IPCIDR        []string `json:"ip_cidr"`
			} `json:"rules"`
		}
		if err := json.Unmarshal(content, &doc); err != nil {
			t.Fatalf("%s invalid JSON: %v", def.File, err)
		}
		if doc.Version != 3 || len(doc.Rules) != 1 {
			t.Fatalf("%s shape = %+v", def.File, doc)
		}
	}
	for _, code := range []string{"category-ru", "whitelist", "microsoft", "apple", "epicgames", "riot", "escapefromtarkov", "steam", "twitch", "pinterest", "faceit", "google-play", "github", "twitch-ads", "youtube", "telegram", "win-spy", "torrent", "category-ads", "private"} {
		if !seenTags["geosite-"+code] {
			t.Errorf("missing geosite rule-set for %s", code)
		}
	}
	for _, code := range []string{"private", "direct"} {
		if !seenTags["geoip-"+code] {
			t.Errorf("missing geoip rule-set for %s", code)
		}
	}
	var githubDoc struct {
		Rules []struct {
			DomainSuffix  []string `json:"domain_suffix"`
			DomainKeyword []string `json:"domain_keyword"`
			DomainRegex   []string `json:"domain_regex"`
		} `json:"rules"`
	}
	if err := json.Unmarshal(snap.RuleSetFiles["geosite-github.json"], &githubDoc); err != nil {
		t.Fatal(err)
	}
	if len(githubDoc.Rules) != 1 || !contains(githubDoc.Rules[0].DomainSuffix, "github.example") {
		t.Fatalf("github rule-set content = %+v", githubDoc)
	}
	var ruDoc struct {
		Rules []struct {
			Domain        []string `json:"domain"`
			DomainSuffix  []string `json:"domain_suffix"`
			DomainKeyword []string `json:"domain_keyword"`
			DomainRegex   []string `json:"domain_regex"`
		} `json:"rules"`
	}
	if err := json.Unmarshal(snap.RuleSetFiles["geosite-category-ru.json"], &ruDoc); err != nil {
		t.Fatal(err)
	}
	r := ruDoc.Rules[0]
	if !contains(r.Domain, "exact.ru") || !contains(r.DomainKeyword, "keyword") || len(r.DomainRegex) == 0 || !contains(r.DomainSuffix, "category-ru.example") {
		t.Fatalf("category-ru did not preserve all domain types: %+v", r)
	}
	var geoDoc struct {
		Rules []struct {
			IPCIDR []string `json:"ip_cidr"`
		} `json:"rules"`
	}
	if err := json.Unmarshal(snap.RuleSetFiles["geoip-direct.json"], &geoDoc); err != nil {
		t.Fatal(err)
	}
	if !contains(geoDoc.Rules[0].IPCIDR, "1.52.1.194/32") || !contains(geoDoc.Rules[0].IPCIDR, "2001:db8::/32") {
		t.Fatalf("geoip-direct CIDRs = %v", geoDoc.Rules[0].IPCIDR)
	}

	// DNS host pins and summary.
	if got := c.DNSHosts["lkfl2.nalog.ru"]; len(got) != 1 || got[0] != "213.24.64.175" {
		t.Fatalf("lkfl2 pin = %v", got)
	}
	if got := c.DNSHosts["lknpd.nalog.ru"]; len(got) != 1 || got[0] != "213.24.64.181" {
		t.Fatalf("lknpd pin = %v", got)
	}
	if !contains(c.PAC.ProxyExact, "lkfl2.nalog.ru") || !contains(c.PAC.ProxyExact, "lknpd.nalog.ru") {
		t.Fatalf("DNS-pinned domains must be PAC proxy overrides: %v", c.PAC.ProxyExact)
	}
	if len(c.PinRoutes) != 2 {
		t.Fatalf("pin routes = %+v", c.PinRoutes)
	}
	pin := c.PinRoutes[0]
	if pin.Domain != "lkfl2.nalog.ru" || pin.Address != "213.24.64.175" || pin.Outbound != "direct" {
		t.Fatalf("first pin route = %+v", pin)
	}
	wantSummary := Summary{
		DirectSites: 12, ProxySites: 5, BlockSites: 3, DirectIP: 2,
		GeositeGroups: 20, GeoIPGroups: 2, RuleSets: 22,
		DirectDomains: 16, ProxyDomains: 5, BlockDomains: 3,
		DirectCIDRs: 5, DNSHosts: 2,
	}
	// Compute exact PAC override count from the compiled arrays instead of
	// hard-coding test-fixture-specific synthetic extras.
	pacCount := len(c.PAC.ProxyDomains) + len(c.PAC.ProxyExact) + len(c.PAC.ProxyKeywords) + len(c.PAC.ProxyRegex) +
		len(c.PAC.DirectDomains) + len(c.PAC.DirectExact) + len(c.PAC.DirectKeywords) + len(c.PAC.DirectRegex)
	wantSummary.PACOverrides = pacCount
	if c.Summary != wantSummary {
		t.Fatalf("summary = %+v, want %+v", c.Summary, wantSummary)
	}
	// PAC gets domain overrides only, never GeoIP CIDRs.
	for _, list := range [][]string{
		c.PAC.ProxyDomains, c.PAC.ProxyExact, c.PAC.ProxyKeywords, c.PAC.ProxyRegex,
		c.PAC.DirectDomains, c.PAC.DirectExact, c.PAC.DirectKeywords, c.PAC.DirectRegex,
	} {
		for _, v := range list {
			if strings.Contains(v, "/") || strings.Contains(v, "10.0.0.0") || strings.Contains(v, "1.52.1.194") {
				t.Fatalf("PAC overlay contains IP/GeoIP-like value %q", v)
			}
		}
	}
	for _, want := range []string{"youtube.example", "win-spy.example", "category-ru.example"} {
		found := false
		for _, v := range append(append([]string{}, c.PAC.ProxyDomains...), c.PAC.DirectDomains...) {
			if v == want {
				found = true
			}
		}
		if !found {
			t.Errorf("PAC overlay missing domain %q", want)
		}
	}
}

func contains(list []string, want string) bool {
	for _, v := range list {
		if v == want {
			return true
		}
	}
	return false
}

func TestProfileValidationRejectsUnsafeOrUnsupported(t *testing.T) {
	base := string(testdata(t, "happ_default.json"))
	tests := []struct {
		name string
		raw  string
		want string
	}{
		{"global false", strings.Replace(base, `"GlobalProxy": "true"`, `"GlobalProxy": "false"`, 1), "GlobalProxy"},
		{"global missing", strings.Replace(base, `"GlobalProxy": "true",`, ``, 1), "GlobalProxy"},
		{"strategy AsIs", strings.Replace(base, `"DomainStrategy": "IPIfNonMatch"`, `"DomainStrategy": "AsIs"`, 1), "DomainStrategy"},
		{"route order other", strings.Replace(base, `"RouteOrder": "block-proxy-direct"`, `"RouteOrder": "proxy-block-direct"`, 1), "RouteOrder"},
		{"fakedns true", strings.Replace(base, `"FakeDNS": "false"`, `"FakeDNS": "true"`, 1), "FakeDNS"},
		{"file geourl", strings.Replace(base, `https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geoip@202612281116/release/geoip.dat`, `file:///etc/passwd`, 1), "Geoipurl"},
		{"http geourl", strings.Replace(base, `https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geoip@202612281116/release/geoip.dat`, `http://example.com/geoip.dat`, 1), "Geoipurl"},
		{"localhost geourl", strings.Replace(base, `https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geoip@202612281116/release/geoip.dat`, `https://127.0.0.1/geoip.dat`, 1), "Geoipurl"},
		{"private geourl", strings.Replace(base, `https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geoip@202612281116/release/geoip.dat`, `https://192.168.1.10/geoip.dat`, 1), "Geoipurl"},
		{"missing geositeurl", strings.Replace(base, `"Geositeurl": "https://cdn.jsdelivr.net/gh/hydraponique/roscomvpn-geosite@202612050717/release/geosite.dat"`, `"Geositeurl": ""`, 1), "Geositeurl"},
		{"bad dns pin", strings.Replace(base, `"lkfl2.nalog.ru": "213.24.64.175"`, `"lkfl2.nalog.ru": "https://evil.example"`, 1), "DnsHosts"},
		{"bad cidr", strings.Replace(base, `"geoip:private",`, `"299.1.1.1/24",`, 1), "DirectIp"},
		{"unsupported site prefix", strings.Replace(base, `"geosite:whitelist",`, `"whatever:whitelist",`, 1), "DirectSites"},
		{"invalid json", base[:len(base)-10], "parse profile JSON"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			_, err := ParseProfile([]byte(tc.raw))
			if err == nil {
				t.Fatalf("ParseProfile succeeded, want error containing %q", tc.want)
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("error = %v, want containing %q", err, tc.want)
			}
		})
	}
}

func TestParseSourcePresetHTTPSAndHappOnAdd(t *testing.T) {
	for _, alias := range []string{"preset", "preset:roscom", "roscomvpn-preset", PresetURL} {
		source, embedded, err := ParseSource(alias)
		if err != nil || embedded != nil || source.Kind != SourcePreset || source.Value != PresetURL {
			t.Fatalf("ParseSource(%q) = %+v, %v", alias, source, err)
		}
	}
	source, embedded, err := ParseSource("https://example.com/routing/DEFAULT.JSON")
	if err != nil || embedded != nil || source.Kind != SourceHTTPS || source.Value != "https://example.com/routing/DEFAULT.JSON" {
		t.Fatalf("https source = %+v, %v", source, err)
	}
	profileRaw := testdata(t, "happ_default.json")
	link := "happ://routing/onadd/" + base64.StdEncoding.EncodeToString(profileRaw)
	source, embedded, err = ParseSource(link)
	if err != nil || source.Kind != SourceHapp || source.Value != link {
		t.Fatalf("happ source = %+v, %v", source, err)
	}
	if _, err := ParseProfile(embedded); err != nil {
		t.Fatalf("decoded Happ profile invalid: %v", err)
	}
	// URL-safe, unpadded base64 must decode as well.
	rawURL := base64.RawURLEncoding.EncodeToString(profileRaw)
	if _, embedded, err := ParseSource("happ://routing/onadd/" + rawURL); err != nil {
		t.Fatalf("raw URL base64: %v", err)
	} else if !bytes.Equal(bytes.TrimSpace(embedded), bytes.TrimSpace(profileRaw)) {
		t.Fatal("decoded payload mismatch")
	}
	for _, bad := range []string{
		"",
		"http://example.com/profile.json",
		"file:///etc/passwd",
		"https://localhost/profile.json",
		"https://127.0.0.1/profile.json",
		"https://example.com:8443/profile.json",
		"https://user:pass@example.com/profile.json",
		"happ://routing/off",
		"happ://routing/add/" + base64.StdEncoding.EncodeToString(profileRaw),
		"happ://routing/onadd/not-base64!",
		"happ://routing/onadd/" + base64.StdEncoding.EncodeToString([]byte(`"not object"`)),
		"ftp://example.com/profile.json",
	} {
		if _, _, err := ParseSource(bad); err == nil {
			t.Errorf("ParseSource(%q) succeeded, want rejection", bad)
		}
	}
}

func TestDecodeGeodataTypesAndBounds(t *testing.T) {
	geosite, err := DecodeGeosite(testdata(t, "geosite_small.dat"))
	if err != nil {
		t.Fatal(err)
	}
	ru, ok := geosite.Groups["category-ru"]
	if !ok || !contains(ru.Rules.Domain, "exact.ru") || !contains(ru.Rules.DomainSuffix, "category-ru.example") ||
		!contains(ru.Rules.DomainKeyword, "keyword") || len(ru.Rules.DomainRegex) != 1 {
		t.Fatalf("category-ru decode = %+v", ru)
	}
	geoip, err := DecodeGeoIP(testdata(t, "geoip_small.dat"))
	if err != nil {
		t.Fatal(err)
	}
	if got := geoip.Groups["direct"].CIDRs; len(got) != 3 || !contains(got, "2.26.8.0/24") || !contains(got, "2001:db8::/32") {
		t.Fatalf("geoip direct = %v", got)
	}

	// Malformed inputs fail closed.
	if _, err := DecodeGeosite(nil); err == nil {
		t.Error("empty geosite accepted")
	}
	if _, err := DecodeGeosite(make([]byte, maxGeoBytes+1)); err == nil {
		t.Error("oversized geosite accepted")
	}
	if _, err := DecodeGeoIP(make([]byte, maxGeoBytes+1)); err == nil {
		t.Error("oversized geoip accepted")
	}
	truncated := testdata(t, "geosite_small.dat")
	if _, err := DecodeGeosite(truncated[:len(truncated)-1]); err == nil {
		t.Error("truncated geosite accepted")
	}
	badWire := []byte{0x0b} // field 1, wire type 3 (start group) is rejected
	if _, err := DecodeGeosite(badWire); err == nil {
		t.Error("unsupported wire type accepted")
	}
	badLen := []byte{0x0a, 0xff}
	if _, err := DecodeGeoIP(badLen); err == nil {
		t.Error("truncated varint accepted")
	}
	// GeoIP structural errors: invalid address length, prefix > 32, reverse.
	badIP := pbGeoIPGroup("CUSTOM", pbGeoIP([]byte{1, 2, 3}, 24, false))
	if _, err := DecodeGeoIP(badIP); err == nil {
		t.Error("3-byte geoip address accepted")
	}
	badPrefix := pbGeoIPGroup("CUSTOM", pbGeoIP([]byte{1, 2, 3, 4}, 33, false))
	if _, err := DecodeGeoIP(badPrefix); err == nil {
		t.Error("prefix > 32 accepted")
	}
	reverse := pbFieldBytes(1, append(append(pbFieldBytes(1, []byte("CUSTOM")), pbGeoIP([]byte{1, 2, 3, 4}, 24, false)...), pbFieldVarint(3, 1)...))
	if _, err := DecodeGeoIP(reverse); err == nil {
		t.Error("reverse-match geoip group accepted")
	}
	// Invalid geosite regex and unsupported domain type.
	badRegex := pbFieldBytes(1, append(pbFieldBytes(1, []byte("CUSTOM")), pbDomain(1, "(unclosed")...))
	if _, err := DecodeGeosite(badRegex); err == nil {
		t.Error("invalid geosite regex accepted")
	}
	badType := pbFieldBytes(1, append(pbFieldBytes(1, []byte("CUSTOM")), pbDomain(9, "example.com")...))
	if _, err := DecodeGeosite(badType); err == nil {
		t.Error("unsupported geosite type accepted")
	}
}

func TestCompileRejectsUnknownGroup(t *testing.T) {
	raw := []byte(strings.Replace(string(testdata(t, "happ_default.json")), `"geosite:whitelist",`, `"geosite:nope",`, 1))
	_, err := Compile(raw, testdata(t, "geosite_small.dat"), testdata(t, "geoip_small.dat"))
	if err == nil || !strings.Contains(err.Error(), "geosite:nope") {
		t.Fatalf("unknown group error = %v", err)
	}
	rawIP := []byte(strings.Replace(string(testdata(t, "happ_default.json")), `"geoip:direct"`, `"geoip:nope"`, 1))
	if _, err := Compile(rawIP, testdata(t, "geosite_small.dat"), testdata(t, "geoip_small.dat")); err == nil || !strings.Contains(err.Error(), "geoip:nope") {
		t.Fatalf("unknown geoip error = %v", err)
	}
}

func TestValidateHTTPSURL(t *testing.T) {
	for _, good := range []string{
		PresetURL,
		"https://cdn.jsdelivr.net/gh/example/repo@v1/release/geoip.dat",
		"https://example.com:443/profile.json",
		"https://8.8.8.8/dns-query",
		"https://[2606:4700:4700::1111]/dns-query",
	} {
		if err := ValidateHTTPSURL(good); err != nil {
			t.Errorf("ValidateHTTPSURL(%q) = %v", good, err)
		}
	}
	for _, bad := range []string{
		"", "http://example.com/x", "file:///etc/passwd", "ftp://example.com/x",
		"https://user:pass@example.com/x", "https://example.com:8443/x", "https://example.com/x#frag",
		"https://localhost/x", "https://foo.local/x", "https://foo.localhost/x", "https://intranet/x",
		"https://127.0.0.1/x", "https://10.0.0.1/x", "https://172.16.0.1/x", "https://192.168.1.1/x",
		"https://169.254.169.254/latest/meta-data", "https://100.64.0.1/x", "https://[::1]/x",
		"https://[fe80::1]/x", "https://[fc00::1]/x", "https://0.0.0.0/x", "https://[::ffff:127.0.0.1]/x",
	} {
		if err := ValidateHTTPSURL(bad); err == nil {
			t.Errorf("ValidateHTTPSURL(%q) accepted, want rejection", bad)
		}
	}
}

func TestHTTPFetcherRejectsLocalAndUnsafeBeforeNetwork(t *testing.T) {
	f := NewHTTPFetcher()
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	for _, raw := range []string{
		"file:///etc/passwd",
		"http://127.0.0.1:8080/x",
		"https://127.0.0.1/x",
		"https://localhost/x",
		"https://192.168.1.1/x",
	} {
		if _, err := f.Fetch(ctx, raw, MaxProfileBytes); err == nil {
			t.Errorf("Fetch(%q) succeeded, want rejection before network", raw)
		}
	}
	if _, err := safeDialContext(ctx, "tcp", "127.0.0.1:443"); err == nil {
		t.Error("safeDialContext allowed loopback")
	}
	if _, err := safeDialContext(ctx, "tcp", "[::1]:443"); err == nil {
		t.Error("safeDialContext allowed IPv6 loopback")
	}
	req, _ := url.Parse("http://example.com/redirect")
	if err := checkRedirect(&http.Request{URL: req}, nil); err == nil {
		t.Error("redirect to http accepted")
	}
	req2, _ := url.Parse("https://localhost/redirect")
	if err := checkRedirect(&http.Request{URL: req2}, nil); err == nil {
		t.Error("redirect to localhost accepted")
	}
	req3, _ := url.Parse("https://example.com/ok")
	if err := checkRedirect(&http.Request{URL: req3}, nil); err != nil {
		t.Errorf("valid redirect rejected: %v", err)
	}
}

func TestStateFreshnessDue(t *testing.T) {
	t0 := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	state := State{
		Version: StateVersion, Enabled: true, Source: Source{Kind: SourcePreset, Value: PresetURL},
		SnapshotID: "snap-20261228T120000Z-abcdef", AddedAt: t0, LastAttempt: t0, LastSuccess: t0,
	}
	if !state.Fresh(t0.Add(23 * time.Hour)) {
		t.Fatal("23h should be fresh")
	}
	if state.Fresh(t0.Add(24 * time.Hour)) {
		t.Fatal("24h should be stale")
	}
	if state.Due(t0.Add(23*time.Hour + 59*time.Minute)) {
		t.Fatal("not due before 24h")
	}
	if !state.Due(t0.Add(24 * time.Hour)) {
		t.Fatal("due at 24h")
	}
	if got := state.NextRefresh(); !got.Equal(t0.Add(24 * time.Hour)) {
		t.Fatalf("NextRefresh = %v", got)
	}
	failed := state
	failed.LastAttempt = t0.Add(25 * time.Hour)
	failed.LastError = "network down"
	if failed.Due(t0.Add(26 * time.Hour)) {
		t.Fatal("failed attempt should back off to next daily slot")
	}
	if failed.LastSuccess != t0 {
		t.Fatal("failure must not move LastSuccess")
	}
	disabled := state
	disabled.Enabled = false
	if disabled.Fresh(t0) || disabled.Due(t0.Add(48*time.Hour)) {
		t.Fatal("disabled state must not be fresh or due")
	}
	if err := ValidateSnapshotID("../../etc"); err == nil {
		t.Fatal("path traversal snapshot id accepted")
	}
	if err := ValidateSnapshotID(NewSnapshotID(t0)); err != nil {
		t.Fatalf("NewSnapshotID invalid: %v", err)
	}
}
