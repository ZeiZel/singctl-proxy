//go:build integration && singbox

package core

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"singctl/internal/firewall"
	"singctl/internal/protocol"
	"singctl/internal/routing"
	"singctl/internal/singbox"
)

const synthRoutingUUID = "00000000-0000-4000-8000-000000000173"

type synthGroup struct {
	code    string
	entries []string
}

func synthVarint(v uint64) []byte {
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

func synthFieldVarint(num int, v uint64) []byte {
	out := synthVarint(uint64(num<<3 | 0))
	return append(out, synthVarint(v)...)
}

func synthFieldBytes(num int, payload []byte) []byte {
	out := synthVarint(uint64(num<<3 | 2))
	out = append(out, synthVarint(uint64(len(payload)))...)
	return append(out, payload...)
}

func synthGeosite(groups []synthGroup) []byte {
	sorted := append([]synthGroup(nil), groups...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].code < sorted[j].code })
	var out []byte
	for _, group := range sorted {
		var gs []byte
		gs = append(gs, synthFieldBytes(1, []byte(group.code))...)
		for _, domain := range group.entries {
			var dom []byte
			dom = append(dom, synthFieldVarint(1, 2)...) // Domain type: suffix
			dom = append(dom, synthFieldBytes(2, []byte(domain))...)
			gs = append(gs, synthFieldBytes(2, dom)...)
		}
		out = append(out, synthFieldBytes(1, gs)...)
	}
	return out
}

func synthGeoIP(groups []synthGroup) []byte {
	sorted := append([]synthGroup(nil), groups...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].code < sorted[j].code })
	var out []byte
	for _, group := range sorted {
		var gi []byte
		gi = append(gi, synthFieldBytes(1, []byte(group.code))...)
		for _, raw := range group.entries {
			prefix := netip.MustParsePrefix(raw)
			addr := prefix.Addr()
			if addr.Is4() {
				b := addr.As4()
				var cidr []byte
				cidr = append(cidr, synthFieldBytes(1, b[:])...)
				cidr = append(cidr, synthFieldVarint(2, uint64(prefix.Bits()))...)
				gi = append(gi, synthFieldBytes(2, cidr)...)
			} else {
				b := addr.As16()
				var cidr []byte
				cidr = append(cidr, synthFieldBytes(1, b[:])...)
				cidr = append(cidr, synthFieldVarint(2, uint64(prefix.Bits()))...)
				gi = append(gi, synthFieldBytes(2, cidr)...)
			}
		}
		out = append(out, synthFieldBytes(1, gi)...)
	}
	return out
}

func synthPort(t *testing.T, rawURL string) int {
	t.Helper()
	u, err := url.Parse(rawURL)
	if err != nil {
		t.Fatal(err)
	}
	port, err := strconv.Atoi(u.Port())
	if err != nil {
		t.Fatal(err)
	}
	return port
}

