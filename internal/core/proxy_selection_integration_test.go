//go:build integration && singbox

package core

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"strconv"
	"testing"
	"time"

	"golang.org/x/net/proxy"

	"singctl/internal/clashapi"
	"singctl/internal/singbox"
)

// This is a fully loopback REAL sing-box integration test for durable proxy
// selection and stale-session retirement:
//   - two fake VLESS servers on 127.0.0.1, each routing a fictitious public
//     destination (203.0.113.10:80 / :5353) to its own local HTTP/UDP target;
//   - a real generated proxy instance (socks/http inbounds + local Clash API,
//     no TUN, no system route changes) pinned to proxy-0;
//   - traffic initially reaches target A, then the selector is switched live
//     via PUT /proxies/proxy to proxy-1;
//   - the old established session must be retired (never keeps reaching A)
//     and new TCP/UDP traffic must reach target B, including when the selector
//     group is pinned (no urltest ping fallback).
func TestProxySelection_PinnedTrafficCutsOverAndRetiresOldSessions(t *testing.T) {
	fakePortA := freePort(t)
	fakePortB := freePort(t)
	httpTargetA, udpTargetA := startLabelTargets(t, "A")
	httpTargetB, udpTargetB := startLabelTargets(t, "B")
	httpTargetDirect, _ := startLabelTargets(t, "D")

	startFakeVLESSProxy(t, "fakeA", fakePortA, httpTargetA, udpTargetA)
	startFakeVLESSProxy(t, "fakeB", fakePortB, httpTargetB, udpTargetB)

	const uuid = "4ce58870-27d3-489b-87a0-3109db4fb919"
	rawA := fmt.Sprintf("vless://%s@127.0.0.1:%d#A", uuid, fakePortA)
	rawB := fmt.Sprintf("vless://%s@127.0.0.1:%d#B", uuid, fakePortB)
	profiles, err := integrationReg.ParseAll([]string{rawA, rawB})
	if err != nil {
		t.Fatalf("parse fake profiles: %v", err)
	}
	ports := singbox.Ports{Socks: freePort(t), HTTP: freePort(t)}
	clashPort := freePort(t)
	clashSecret := "selection-test-secret"
	cfg, err := singbox.GenerateProxyConfigOpts(integrationReg, profiles, singbox.ProxyOpts{
		Ports:    ports,
		ClashAPI: &singbox.ClashAPI{ExternalController: net.JoinHostPort("127.0.0.1", strconv.Itoa(clashPort)), Secret: clashSecret},
		URLTest:  singbox.URLTestParams{URL: fmt.Sprintf("http://127.0.0.1:%d/", httpTargetA), Interval: "1m"},
		PinTag:   "proxy-0",
	})
	if err != nil {
		t.Fatalf("generate pinned config: %v", err)
	}
	cfg.Log = &singbox.Log{Disabled: true}
	data, err := singbox.MarshalIndented(cfg)
	if err != nil {
		t.Fatal(err)
	}
	clientCore, err := newBoxCore(context.Background(), "proxy-selection-e2e", data)
	if err != nil {
		t.Fatalf("build real proxy core: %v\n%s", err, data)
	}
	t.Cleanup(func() { _ = clientCore.Close() })
	if err := clientCore.Start(context.Background()); err != nil {
		t.Fatalf("start real proxy core: %v\n%s", err, data)
	}
	clashAddr := net.JoinHostPort("127.0.0.1", strconv.Itoa(clashPort))
	waitForClashProxyNow(t, clashAddr, clashSecret, "proxy", "proxy-0")

	// --- active raw TCP session through SOCKS5: pinned to A initially ---
	rawConn := dialThroughSOCKS5(t, ports.Socks, "203.0.113.10:80")
	defer rawConn.Close()
	if got := httpRoundTripOnConn(t, rawConn, "203.0.113.10"); got != "A" {
		t.Fatalf("initial TCP session body = %q, want A", got)
	}

	// --- unrelated direct session (ip_is_private -> direct): must survive ---
	directDest := fmt.Sprintf("127.0.0.1:%d", httpTargetDirect)
	directConn := dialThroughSOCKS5(t, ports.Socks, directDest)
	defer directConn.Close()
	if got := httpRoundTripOnConn(t, directConn, "127.0.0.1"); got != "D" {
		t.Fatalf("initial direct session body = %q, want D", got)
	}

	// --- keep-alive HTTP client session through the HTTP proxy: also A ---
	httpProxyURL := &url.URL{Scheme: "http", Host: net.JoinHostPort("127.0.0.1", strconv.Itoa(ports.HTTP))}
	httpClient := &http.Client{
		Timeout: 10 * time.Second,
		Transport: &http.Transport{
			Proxy:               http.ProxyURL(httpProxyURL),
			MaxIdleConns:        1,
			MaxIdleConnsPerHost: 1,
			IdleConnTimeout:     time.Minute,
		},
	}
	t.Cleanup(httpClient.CloseIdleConnections)
	if got := httpGetBody(t, httpClient, "http://203.0.113.10/"); got != "A" {
		t.Fatalf("initial keep-alive HTTP body = %q, want A", got)
	}

	// --- UDP session through SOCKS5 UDP ASSOCIATE initially reaches A ---
	ctrl, udpSocket, relay := socks5UDPAssociate(t, ports.Socks)
	t.Cleanup(func() {
		_ = ctrl.Close()
		_ = udpSocket.Close()
	})
	if got := socks5UDPRoundTrip(t, udpSocket, relay, "203.0.113.10", 5353, "ping"); got != "A:ping" {
		t.Fatalf("initial UDP reply = %q, want A:ping", got)
	}

	// Switch the selector live to proxy-1. Real sing-box Selector.SelectOutbound
	// must retire the old proxy sessions (TCP + UDP) as part of this PUT.
	if err := clashapi.NewClient(clashAddr, clashSecret).SelectOutbound(context.Background(), "proxy", "proxy-1"); err != nil {
		t.Fatalf("live SelectOutbound: %v", err)
	}
	waitForClashProxyNow(t, clashAddr, clashSecret, "proxy", "proxy-1")

	// The established raw TCP session must NOT keep delivering A on the old
	// egress. It should be closed; if it somehow remains usable, its next
	// response must never be from A.
	_ = rawConn.SetDeadline(time.Now().Add(3 * time.Second))
	if got, err := tryHTTPOnConn(rawConn, "203.0.113.10"); err == nil && got == "A" {
		t.Fatalf("stale TCP session stayed on previous egress A after selector change")
	}
	// Direct traffic was never part of the selector's interrupt group and
	// must still be usable on its existing session.
	_ = directConn.SetDeadline(time.Now().Add(3 * time.Second))
	if got, err := tryHTTPOnConn(directConn, "127.0.0.1"); err != nil || got != "D" {
		t.Fatalf("direct session was disturbed by selector change: body=%q err=%v", got, err)
	}

	// New TCP connections are pinned to B (not auto/ping fallback to A).
	newConn := dialThroughSOCKS5(t, ports.Socks, "203.0.113.10:80")
	defer newConn.Close()
	if got := httpRoundTripOnConn(t, newConn, "203.0.113.10"); got != "B" {
		t.Fatalf("new TCP session body = %q, want B", got)
	}

	// The browser-like keep-alive session must also cut over to B instead of
	// reusing its idle connection on A.
	if got := httpGetBody(t, httpClient, "http://203.0.113.10/"); got != "B" {
		t.Fatalf("existing keep-alive HTTP session body after switch = %q, want B", got)
	}
	if got := httpGetBody(t, httpClient, "http://203.0.113.10/"); got != "B" {
		t.Fatalf("second pinned HTTP body = %q, want B", got)
	}

	// UDP: the old association must not keep returning A, and new UDP traffic
	// must reach B. Try the existing association first; if sing-box closed it
	// entirely, open a fresh one and verify B.
	if got, err := trySOCKS5UDPRoundTrip(udpSocket, relay, "203.0.113.10", 5353, "again", 2*time.Second); err == nil && got == "A:again" {
		t.Fatalf("stale UDP session stayed on previous egress A after selector change")
	}
	ctrl2, udp2, relay2 := socks5UDPAssociate(t, ports.Socks)
	t.Cleanup(func() {
		_ = ctrl2.Close()
		_ = udp2.Close()
	})
	if got := socks5UDPRoundTrip(t, udp2, relay2, "203.0.113.10", 5353, "after"); got != "B:after" {
		t.Fatalf("new UDP reply = %q, want B:after", got)
	}
}

