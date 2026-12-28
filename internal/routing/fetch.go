package routing

import (
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"strings"
	"time"
)

const (
	// MaxProfileBytes bounds a remote Happ profile JSON response.
	MaxProfileBytes = maxProfileBytes
	// MaxGeoBytes bounds each downloaded geosite/geoip database.
	MaxGeoBytes          = 16 << 20
	maxProfileBytesFetch = maxProfileBytes
	maxGeoBytesFetch     = MaxGeoBytes
	fetchAttemptTimeout  = 45 * time.Second
	maxRedirects         = 5
)

// ValidateHTTPSURL accepts only public HTTPS URLs on the default port.
// file://, http://, localhost, private/literal-local IPs and credentials are
// rejected before any network activity. DNS hostnames are additionally
// checked at dial time for private/loopback/link-local/metadata addresses.
func ValidateHTTPSURL(raw string) error {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return fmt.Errorf("empty URL")
	}
	if len(raw) > 4096 {
		return fmt.Errorf("URL is too long")
	}
	if hasControl(raw) || strings.ContainsAny(raw, " \t\r\n") {
		return fmt.Errorf("URL contains whitespace or control characters")
	}
	u, err := url.Parse(raw)
	if err != nil {
		return fmt.Errorf("parse URL: %w", err)
	}
	if !strings.EqualFold(u.Scheme, "https") {
		return fmt.Errorf("only https URLs are allowed (got %q)", u.Scheme)
	}
	if u.Opaque != "" || u.User != nil {
		return fmt.Errorf("URL must not contain opaque data or credentials")
	}
	if u.Fragment != "" {
		return fmt.Errorf("URL fragments are not allowed")
	}
	if u.Host == "" {
		return fmt.Errorf("URL has no host")
	}
	if u.Port() != "" && u.Port() != "443" {
		return fmt.Errorf("only the default HTTPS port is allowed")
	}
	host := strings.ToLower(strings.TrimSuffix(u.Hostname(), "."))
	if host == "" || strings.Contains(host, "%") {
		return fmt.Errorf("invalid URL host")
	}
	if addr, err := netip.ParseAddr(host); err == nil {
		if !isPublicIP(addr) {
			return fmt.Errorf("non-public address %s is not allowed", host)
		}
		return nil
	}
	if err := validatePublicHostname(host); err != nil {
		return err
	}
	return nil
}

func validatePublicHostname(host string) error {
	if len(host) > 253 || !strings.Contains(host, ".") {
		return fmt.Errorf("host %q is not a public hostname", host)
	}
	for _, suffix := range []string{".local", ".localhost", ".internal", ".home", ".lan", ".localdomain"} {
		if host == strings.TrimPrefix(suffix, ".") || strings.HasSuffix(host, suffix) {
			return fmt.Errorf("local hostname %q is not allowed", host)
		}
	}
	for _, label := range strings.Split(host, ".") {
		if len(label) == 0 || len(label) > 63 || label[0] == '-' || label[len(label)-1] == '-' {
			return fmt.Errorf("invalid hostname %q", host)
		}
		for _, r := range label {
			if (r < 'a' || r > 'z') && (r < '0' || r > '9') && r != '-' {
				return fmt.Errorf("invalid hostname %q", host)
			}
		}
	}
	return nil
}

// isPublicIP rejects every non-global and special-purpose range (private,
// loopback, link-local, CGNAT, documentation, benchmark, multicast, etc.).
func isPublicIP(addr netip.Addr) bool {
	if !addr.IsValid() {
		return false
	}
	addr = addr.Unmap()
	if !addr.IsGlobalUnicast() {
		return false
	}
	if addr.IsPrivate() || addr.IsLoopback() || addr.IsLinkLocalUnicast() ||
		addr.IsLinkLocalMulticast() || addr.IsMulticast() || addr.IsUnspecified() ||
		addr.IsInterfaceLocalMulticast() {
		return false
	}
	for _, blocked := range blockedPublicPrefixes {
		if blocked.Contains(addr) {
			return false
		}
	}
	return true
}

var blockedPublicPrefixes = func() []netip.Prefix {
	raw := []string{
		"0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8",
		"169.254.0.0/16", "172.16.0.0/12", "192.0.0.0/24", "192.0.2.0/24",
		"192.168.0.0/16", "198.18.0.0/15", "198.51.100.0/24", "203.0.113.0/24",
		"224.0.0.0/4", "240.0.0.0/4", "255.255.255.255/32",
		"::/128", "::1/128", "::ffff:0:0/96", "64:ff9b::/96", "100::/64",
		"2001:db8::/32", "fc00::/7", "fe80::/10", "ff00::/8",
	}
	out := make([]netip.Prefix, 0, len(raw))
	for _, s := range raw {
		out = append(out, netip.MustParsePrefix(s))
	}
	return out
}()

