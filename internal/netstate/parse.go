package netstate

import (
	"bufio"
	"bytes"
	"net"
	"regexp"
	"sort"
	"strings"

	"singctl/internal/types"
)

var (
	ifaceHeaderRe = regexp.MustCompile(`^(\w+): flags=\w+<([^>]*)>`)
	inetRe        = regexp.MustCompile(`^\s+inet (\d{1,3}(?:\.\d{1,3}){3})\b`)
)

// ParseIfconfig parses `ifconfig` output into per-interface state.
func ParseIfconfig(out []byte) []IfaceInfo {
	var ifaces []IfaceInfo
	var cur *IfaceInfo
	sc := bufio.NewScanner(bytes.NewReader(out))
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	for sc.Scan() {
		line := sc.Text()
		if m := ifaceHeaderRe.FindStringSubmatch(line); m != nil {
			if cur != nil {
				ifaces = append(ifaces, *cur)
			}
			flags := strings.Split(m[2], ",")
			cur = &IfaceInfo{
				Name:         m[1],
				Up:           contains(flags, "UP"),
				PointToPoint: contains(flags, "POINTOPOINT"),
				NoARP:        contains(flags, "NOARP"),
			}
			continue
		}
		if cur == nil {
			continue
		}
		if m := inetRe.FindStringSubmatch(line); m != nil {
			cur.IPv4 = append(cur.IPv4, m[1])
			continue
		}
		fields := strings.Fields(line)
		if len(fields) >= 2 && fields[0] == "inet6" {
			addr := strings.SplitN(fields[1], "%", 2)[0]
			if ip := net.ParseIP(addr); ip != nil && ip.To16() != nil {
				cur.IPv6 = append(cur.IPv6, ip.String())
			}
		}
	}
	if cur != nil {
		ifaces = append(ifaces, *cur)
	}
	return ifaces
}

// ParseRouteGetDefault returns the interface named by `route -n get default`
// (the actually-selected default route), or "" if none.
func ParseRouteGetDefault(out []byte) string {
	sc := bufio.NewScanner(bytes.NewReader(out))
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if rest, ok := strings.CutPrefix(line, "interface:"); ok {
			return strings.TrimSpace(rest)
		}
	}
	return ""
}

// ParseNetstatDefaults returns the "default" rows from `netstat -rn -f inet`.
func ParseNetstatDefaults(out []byte) []RouteRow {
	var rows []RouteRow
	sc := bufio.NewScanner(bytes.NewReader(out))
	for sc.Scan() {
		fields := strings.Fields(sc.Text())
		if len(fields) < 4 || fields[0] != "default" {
			continue
		}
		gw := fields[1]
		rows = append(rows, RouteRow{
			Gateway:     gw,
			Iface:       fields[3],
			IsIPGateway: net.ParseIP(gw) != nil,
		})
	}
	return rows
}