// TestProxySelection_PinnedFailureDoesNotFallbackToAuto proves that when the
// pinned server is unreachable, traffic fails instead of silently falling back
// to the healthy auto/urltest member.
func TestProxySelection_PinnedFailureDoesNotFallbackToAuto(t *testing.T) {
	fakePortA := freePort(t)
	deadPortB := freePort(t) // nothing listens here: pinned B refuses connections
	httpTargetA, udpTargetA := startLabelTargets(t, "A")
	startFakeVLESSProxy(t, "fakeA-no-fallback", fakePortA, httpTargetA, udpTargetA)

	const uuid = "4ce58870-27d3-489b-87a0-3109db4fb919"
	rawA := fmt.Sprintf("vless://%s@127.0.0.1:%d#A", uuid, fakePortA)
	rawB := fmt.Sprintf("vless://%s@127.0.0.1:%d#B-dead", uuid, deadPortB)
	profiles, err := integrationReg.ParseAll([]string{rawA, rawB})
	if err != nil {
		t.Fatalf("parse profiles: %v", err)
	}
	ports := singbox.Ports{Socks: freePort(t), HTTP: freePort(t)}
	cfg, err := singbox.GenerateProxyConfigOpts(integrationReg, profiles, singbox.ProxyOpts{
		Ports:   ports,
		URLTest: singbox.URLTestParams{URL: fmt.Sprintf("http://127.0.0.1:%d/", httpTargetA), Interval: "1m"},
		PinTag:  "proxy-1",
	})
	if err != nil {
		t.Fatalf("generate pinned-dead config: %v", err)
	}
	cfg.Log = &singbox.Log{Disabled: true}
	data, err := singbox.MarshalIndented(cfg)
	if err != nil {
		t.Fatal(err)
	}
	clientCore, err := newBoxCore(context.Background(), "proxy-selection-no-fallback-e2e", data)
	if err != nil {
		t.Fatalf("build real proxy core: %v\n%s", err, data)
	}
	t.Cleanup(func() { _ = clientCore.Close() })
	if err := clientCore.Start(context.Background()); err != nil {
		t.Fatalf("start real proxy core: %v\n%s", err, data)
	}
	waitForPort(t, ports.HTTP)

	httpProxyURL := &url.URL{Scheme: "http", Host: net.JoinHostPort("127.0.0.1", strconv.Itoa(ports.HTTP))}
	client := &http.Client{
		Timeout:   3 * time.Second,
		Transport: &http.Transport{Proxy: http.ProxyURL(httpProxyURL), DisableKeepAlives: true},
	}
	body, err := func() (string, error) {
		resp, err := client.Get("http://203.0.113.10/")
		if err != nil {
			return "", err
		}
		defer resp.Body.Close()
		b, _ := io.ReadAll(resp.Body)
		return string(b), nil
	}()
	if err == nil && body == "A" {
		t.Fatalf("pinned dead server silently fell back to healthy server A")
	}
}