// synthSOCKSDial performs a minimal SOCKS5 CONNECT (no auth) to host:port.
func synthSOCKSDial(socksAddr, host string, port int, timeout time.Duration) (net.Conn, error) {
	conn, err := net.DialTimeout("tcp", socksAddr, timeout)
	if err != nil {
		return nil, err
	}
	_ = conn.SetDeadline(time.Now().Add(timeout))
	fail := func(err error) (net.Conn, error) {
		_ = conn.Close()
		return nil, err
	}
	if _, err := conn.Write([]byte{0x05, 0x01, 0x00}); err != nil {
		return fail(err)
	}
	reply := make([]byte, 2)
	if _, err := io.ReadFull(conn, reply); err != nil {
		return fail(err)
	}
	if reply[0] != 0x05 || reply[1] != 0x00 {
		return fail(fmt.Errorf("socks auth reply %x", reply))
	}
	req := []byte{0x05, 0x01, 0x00}
	if ip := net.ParseIP(host); ip != nil {
		if ip4 := ip.To4(); ip4 != nil {
			req = append(req, 0x01)
			req = append(req, ip4...)
		} else {
			req = append(req, 0x04)
			req = append(req, ip.To16()...)
		}
	} else {
		if len(host) > 255 {
			return fail(fmt.Errorf("host too long"))
		}
		req = append(req, 0x03, byte(len(host)))
		req = append(req, []byte(host)...)
	}
	req = append(req, byte(port>>8), byte(port))
	if _, err := conn.Write(req); err != nil {
		return fail(err)
	}
	head := make([]byte, 4)
	if _, err := io.ReadFull(conn, head); err != nil {
		return fail(err)
	}
	if head[0] != 0x05 || head[1] != 0x00 {
		return fail(fmt.Errorf("socks connect reply %x", head))
	}
	switch head[3] {
	case 0x01:
		if _, err := io.ReadFull(conn, make([]byte, 4+2)); err != nil {
			return fail(err)
		}
	case 0x04:
		if _, err := io.ReadFull(conn, make([]byte, 16+2)); err != nil {
			return fail(err)
		}
	case 0x03:
		length := make([]byte, 1)
		if _, err := io.ReadFull(conn, length); err != nil {
			return fail(err)
		}
		if _, err := io.ReadFull(conn, make([]byte, int(length[0])+2)); err != nil {
			return fail(err)
		}
	default:
		return fail(fmt.Errorf("socks unknown atyp %d", head[3]))
	}
	return conn, nil
}

func synthHTTPViaSOCKS(socksAddr, host string, port int, timeout time.Duration) (int, string, error) {
	conn, err := synthSOCKSDial(socksAddr, host, port, timeout)
	if err != nil {
		return 0, "", err
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(timeout))
	req := fmt.Sprintf("GET / HTTP/1.1\r\nHost: %s\r\nConnection: close\r\n\r\n", host)
	if _, err := io.WriteString(conn, req); err != nil {
		return 0, "", err
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), &http.Request{Method: http.MethodGet})
	if err != nil {
		return 0, "", err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 4096))
	if err != nil {
		return resp.StatusCode, "", err
	}
	return resp.StatusCode, string(body), nil
}

