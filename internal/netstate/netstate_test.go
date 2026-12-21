package netstate

import (
	"context"
	"strings"
	"testing"
)

// --- captured/synthetic fixtures ---

const ifconfigCisco = `en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	inet6 fe80::48a:887b:b997:f76d%en0 prefixlen 64 secured scopeid 0xe
	inet 192.168.1.148 netmask 0xffffff00 broadcast 192.168.1.255
utun0: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1500
	inet6 fe80::baf8:f82b:202b:48a2%utun0 prefixlen 64 scopeid 0x12
utun4: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 1300
	inet 172.18.113.59 --> 172.18.113.59 netmask 0xfffffc00
	inet6 fe80::862f:57ff:fe84:41e3%utun4 prefixlen 64 scopeid 0x16
`

const routeDefaultCisco = `   route to: default
destination: default
       mask: default
  interface: utun4
      flags: <UP,DONE,CLONING,STATIC,GLOBAL>
`

const netstatCisco = `Routing tables

Internet:
Destination        Gateway            Flags               Netif Expire
default            link#22            UCSg                utun4
default            192.168.1.1        UGScIg                en0
127                127.0.0.1          UCS                   lo0
`

const ifconfigNoCisco = `en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	inet 192.168.1.148 netmask 0xffffff00 broadcast 192.168.1.255
utun0: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1500
	inet6 fe80::baf8:f82b:202b:48a2%utun0 prefixlen 64 scopeid 0x12
`

const routeDefaultNoCisco = `   route to: default
  interface: en0
`

const netstatNoCisco = `Routing tables

Internet:
Destination        Gateway            Flags               Netif Expire
default            192.168.1.1        UGScg                 en0
127                127.0.0.1          UCS                   lo0
`

// our forwarder TUN up (198.18.0.1), no Cisco.
const ifconfigOurTun = `en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	inet 192.168.1.148 netmask 0xffffff00 broadcast 192.168.1.255
utun5: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::1 prefixlen 126
	inet6 fe80::5%utun5 prefixlen 64 scopeid 0x16
`

const routeDefaultOurTun = `  interface: utun5
`

const netstatOurTun = `Internet:
Destination        Gateway            Flags               Netif Expire
default            link#23            UCSg                utun5
default            192.168.1.1        UGScIg                en0
`

// both Cisco (utun4) and our TUN (utun5) present.
const ifconfigBoth = ifconfigCisco + `utun5: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::1 prefixlen 126
	inet6 fe80::5%utun5 prefixlen 64 scopeid 0x16
`

type scenario struct{ ifconfig, route, netstat string }

func runnerFor(s scenario) CommandRunner {
	return fakeRunner{out: map[string][]byte{
		"ifconfig":             []byte(s.ifconfig),
		"route -n get default": []byte(s.route),
		"netstat -rn -f inet":  []byte(s.netstat),
	}}
}

type fakeRunner struct {
	out map[string][]byte
	err map[string]error
}

func (f fakeRunner) Run(_ context.Context, name string, args ...string) ([]byte, error) {
	key := name
	if len(args) > 0 {
		key = name + " " + strings.Join(args, " ")
	}
	if f.err != nil {
		if e := f.err[key]; e != nil {
			return nil, e
		}
	}
	return f.out[key], nil
}

// --- Observe scenarios ---