// TestProxySelection_FromAutoCutsOverSessionsAndKeepsDirect starts the real
// generated selector on Auto (no persisted pin), establishes TCP/UDP/keepalive
// and direct sessions, then switches the live selector to a concrete pin and
// proves all old proxy sessions are retired/cut over while direct traffic
// survives.
func TestProxySelection_FromAutoCutsOverSessionsAndKeepsDirect(t *testing.T) {
	fakePortA := freePort(t)
	fakePortB := freePort(t)
	httpTargetA, udpTargetA := startLabelTargets(t, "A")
	httpTargetB, udpTargetB := startLabelTargets(t, "B")
	httpTargetDirect, _ := startLabelTargets(t, "D")
	startFakeVLESSProxy(t, "fakeA-from-auto", fakePortA, httpTargetA, udpTargetA)
	startFakeVLESSProxy(t, "fakeB-from-auto", fakePortB, httpTargetB, udpTargetB)

	const uuid = "4ce58870-27d3-489b-87a0-3109db4fb919"
	rawA := fmt.Sprintf("vless://%s@127.0.0.1:%d#A", uuid, fakePortA)
	rawB := fmt.Sprintf("vless://%s@127.0.0.1:%d#B", uuid, fakePortB)
	profiles, err := integrationReg.ParseAll([]string{rawA, rawB})
	if err != nil {
		t.Fatalf("parse fake profiles: %v", err)
	}
	ports := singbox.Ports{Socks: freePort(t), HTTP: freePort(t)}
	clashPort := freePort(t)
	clashSecret := "selection-from-auto-secret"
	cfg, err := singbox.GenerateProxyConfigOpts(integrationReg, profiles, singbox.ProxyOpts{
		Ports:    ports,
		ClashAPI: &singbox.ClashAPI{ExternalController: net.JoinHostPort("127.0.0.1", strconv.Itoa(clashPort)), Secret: clashSecret},
		URLTest:  singbox.URLTestParams{URL: "http://203.0.113.10/", Interval: "1m"},
	})
	if err != nil {
		t.Fatalf("generate auto config: %v", err)
	}
	cfg.Log = &singbox.Log{Disabled: true}
	data, err := singbox.MarshalIndented(cfg)
	if err != nil {
		t.Fatal(err)
	}
	clientCore, err := newBoxCore(context.Background(), "proxy-selection-from-auto-e2e", data)
	if err != nil {
		t.Fatalf("build real proxy core: %v\n%s", err, data)
	}
	t.Cleanup(func() { _ = clientCore.Close() })
	if err := clientCore.Start(context.Background()); err != nil {
		t.Fatalf("start real proxy core: %v\n%s", err, data)
	}
	clashAddr := net.JoinHostPort("127.0.0.1", strconv.Itoa(clashPort))
	waitForClashProxyNow(t, clashAddr, clashSecret, "proxy", "auto")
	initialTag := waitForClashAutoNow(t, clashAddr, clashSecret)
	initialLabel, otherLabel, otherTag := "A", "B", "proxy-1"
	if initialTag == "proxy-1" {
		initialLabel, otherLabel, otherTag = "B", "A", "proxy-0"
	}

	// Active raw TCP session through SOCKS5 under Auto.
	rawConn := dialThroughSOCKS5(t, ports.Socks, "203.0.113.10:80")
	defer rawConn.Close()
	if got := httpRoundTripOnConn(t, rawConn, "203.0.113.10"); got != initialLabel {
		t.Fatalf("initial auto TCP body = %q, want %s (auto chose %s)", got, initialLabel, initialTag)
	}
	// Unrelated direct session must survive the later selector switch.
	directDest := fmt.Sprintf("127.0.0.1:%d", httpTargetDirect)
	directConn := dialThroughSOCKS5(t, ports.Socks, directDest)
	defer directConn.Close()
	if got := httpRoundTripOnConn(t, directConn, "127.0.0.1"); got != "D" {
		t.Fatalf("initial direct body = %q, want D", got)
	}
	// Keep-alive browser-like HTTP session under Auto.
	httpProxyURL := &url.URL{Scheme: "http", Host: net.JoinHostPort("127.0.0.1", strconv.Itoa(ports.HTTP))}
	httpClient := &http.Client{
		Timeout: 10 * time.Second,
		Transport: &http.Transport{
			Proxy:               http.ProxyURL(httpProxyURL),
			MaxIdleConns:        1,
			MaxIdleConnsPerHost: 1,
			IdleConnTimeout:     time.Minute,
		},
	}
	t.Cleanup(httpClient.CloseIdleConnections)
	if got := httpGetBody(t, httpClient, "http://203.0.113.10/"); got != initialLabel {
		t.Fatalf("initial auto keep-alive body = %q, want %s", got, initialLabel)
	}
	// UDP session through SOCKS5 UDP ASSOCIATE under Auto.
	ctrl, udpSocket, relay := socks5UDPAssociate(t, ports.Socks)
	t.Cleanup(func() {
		_ = ctrl.Close()
		_ = udpSocket.Close()
	})
	if got := socks5UDPRoundTrip(t, udpSocket, relay, "203.0.113.10", 5353, "ping"); got != initialLabel+":ping" {
		t.Fatalf("initial auto UDP reply = %q, want %s:ping", got, initialLabel)
	}

	// Pin the other concrete member live via Clash API.
	if err := clashapi.NewClient(clashAddr, clashSecret).SelectOutbound(context.Background(), "proxy", otherTag); err != nil {
		t.Fatalf("live SelectOutbound(%s): %v", otherTag, err)
	}
	waitForClashProxyNow(t, clashAddr, clashSecret, "proxy", otherTag)

	_ = rawConn.SetDeadline(time.Now().Add(3 * time.Second))
	if got, err := tryHTTPOnConn(rawConn, "203.0.113.10"); err == nil && got == initialLabel {
		t.Fatalf("stale auto TCP session stayed on previous egress %s after switch", initialLabel)
	}
	_ = directConn.SetDeadline(time.Now().Add(3 * time.Second))
	if got, err := tryHTTPOnConn(directConn, "127.0.0.1"); err != nil || got != "D" {
		t.Fatalf("direct session disturbed by auto->pin switch: body=%q err=%v", got, err)
	}
	newConn := dialThroughSOCKS5(t, ports.Socks, "203.0.113.10:80")
	defer newConn.Close()
	if got := httpRoundTripOnConn(t, newConn, "203.0.113.10"); got != otherLabel {
		t.Fatalf("new pinned TCP body = %q, want %s", got, otherLabel)
	}
	if got := httpGetBody(t, httpClient, "http://203.0.113.10/"); got != otherLabel {
		t.Fatalf("auto keep-alive session body after switch = %q, want %s", got, otherLabel)
	}
	if got := httpGetBody(t, httpClient, "http://203.0.113.10/"); got != otherLabel {
		t.Fatalf("second pinned keep-alive body = %q, want %s", got, otherLabel)
	}
	if got, err := trySOCKS5UDPRoundTrip(udpSocket, relay, "203.0.113.10", 5353, "again", 2*time.Second); err == nil && got == initialLabel+":again" {
		t.Fatalf("stale auto UDP session stayed on previous egress %s", initialLabel)
	}
	ctrl2, udp2, relay2 := socks5UDPAssociate(t, ports.Socks)
	t.Cleanup(func() {
		_ = ctrl2.Close()
		_ = udp2.Close()
	})
	if got := socks5UDPRoundTrip(t, udp2, relay2, "203.0.113.10", 5353, "after"); got != otherLabel+":after" {
		t.Fatalf("new pinned UDP reply = %q, want %s:after", got, otherLabel)
	}
}