// TestRoutingRuntimeIntegration_SyntheticLoopback starts the real embedded
// sing-box proxy with a synthetic Happ routing profile, custom protobuf
// geodata, DNS pins and firewall, using only loopback servers and reserved
// TEST-NET addresses. It verifies block/proxy/direct/IPIfNonMatch/pin routes
// with real traffic, and validates the VPN forwarder config with the same
// routing policy.
func TestRoutingRuntimeIntegration_SyntheticLoopback(t *testing.T) {
	ctx := context.Background()

	profileJSON := []byte(`{
  "Name": "SyntheticLoopback",
  "GlobalProxy": "true",
  "Geoipurl": "https://example.com/geoip.dat",
  "Geositeurl": "https://example.com/geosite.dat",
  "DnsHosts": {
    "direct.test": "127.0.0.1",
    "proxy.test": "127.0.0.1",
    "blocked-profile.test": "127.0.0.1",
    "blocked-fw.test": "127.0.0.1",
    "pinned.test": "127.0.0.1"
  },
  "RouteOrder": "block-proxy-direct",
  "DirectSites": ["geosite:direct-sites"],
  "DirectIp": ["geoip:direct-ip"],
  "ProxySites": ["geosite:proxy-sites"],
  "BlockSites": ["geosite:block-sites"],
  "BlockIp": ["geoip:block-ip"],
  "DomainStrategy": "IPIfNonMatch",
  "FakeDNS": "false"
}`)
	geosite := synthGeosite([]synthGroup{
		{code: "direct-sites", entries: []string{"direct.test", "blocked-fw.test"}},
		{code: "proxy-sites", entries: []string{"proxy.test"}},
		{code: "block-sites", entries: []string{"blocked-profile.test"}},
	})
	geoip := synthGeoIP([]synthGroup{
		{code: "direct-ip", entries: []string{"127.0.0.0/8"}},
		{code: "block-ip", entries: []string{"192.0.2.0/24"}},
	})
	snap, err := routing.Compile(profileJSON, geosite, geoip)
	if err != nil {
		t.Fatalf("compile synthetic profile: %v", err)
	}
	rulesetDir := t.TempDir()
	for _, def := range snap.Compiled.RuleSets {
		if err := os.WriteFile(filepath.Join(rulesetDir, def.File), snap.RuleSetFiles[def.File], 0o600); err != nil {
			t.Fatal(err)
		}
	}
	snap.Compiled.RuleSetDir = rulesetDir

	var directHits, proxyHits, blockedHits atomic.Int32
	directServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		directHits.Add(1)
		_, _ = io.WriteString(w, "DIRECT-OK")
	}))
	defer directServer.Close()
	proxyTarget := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		proxyHits.Add(1)
		_, _ = io.WriteString(w, "PROXY-OK")
	}))
	defer proxyTarget.Close()
	blockedServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		blockedHits.Add(1)
		_, _ = io.WriteString(w, "BLOCKED-LEAK")
	}))
	defer blockedServer.Close()

	// Local synthetic VLESS server on loopback only. Its direct outbound
	// resolves proxy.test through a local hosts DNS server, so no real remote
	// or system DNS is involved.
	vlessPort := freePort(t)
	vlessServerConfig := fmt.Sprintf(`{
  "log": {"level": "warn"},
  "dns": {"servers": [{"type": "hosts", "tag": "server-hosts", "predefined": {"proxy.test": ["127.0.0.1"]}}]},
  "inbounds": [{"type": "vless", "tag": "synthetic-vless-in", "listen": "127.0.0.1", "listen_port": %d, "users": [{"name": "synthetic", "uuid": "%s"}]}],
  "outbounds": [{"type": "direct", "tag": "direct", "domain_resolver": "server-hosts"}]
}`, vlessPort, synthRoutingUUID)
	vlessCore, err := newBoxCore(ctx, "synthetic-vless-server", []byte(vlessServerConfig))
	if err != nil {
		t.Fatalf("construct local synthetic VLESS server: %v", err)
	}
	if err := vlessCore.Start(ctx); err != nil {
		t.Fatalf("start local synthetic VLESS server: %v", err)
	}
	defer vlessCore.Close()

	clientProfile, err := integrationReg.Parse(fmt.Sprintf(
		"vless://%s@127.0.0.1:%d?type=tcp&security=none#synthetic-local", synthRoutingUUID, vlessPort))
	if err != nil {
		t.Fatalf("parse synthetic local profile: %v", err)
	}
	ports := singbox.Ports{Socks: freePort(t), HTTP: freePort(t)}
	fw := []firewall.Rule{{ID: "fw-synthetic", Action: firewall.ActionBlock, Domain: "blocked-fw.test"}}
	proxyCfg, err := singbox.GenerateProxyConfigOpts(integrationReg, []protocol.Profile{clientProfile}, singbox.ProxyOpts{
		Ports:    ports,
		Routing:  &snap.Compiled,
		Firewall: fw,
	})
	if err != nil {
		t.Fatalf("generate proxy config: %v", err)
	}
	proxyJSON, err := singbox.MarshalIndented(proxyCfg)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(proxyJSON), `"type": "block"`) ||
		!strings.Contains(string(proxyJSON), `"override_address": "127.0.0.1"`) {
		t.Fatalf("proxy config missing real block/pin shape:\n%s", proxyJSON)
	}
	clientCore, err := newBoxCore(ctx, "proxy", proxyJSON)
	if err != nil {
		t.Fatalf("construct real proxy engine: %v", err)
	}
	if err := clientCore.Start(ctx); err != nil {
		t.Fatalf("start real proxy engine: %v", err)
	}
	defer clientCore.Close()

	socksAddr := fmt.Sprintf("127.0.0.1:%d", ports.Socks)
	directPort := synthPort(t, directServer.URL)
	proxyPort := synthPort(t, proxyTarget.URL)
	blockedPort := synthPort(t, blockedServer.URL)

	// 1) Proxy domain rule → real VLESS outbound → loopback VLESS server → target.
	status, body, err := synthHTTPViaSOCKS(socksAddr, "proxy.test", proxyPort, 5*time.Second)
	if err != nil || status != http.StatusOK || body != "PROXY-OK" {
		t.Fatalf("proxy.test via SOCKS = (%d,%q,%v), want 200 PROXY-OK", status, body, err)
	}
	if proxyHits.Load() != 1 || directHits.Load() != 0 {
		t.Fatalf("proxy route hits: proxy=%d direct=%d", proxyHits.Load(), directHits.Load())
	}

	// 2) Direct domain rule → real direct outbound to pinned loopback target.
	status, body, err = synthHTTPViaSOCKS(socksAddr, "direct.test", directPort, 5*time.Second)
	if err != nil || status != http.StatusOK || body != "DIRECT-OK" {
		t.Fatalf("direct.test via SOCKS = (%d,%q,%v), want 200 DIRECT-OK", status, body, err)
	}
	if directHits.Load() != 1 {
		t.Fatalf("direct route hits = %d, want 1", directHits.Load())
	}

	// 3) DnsHosts pin + IPIfNonMatch IP rule: pinned.test has no domain route;
	// the pre-resolved pin rule rewrites it to 127.0.0.1 and DirectIp matches.
	status, body, err = synthHTTPViaSOCKS(socksAddr, "pinned.test", directPort, 5*time.Second)
	if err != nil || status != http.StatusOK || body != "DIRECT-OK" {
		t.Fatalf("pinned.test via SOCKS = (%d,%q,%v), want 200 DIRECT-OK via DnsHosts pin", status, body, err)
	}
	if directHits.Load() != 2 {
		t.Fatalf("direct route hits after pinned.test = %d, want 2", directHits.Load())
	}

	// 4) Profile block domain must hit the real block outbound and never reach
	// the pinned loopback server.
	if _, _, err := synthHTTPViaSOCKS(socksAddr, "blocked-profile.test", blockedPort, 3*time.Second); err == nil {
		t.Fatal("blocked-profile.test unexpectedly succeeded")
	}
	// 5) Local firewall block domain must beat profile DIRECT and never reach
	// the pinned loopback server either.
	if _, _, err := synthHTTPViaSOCKS(socksAddr, "blocked-fw.test", blockedPort, 3*time.Second); err == nil {
		t.Fatal("blocked-fw.test unexpectedly succeeded")
	}
	// 6) GeoIP block CIDR (reserved TEST-NET, no real remote) uses the real
	// block outbound and fails immediately.
	start := time.Now()
	if _, _, err := synthHTTPViaSOCKS(socksAddr, "192.0.2.1", 80, 3*time.Second); err == nil {
		t.Fatal("192.0.2.1 unexpectedly succeeded")
	}
	if elapsed := time.Since(start); elapsed > 2*time.Second {
		t.Fatalf("block IP rejection took too long: %v", elapsed)
	}
	if got := blockedHits.Load(); got != 0 {
		t.Fatalf("blocked loopback server received %d hits, want 0", got)
	}

	// Forwarder config with the same routing+firewall must be valid for the
	// real embedded engine (construct/validate, no TUN start required here).
	fwdCfg, err := singbox.GenerateForwarderConfigOpts(integrationReg, []protocol.Profile{clientProfile}, singbox.ForwarderOpts{
		Routing:  &snap.Compiled,
		Firewall: fw,
	})
	if err != nil {
		t.Fatalf("generate forwarder config: %v", err)
	}
	fwdJSON, err := singbox.MarshalIndented(fwdCfg)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		`"final": "socks-out"`, `"type": "block"`, `"routing-hosts"`, `"override_address": "127.0.0.1"`,
		`"geosite-block-sites"`, `"geoip-block-ip"`, `"action": "resolve"`,
	} {
		if !strings.Contains(string(fwdJSON), want) {
			t.Errorf("forwarder config missing %q\n%s", want, fwdJSON)
		}
	}
	decodeOptions(t, fwdJSON)
}