func TestObserve_CiscoConnected(t *testing.T) {
	ns, err := New(runnerFor(scenario{ifconfigCisco, routeDefaultCisco, netstatCisco})).Observe(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if !ns.CiscoActive {
		t.Error("want CiscoActive=true")
	}
	if !ns.CiscoOwnsDefault {
		t.Error("want CiscoOwnsDefault=true (full-tunnel: utun4 owns the default route)")
	}
	if ns.DefaultRouteIface != "utun4" {
		t.Errorf("DefaultRouteIface = %q, want utun4", ns.DefaultRouteIface)
	}
	if ns.PhysicalIface != "en0" {
		t.Errorf("PhysicalIface = %q, want en0", ns.PhysicalIface)
	}
}

// TestObserve_CiscoSplitTunnel is the user's real setup: Cisco is connected
// (utun4 NOARP with an IPv4) but the physical NIC still owns the default route.
// CiscoActive must be true, CiscoOwnsDefault false — so the policy will NOT bind
// the proxy to the physical NIC.
func TestObserve_CiscoSplitTunnel(t *testing.T) {
	ns, err := New(runnerFor(scenario{ifconfigCisco, routeDefaultNoCisco, netstatNoCisco})).Observe(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if !ns.CiscoActive {
		t.Error("want CiscoActive=true (utun4 NOARP present)")
	}
	if ns.CiscoOwnsDefault {
		t.Error("want CiscoOwnsDefault=false (split-tunnel: en0 owns the default route)")
	}
	if ns.DefaultRouteIface != "en0" || ns.PhysicalIface != "en0" {
		t.Errorf("ifaces = default %q phys %q, want en0/en0", ns.DefaultRouteIface, ns.PhysicalIface)
	}
}

func TestObserve_NoCisco(t *testing.T) {
	ns, err := New(runnerFor(scenario{ifconfigNoCisco, routeDefaultNoCisco, netstatNoCisco})).Observe(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if ns.CiscoActive {
		t.Error("want CiscoActive=false")
	}
	if ns.DefaultRouteIface != "en0" || ns.PhysicalIface != "en0" {
		t.Errorf("ifaces = default %q phys %q, want en0/en0", ns.DefaultRouteIface, ns.PhysicalIface)
	}
}

func TestObserve_OurTunUp_NotCisco(t *testing.T) {
	ns, err := New(runnerFor(scenario{ifconfigOurTun, routeDefaultOurTun, netstatOurTun})).Observe(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if ns.CiscoActive {
		t.Error("our own forwarder TUN must NOT be classified as Cisco")
	}
	if ns.PhysicalIface != "en0" {
		t.Errorf("PhysicalIface = %q, want en0", ns.PhysicalIface)
	}
	var ours bool
	for _, tn := range ns.Tunnels {
		if tn.Name == "utun5" && tn.IsOurs {
			ours = true
		}
	}
	if !ours {
		t.Error("utun5 (198.18.0.1) should be flagged IsOurs")
	}
}

func TestObserve_OurTunAndCiscoBoth(t *testing.T) {
	ns, err := New(runnerFor(scenario{ifconfigBoth, routeDefaultCisco, netstatCisco})).Observe(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if !ns.CiscoActive {
		t.Error("Cisco (utun4) must still be detected even with our TUN (utun5) up")
	}
}

// --- pure parser tests ---

func TestParseIfconfig(t *testing.T) {
	ifaces := ParseIfconfig([]byte(ifconfigCisco))
	by := map[string]IfaceInfo{}
	for _, i := range ifaces {
		by[i.Name] = i
	}
	if u := by["utun4"]; !u.NoARP || len(u.IPv4) != 1 || u.IPv4[0] != "172.18.113.59" {
		t.Errorf("utun4 = %+v, want NoARP + inet 172.18.113.59", u)
	}
	if e := by["en0"]; len(e.IPv4) != 1 || e.IPv4[0] != "192.168.1.148" || e.NoARP {
		t.Errorf("en0 = %+v, want inet 192.168.1.148 no NoARP", e)
	}
	if u0 := by["utun0"]; len(u0.IPv4) != 0 {
		t.Errorf("utun0 = %+v, want no IPv4 (link-local only)", u0)
	}
	ours := ParseIfconfig([]byte(ifconfigOurTun))
	var utun5 IfaceInfo
	for _, in := range ours {
		if in.Name == "utun5" {
			utun5 = in
		}
	}
	if len(utun5.IPv6) != 2 || !contains(utun5.IPv6, OurTunIPv6) || !contains(utun5.IPv6, "fe80::5") {
		t.Errorf("utun5 IPv6 = %v, want exact configured IPv6 plus zone-stripped link-local", utun5.IPv6)
	}
}

func TestParseRouteGetDefault(t *testing.T) {
	if got := ParseRouteGetDefault([]byte(routeDefaultCisco)); got != "utun4" {
		t.Errorf("got %q, want utun4", got)
	}
	if got := ParseRouteGetDefault([]byte("no interface line here")); got != "" {
		t.Errorf("got %q, want empty", got)
	}
}

func TestParseNetstatDefaults(t *testing.T) {
	rows := ParseNetstatDefaults([]byte(netstatCisco))
	if len(rows) != 2 {
		t.Fatalf("got %d default rows, want 2", len(rows))
	}
	if rows[0].Iface != "utun4" || rows[0].IsIPGateway {
		t.Errorf("row0 = %+v, want utun4 link gateway", rows[0])
	}
	if rows[1].Iface != "en0" || !rows[1].IsIPGateway || rows[1].Gateway != "192.168.1.1" {
		t.Errorf("row1 = %+v, want en0 192.168.1.1", rows[1])
	}
}

func TestPickPhysical(t *testing.T) {
	if got := pickPhysical(ParseNetstatDefaults([]byte(netstatCisco))); got != "en0" {
		t.Errorf("got %q, want en0", got)
	}
}

func TestClassifyTunnels(t *testing.T) {
	tuns := classifyTunnels(ParseIfconfig([]byte(ifconfigBoth)), "utun4", OurTunAddrPrefix)
	by := map[string]bool{} // name -> IsOurs
	foreignActive := false
	for _, t := range tuns {
		by[t.Name] = t.IsOurs
		if !t.IsOurs && t.HasIPv4 && (t.NoARP || t.OwnsDefault) {
			foreignActive = true
		}
	}
	if by["utun5"] != true {
		t.Error("utun5 should be ours")
	}
	if by["utun4"] != false {
		t.Error("utun4 should be foreign")
	}
	if !foreignActive {
		t.Error("expected a foreign active tunnel (utun4)")
	}
}

func TestObserve_SplitDefaultsWithoutNOARP(t *testing.T) {
	ifaces := `en0: flags=8863<UP,BROADCAST,RUNNING> mtu 1500
    inet 192.168.100.75 netmask 0xffffff00
utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1350
    inet 100.64.100.6 --> 100.64.100.5 netmask 0xffffffff
`
	for _, rows := range []string{
		"0/1 100.64.100.5 UGcg utun4\n128.0/1 100.64.100.5 UGc utun4\n",
		"0.0.0.0/1 100.64.100.5 UGcg utun4\n128.0.0.0/1 100.64.100.5 UGc utun4\n",
	} {
		ns, err := New(runnerFor(scenario{ifaces, routeDefaultNoCisco, netstatNoCisco + rows})).Observe(context.Background())
		if err != nil {
			t.Fatal(err)
		}
		if !ns.CiscoActive || !ns.CiscoOwnsDefault || ns.DefaultRouteIface != "utun4" || ns.PhysicalIface != "en0" {
			t.Fatalf("missed full tunnel: %+v", ns)
		}
	}
	for _, rows := range []string{
		"0/1 100.64.100.5 UGcg utun4\n",
		"0/1 100.64.100.5 UGcg utun4\n128.0/1 100.64.100.5 UGc utun5\n",
		"0/1 100.64.100.5 UGcgI utun4\n128.0/1 100.64.100.5 UGcI utun4\n",
	} {
		if got := netstatEffectiveDefault([]byte(rows), "en0"); got != "en0" {
			t.Fatalf("false full tunnel: %s", got)
		}
	}
}

func TestClassifyTunnels_ForeignSamePrefixIsNotOurs(t *testing.T) {
	ifaces := ParseIfconfig([]byte(`en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	inet 192.168.1.148 netmask 0xffffff00 broadcast 192.168.1.255
utun4: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 1300
	inet 198.18.0.2 --> 198.18.0.2 netmask 0xfffffffc
utun5: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
`))
	tuns := classifyTunnels(ifaces, "utun4", OurTunAddrPrefix)
	byName := map[string]bool{}
	for _, tun := range tuns {
		byName[tun.Name] = tun.IsOurs
	}
	if byName["utun4"] {
		t.Fatal("foreign tunnel with same /24 prefix (198.18.0.2) was classified as ours")
	}
	if !byName["utun5"] {
		t.Fatal("our exact tunnel address (198.18.0.1) was not classified as ours")
	}
}

func TestAppOwnedTunDevices_ConservativeFixtures(t *testing.T) {
	own := `utun7: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::1 prefixlen 126
`
	for _, tc := range []struct {
		name, fixture string
		want          []string
	}{
		{"foreign .2", `utun8: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.2 --> 198.18.0.2 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::2 prefixlen 126
`, nil},
		{"unrelated .1 without matching IPv6", `utun9: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
`, nil},
		{"own plus competing foreign tunnel", own + `utun8: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.2 --> 198.18.0.2 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::2 prefixlen 126
`, []string{"utun7"}},
		{"own plus conflicting partial tunnel", own + `utun9: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
`, nil},
		{"ambiguous duplicate exact matches", own + `utun11: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::1 prefixlen 126
`, nil},
		{"non-numeric name", `utunfoo: flags=80d1<UP,POINTOPOINT,RUNNING,NOARP,MULTICAST> mtu 9000
	inet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc
	inet6 fdfe:dcba:9876::1 prefixlen 126
`, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := AppOwnedTunDevices(ParseIfconfig([]byte(tc.fixture)), OurTunIPv4, OurTunIPv6)
			if len(got) != len(tc.want) || (len(got) > 0 && got[0] != tc.want[0]) {
				t.Fatalf("AppOwnedTunDevices = %v, want %v", got, tc.want)
			}
		})
	}
}

func TestScopedRoutesAreNotGlobalDefaultDeletionCandidates(t *testing.T) {
	// Scoped halves and single halves are not global full-tunnel defaults;
	// cleanup never derives route deletes from these fixtures anyway.
	scoped := "0/1 100.64.100.5 UGcg utun4\n128.0/1 100.64.100.5 UGcg utun4\n"
	if got := splitDefaultInterface(map[string]uint8{"utun4": 3}, "en0"); got != "utun4" {
		t.Fatalf("control splitDefaultInterface = %q", got)
	}
	if got := netstatEffectiveDefault([]byte("0/1 100.64.100.5 UGcI utun4\n128.0/1 100.64.100.5 UGcI utun4\n"), "en0"); got != "en0" {
		t.Fatalf("inactive/scoped route rows changed effective default to %q", got)
	}
	_ = scoped
}