const selectionUUID = "4ce58870-27d3-489b-87a0-3109db4fb919"

func startLabelTargets(t *testing.T, label string) (httpPort, udpPort int) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	httpSrv := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.WriteString(w, label)
	})}
	go httpSrv.Serve(ln)
	t.Cleanup(func() { _ = httpSrv.Close() })
	httpPort = ln.Addr().(*net.TCPAddr).Port

	pc, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = pc.Close() })
	go func() {
		buf := make([]byte, 2048)
		for {
			n, addr, err := pc.ReadFrom(buf)
			if err != nil {
				return
			}
			_, _ = pc.WriteTo([]byte(label+":"+string(buf[:n])), addr)
		}
	}()
	return httpPort, pc.LocalAddr().(*net.UDPAddr).Port
}

func startFakeVLESSProxy(t *testing.T, label string, port, httpPort, udpPort int) {
	t.Helper()
	// Route the fictitious public destinations to this fake server's own
	// local HTTP/UDP targets. Only loopback listeners; no TUN/system routes.
	cfg := fmt.Sprintf(`{
		"log": {"disabled": true},
		"inbounds": [{
			"type": "vless",
			"tag": "in",
			"listen": "127.0.0.1",
			"listen_port": %d,
			"users": [{"uuid": %q}]
		}],
		"outbounds": [{"type": "direct", "tag": "direct"}],
		"route": {
			"rules": [
				{
					"ip_cidr": ["203.0.113.10/32"],
					"port": [80],
					"action": "route",
					"outbound": "direct",
					"override_address": "127.0.0.1",
					"override_port": %d
				},
				{
					"ip_cidr": ["203.0.113.10/32"],
					"port": [5353],
					"action": "route",
					"outbound": "direct",
					"override_address": "127.0.0.1",
					"override_port": %d
				}
			],
			"final": "direct"
		}
	}`, port, selectionUUID, httpPort, udpPort)
	core, err := newBoxCore(context.Background(), label, []byte(cfg))
	if err != nil {
		t.Fatalf("build %s: %v\n%s", label, err, cfg)
	}
	if err := core.Start(context.Background()); err != nil {
		t.Fatalf("start %s: %v\n%s", label, err, cfg)
	}
	t.Cleanup(func() { _ = core.Close() })
	waitForPort(t, port)
}