// Fetch limits.
type Fetcher interface {
	Fetch(ctx context.Context, rawURL string, maxBytes int64) ([]byte, error)
}

// HTTPFetcher is the production bounded fetcher. It refuses non-public
// destinations before connecting, validates every redirect, disables
// environment proxies and caps body size and duration.
type HTTPFetcher struct {
	client *http.Client
}

func NewHTTPFetcher() *HTTPFetcher {
	transport := &http.Transport{
		Proxy:                 nil, // never honor HTTP(S)_PROXY / local proxy env
		DialContext:           safeDialContext,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          4,
		MaxIdleConnsPerHost:   2,
		IdleConnTimeout:       30 * time.Second,
		TLSHandshakeTimeout:   10 * time.Second,
		ResponseHeaderTimeout: 20 * time.Second,
		ExpectContinueTimeout: time.Second,
	}
	return &HTTPFetcher{client: &http.Client{
		Transport:     transport,
		CheckRedirect: checkRedirect,
	}}
}

func safeDialContext(ctx context.Context, network, address string) (net.Conn, error) {
	host, port, err := net.SplitHostPort(address)
	if err != nil {
		return nil, err
	}
	host = strings.ToLower(strings.TrimSuffix(host, "."))
	var candidates []netip.Addr
	if addr, err := netip.ParseAddr(host); err == nil {
		if !isPublicIP(addr) {
			return nil, fmt.Errorf("routing: refusing non-public address %s", host)
		}
		candidates = []netip.Addr{addr}
	} else {
		ips, err := net.DefaultResolver.LookupIPAddr(ctx, host)
		if err != nil {
			return nil, err
		}
		for _, ip := range ips {
			if addr, ok := netip.AddrFromSlice(ip.IP); ok && isPublicIP(addr) {
				candidates = append(candidates, addr.Unmap())
			}
		}
		if len(candidates) == 0 {
			return nil, fmt.Errorf("routing: %s has no public address", host)
		}
	}
	dialer := &net.Dialer{Timeout: 10 * time.Second, KeepAlive: 30 * time.Second}
	var lastErr error
	for _, addr := range candidates {
		conn, err := dialer.DialContext(ctx, network, net.JoinHostPort(addr.String(), port))
		if err == nil {
			return conn, nil
		}
		lastErr = err
	}
	return nil, lastErr
}

func checkRedirect(req *http.Request, via []*http.Request) error {
	if len(via) >= maxRedirects {
		return fmt.Errorf("routing: too many redirects")
	}
	if req.URL == nil {
		return fmt.Errorf("routing: empty redirect URL")
	}
	if err := ValidateHTTPSURL(req.URL.String()); err != nil {
		return fmt.Errorf("routing: unsafe redirect: %w", err)
	}
	return nil
}

// Fetch performs one bounded public-HTTPS GET.
func (f *HTTPFetcher) Fetch(ctx context.Context, rawURL string, maxBytes int64) ([]byte, error) {
	if f == nil || f.client == nil {
		return nil, fmt.Errorf("routing: fetch client unavailable")
	}
	if err := ValidateHTTPSURL(rawURL); err != nil {
		return nil, fmt.Errorf("routing: fetch %s: %w", rawURL, err)
	}
	if maxBytes <= 0 {
		maxBytes = maxProfileBytesFetch
	}
	if maxBytes > maxGeoBytesFetch {
		maxBytes = maxGeoBytesFetch
	}
	reqCtx, cancel := context.WithTimeout(ctx, fetchAttemptTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, strings.TrimSpace(rawURL), nil)
	if err != nil {
		return nil, fmt.Errorf("routing: build request: %w", err)
	}
	req.Header.Set("User-Agent", "singctl-routing/1.17.3")
	req.Header.Set("Accept", "application/json, application/octet-stream;q=0.9, */*;q=0.1")
	resp, err := f.client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("routing: fetch %s: %w", rawURL, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, fmt.Errorf("routing: fetch %s: unexpected status %s", rawURL, resp.Status)
	}
	if resp.ContentLength > maxBytes {
		return nil, fmt.Errorf("routing: fetch %s: response exceeds %d byte cap", rawURL, maxBytes)
	}
	body, err := io.ReadAll(io.LimitReader(resp.Body, maxBytes+1))
	if err != nil {
		return nil, fmt.Errorf("routing: read %s: %w", rawURL, err)
	}
	if int64(len(body)) > maxBytes {
		return nil, fmt.Errorf("routing: fetch %s: response exceeds %d byte cap", rawURL, maxBytes)
	}
	return body, nil
}