// A pair of unscoped /1 routes takes precedence over /0 without replacing
// the physical default. Require both halves on the same interface; a single
// corporate subnet or a scoped route is not a full tunnel.
func splitDefaultInterface(halves map[string]uint8, fallback string) string {
	var names []string
	for name, bits := range halves {
		if bits == 3 {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	if len(names) > 0 {
		return names[0]
	}
	return fallback
}

func netstatEffectiveDefault(out []byte, fallback string) string {
	halves := make(map[string]uint8)
	sc := bufio.NewScanner(bytes.NewReader(out))
	for sc.Scan() {
		fields := strings.Fields(sc.Text())
		if len(fields) < 4 || strings.Contains(fields[2], "I") || !strings.Contains(fields[2], "U") {
			continue
		}
		switch fields[0] {
		case "0/1", "0.0.0.0/1":
			halves[fields[3]] |= 1
		case "128.0/1", "128.0.0.0/1":
			halves[fields[3]] |= 2
		}
	}
	return splitDefaultInterface(halves, fallback)
}

// isTunnelName reports whether an interface name is a tunnel device.
func isTunnelName(name string) bool {
	for _, p := range []string{"utun", "ppp", "ipsec", "tun"} {
		if strings.HasPrefix(name, p) {
			return true
		}
	}
	return false
}

// isOurTunnelAddr matches our exact forwarder/blocker TUN address. For a
// prefix like "198.18.0." only the .1 endpoint that sing-box assigns is ours;
// foreign interfaces that happen to use another address in the benchmark
// range (e.g. 198.18.0.2 from another VPN/TUN) must not be classified as ours.
func isOurTunnelAddr(ip, ourAddrPrefix string) bool {
	if ourAddrPrefix == "" {
		return false
	}
	if strings.HasSuffix(ourAddrPrefix, ".") {
		return ip == ourAddrPrefix+"1"
	}
	return ip == ourAddrPrefix
}

// isNumericUtunName reports whether name is a macOS utun device name with a
// purely numeric suffix (utun0, utun7, ...). Names like "utun" or "utunfoo"
// are not unambiguous app-owned tunnel devices.
func isNumericUtunName(name string) bool {
	if !strings.HasPrefix(name, "utun") || len(name) == len("utun") {
		return false
	}
	for _, r := range name[len("utun"):] {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// AppOwnedTunDevices returns at most one numeric utun interface that
// unambiguously carries BOTH the exact configured IPv4 and exact configured
// IPv6 addresses. It is intentionally conservative for destructive crash
// cleanup:
//   - a tunnel sharing only a prefix (e.g. 198.18.0.2) is not ours;
//   - exact IPv4 without matching IPv6 corroboration is not enough;
//   - conflicting partial matches or multiple exact matches are ambiguous;
//   - non-numeric utun names are never selected.
//
// On any missing/conflicting/ambiguous evidence it returns nil (skip cleanup).
func canonicalIPString(s string) string {
	s = strings.TrimSpace(s)
	if i := strings.IndexByte(s, '/'); i >= 0 {
		s = s[:i]
	}
	if i := strings.IndexByte(s, '%'); i >= 0 {
		s = s[:i]
	}
	if ip := net.ParseIP(s); ip != nil {
		return ip.String()
	}
	return s
}

func containsCanonicalIP(addrs []string, want string) bool {
	for _, addr := range addrs {
		if canonicalIPString(addr) == want {
			return true
		}
	}
	return false
}

func AppOwnedTunDevices(ifaces []IfaceInfo, exactIPv4, exactIPv6 string) []string {
	if exactIPv4 == "" || exactIPv6 == "" {
		return nil
	}
	wantIPv4 := canonicalIPString(exactIPv4)
	wantIPv6 := canonicalIPString(exactIPv6)
	if wantIPv4 == "" || wantIPv6 == "" {
		return nil
	}
	var matches []string
	conflict := false
	for _, in := range ifaces {
		v4 := containsCanonicalIP(in.IPv4, wantIPv4)
		v6 := containsCanonicalIP(in.IPv6, wantIPv6)
		if !v4 && !v6 {
			continue
		}
		if !isNumericUtunName(in.Name) || v4 != v6 {
			conflict = true
			continue
		}
		matches = append(matches, in.Name)
	}
	if conflict || len(matches) != 1 {
		return nil
	}
	return matches
}

// classifyTunnels turns parsed interfaces into TunnelIface records, marking ours
// (the exact ourAddrPrefix address, e.g. "198.18.0.1") and which owns the
// default route. Foreign tunnels never become ours merely by sharing a prefix.
func classifyTunnels(ifaces []IfaceInfo, defaultIface, ourAddrPrefix string) []types.TunnelIface {
	var tuns []types.TunnelIface
	for _, in := range ifaces {
		if !isTunnelName(in.Name) {
			continue
		}
		t := types.TunnelIface{
			Name:        in.Name,
			HasIPv4:     len(in.IPv4) > 0,
			NoARP:       in.NoARP,
			OwnsDefault: in.Name == defaultIface,
		}
		for _, ip := range in.IPv4 {
			if isOurTunnelAddr(ip, ourAddrPrefix) {
				t.IsOurs = true
			}
		}
		tuns = append(tuns, t)
	}
	return tuns
}

// pickPhysical returns the physical egress interface: the first default row with
// an IP gateway that is not a tunnel (falls back to any IP-gateway default).
func pickPhysical(rows []RouteRow) string {
	for _, r := range rows {
		if r.IsIPGateway && !isTunnelName(r.Iface) {
			return r.Iface
		}
	}
	for _, r := range rows {
		if r.IsIPGateway {
			return r.Iface
		}
	}
	return ""
}

func contains(ss []string, want string) bool {
	for _, s := range ss {
		if s == want {
			return true
		}
	}
	return false
}