func waitForClashAutoNow(t *testing.T, addr, secret string) string {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	client := clashapi.NewClient(addr, secret)
	var last string
	var lastErr error
	for time.Now().Before(deadline) {
		proxies, err := client.Proxies(context.Background())
		if err != nil {
			lastErr = err
			time.Sleep(25 * time.Millisecond)
			continue
		}
		ag, ok := proxies["auto"]
		if !ok {
			lastErr = fmt.Errorf("auto group missing")
			time.Sleep(25 * time.Millisecond)
			continue
		}
		last = ag.Now
		if last == "proxy-0" || last == "proxy-1" {
			return last
		}
		time.Sleep(25 * time.Millisecond)
	}
	t.Fatalf("auto group now = %q (err=%v), want proxy-0 or proxy-1", last, lastErr)
	return ""
}

func waitForClashProxyNow(t *testing.T, addr, secret, group, want string) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	client := clashapi.NewClient(addr, secret)
	var last string
	var lastErr error
	for time.Now().Before(deadline) {
		proxies, err := client.Proxies(context.Background())
		if err != nil {
			lastErr = err
			time.Sleep(25 * time.Millisecond)
			continue
		}
		g, ok := proxies[group]
		if !ok {
			lastErr = fmt.Errorf("proxy group %q missing", group)
			time.Sleep(25 * time.Millisecond)
			continue
		}
		last = g.Now
		if g.Now == want {
			return
		}
		time.Sleep(25 * time.Millisecond)
	}
	t.Fatalf("clash proxy %s now = %q (err=%v), want %q", group, last, lastErr, want)
}

func dialThroughSOCKS5(t *testing.T, socksPort int, dest string) net.Conn {
	t.Helper()
	dialer, err := proxy.SOCKS5("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(socksPort)), nil, proxy.Direct)
	if err != nil {
		t.Fatalf("socks5 dialer: %v", err)
	}
	conn, err := dialer.Dial("tcp", dest)
	if err != nil {
		t.Fatalf("dial %s via socks5: %v", dest, err)
	}
	return conn
}

func httpRoundTripOnConn(t *testing.T, conn net.Conn, host string) string {
	t.Helper()
	got, err := tryHTTPOnConn(conn, host)
	if err != nil {
		t.Fatalf("HTTP over raw conn: %v", err)
	}
	return got
}

func tryHTTPOnConn(conn net.Conn, host string) (string, error) {
	if _, err := fmt.Fprintf(conn, "GET / HTTP/1.1\r\nHost: %s\r\nConnection: keep-alive\r\n\r\n", host); err != nil {
		return "", err
	}
	br := bufio.NewReader(conn)
	resp, err := http.ReadResponse(br, &http.Request{Method: http.MethodGet})
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return "", err
	}
	return string(body), nil
}

func httpGetBody(t *testing.T, client *http.Client, rawURL string) string {
	t.Helper()
	resp, err := client.Get(rawURL)
	if err != nil {
		t.Fatalf("GET %s: %v", rawURL, err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatalf("read %s: %v", rawURL, err)
	}
	return string(body)
}

func socks5UDPAssociate(t *testing.T, socksPort int) (net.Conn, *net.UDPConn, *net.UDPAddr) {
	t.Helper()
	ctrl, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(socksPort)), 3*time.Second)
	if err != nil {
		t.Fatalf("dial socks5 for UDP: %v", err)
	}
	if _, err := ctrl.Write([]byte{5, 1, 0}); err != nil {
		t.Fatalf("socks5 greet: %v", err)
	}
	resp := make([]byte, 2)
	if _, err := io.ReadFull(ctrl, resp); err != nil || resp[0] != 5 || resp[1] != 0 {
		t.Fatalf("socks5 greet reply = %v err=%v", resp, err)
	}
	if _, err := ctrl.Write([]byte{5, 3, 0, 1, 0, 0, 0, 0, 0, 0}); err != nil {
		t.Fatalf("socks5 UDP associate request: %v", err)
	}
	head := make([]byte, 4)
	if _, err := io.ReadFull(ctrl, head); err != nil {
		t.Fatalf("socks5 UDP associate reply head: %v", err)
	}
	if head[0] != 5 || head[1] != 0 || head[2] != 0 {
		t.Fatalf("socks5 UDP associate reply = %v", head)
	}
	host, port, err := readSocksAddr(ctrl, head[3])
	if err != nil {
		t.Fatalf("read socks relay addr: %v", err)
	}
	if host == "" || host == "0.0.0.0" {
		host = "127.0.0.1"
	}
	relay := &net.UDPAddr{IP: net.ParseIP(host), Port: port}
	udpConn, err := net.ListenUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 0})
	if err != nil {
		t.Fatalf("listen UDP socket: %v", err)
	}
	return ctrl, udpConn, relay
}

func readSocksAddr(r io.Reader, atyp byte) (string, int, error) {
	switch atyp {
	case 1:
		b := make([]byte, 4+2)
		if _, err := io.ReadFull(r, b); err != nil {
			return "", 0, err
		}
		return net.IP(b[:4]).String(), int(b[4])<<8 | int(b[5]), nil
	case 4:
		b := make([]byte, 16+2)
		if _, err := io.ReadFull(r, b); err != nil {
			return "", 0, err
		}
		return net.IP(b[:16]).String(), int(b[16])<<8 | int(b[17]), nil
	default:
		return "", 0, fmt.Errorf("unsupported socks atyp %d", atyp)
	}
}

func socks5UDPDatagram(dstIP string, dstPort int, payload string) []byte {
	ip := net.ParseIP(dstIP).To4()
	packet := []byte{0, 0, 0, 1, ip[0], ip[1], ip[2], ip[3], byte(dstPort >> 8), byte(dstPort)}
	return append(packet, []byte(payload)...)
}

func socks5UDPRoundTrip(t *testing.T, conn *net.UDPConn, relay *net.UDPAddr, dstIP string, dstPort int, payload string) string {
	t.Helper()
	got, err := trySOCKS5UDPRoundTrip(conn, relay, dstIP, dstPort, payload, 5*time.Second)
	if err != nil {
		t.Fatalf("UDP round trip: %v", err)
	}
	return got
}

func trySOCKS5UDPRoundTrip(conn *net.UDPConn, relay *net.UDPAddr, dstIP string, dstPort int, payload string, timeout time.Duration) (string, error) {
	if _, err := conn.WriteToUDP(socks5UDPDatagram(dstIP, dstPort, payload), relay); err != nil {
		return "", err
	}
	_ = conn.SetReadDeadline(time.Now().Add(timeout))
	buf := make([]byte, 4096)
	n, _, err := conn.ReadFromUDP(buf)
	if err != nil {
		return "", err
	}
	if n < 10 {
		return "", fmt.Errorf("short UDP reply: %d bytes", n)
	}
	// skip RSV(2) FRAG(1) ATYP(1) IPv4(4) port(2)
	if buf[3] != 1 {
		return "", fmt.Errorf("unexpected UDP reply ATYP %d", buf[3])
	}
	return string(buf[10:n]), nil
}
