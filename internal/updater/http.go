package updater

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

const (
	// DefaultRepo is the one and only update source. It is compiled in and is
	// never overridable through the control socket, environment or flags.
	DefaultRepo = "ZeiZel/singctl-proxy"

	defaultLatestURL   = "https://api.github.com/repos/ZeiZel/singctl-proxy/releases/latest"
	defaultGitHubBase  = "https://github.com"
	defaultAPIRawBase  = "https://api.github.com"
	maxReleaseJSONSize = 1 << 20
	maxChecksumsSize   = 64 << 10
	maxPackageSize     = int64(350 << 20) // 350 MiB hard ceiling
)

var defaultAllowedHosts = []string{
	"api.github.com",
	"github.com",
	"objects.githubusercontent.com",
	"release-assets.githubusercontent.com",
}

// Release is the subset of the GitHub releases/latest payload the updater
// trusts. Unknown fields are ignored; draft/prerelease flags are validated by
// the caller before an offer is created.
type Release struct {
	TagName     string         `json:"tag_name"`
	Name        string         `json:"name"`
	Body        string         `json:"body"`
	HTMLURL     string         `json:"html_url"`
	Draft       bool           `json:"draft"`
	Prerelease  bool           `json:"prerelease"`
	PublishedAt string         `json:"published_at"`
	Assets      []ReleaseAsset `json:"assets"`
}

// ReleaseAsset is one asset attached to a GitHub release. Digest is GitHub's
// own asset digest ("sha256:<hex>") when present.
type ReleaseAsset struct {
	Name               string `json:"name"`
	Size               int64  `json:"size"`
	Digest             string `json:"digest"`
	BrowserDownloadURL string `json:"browser_download_url"`
}

// HTTPError captures a non-2xx response, including rate-limit hints.
type HTTPError struct {
	Status       int
	RetryAfter   time.Duration
	RetryMessage string
}

func (e *HTTPError) Error() string {
	switch e.Status {
	case http.StatusForbidden, http.StatusTooManyRequests:
		if e.RetryAfter > 0 {
			return fmt.Sprintf("GitHub API rate limited (HTTP %d); retry after %s", e.Status, e.RetryAfter.Round(time.Second))
		}
		return fmt.Sprintf("GitHub API rate limited (HTTP %d)", e.Status)
	default:
		return fmt.Sprintf("GitHub API returned HTTP %d", e.Status)
	}
}

// Retryable reports whether a transient failure may be retried (5xx and
// transport-level failures). 403/429 carry explicit Retry-After handling.
func (e *HTTPError) Retryable() bool {
	return e.Status >= 500 && e.Status <= 599
}

// CheckResult is the outcome of an HTTP metadata fetch.
type CheckResult struct {
	Release     *Release
	NotModified bool
	ETag        string
}

type httpClient struct {
	client       *http.Client
	latestURL    string
	githubBase   string
	allowedHosts map[string]bool
	repo         string
	maxRetries   int
	retryBackoff func(attempt int) time.Duration
	sleep        func(ctx context.Context, d time.Duration) error
	now          func() time.Time
	userAgent    string
}

func newHTTPClient(client *http.Client, latestURL, githubBase, repo string, allowed []string) *httpClient {
	if client == nil {
		client = &http.Client{Timeout: 30 * time.Second}
	}
	hosts := make(map[string]bool, len(allowed))
	for _, h := range allowed {
		hosts[strings.ToLower(h)] = true
	}
	return &httpClient{
		client:       client,
		latestURL:    latestURL,
		githubBase:   strings.TrimRight(githubBase, "/"),
		allowedHosts: hosts,
		repo:         repo,
		maxRetries:   2,
		retryBackoff: func(attempt int) time.Duration { return time.Duration(attempt) * time.Second },
		sleep:        sleepContext,
		now:          time.Now,
		userAgent:    "singctl-updater/1",
	}
}

func sleepContext(ctx context.Context, d time.Duration) error {
	if d <= 0 {
		return ctx.Err()
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-t.C:
		return nil
	}
}

// validateURL enforces the restricted HTTPS host allowlist. Credentials,
// fragments and non-default ports are rejected.
func (c *httpClient) validateURL(raw string) (*url.URL, error) {
	u, err := url.Parse(raw)
	if err != nil {
		return nil, fmt.Errorf("invalid update URL: %w", err)
	}
	if u.Scheme != "https" {
		return nil, fmt.Errorf("update URL must use HTTPS: %q", raw)
	}
	if u.User != nil {
		return nil, fmt.Errorf("update URL must not contain credentials")
	}
	if u.Port() != "" {
		return nil, fmt.Errorf("update URL must use the default HTTPS port")
	}
	host := strings.ToLower(u.Hostname())
	if host == "" || !c.allowedHosts[host] {
		return nil, fmt.Errorf("update URL host %q is not allowlisted", host)
	}
	return u, nil
}

// fetchLatest requests the latest stable release, honoring ETag/If-None-Match
// and retrying transient failures a bounded number of times.
func (c *httpClient) fetchLatest(ctx context.Context, etag string) (CheckResult, error) {
	u, err := c.validateURL(c.latestURL)
	if err != nil {
		return CheckResult{}, err
	}
	var lastErr error
	for attempt := 0; attempt <= c.maxRetries; attempt++ {
		if attempt > 0 {
			if err := c.sleep(ctx, c.retryBackoff(attempt)); err != nil {
				return CheckResult{}, err
			}
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
		if err != nil {
			return CheckResult{}, err
		}
		req.Header.Set("Accept", "application/vnd.github+json")
		req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
		req.Header.Set("User-Agent", c.userAgent)
		if etag != "" {
			req.Header.Set("If-None-Match", etag)
		}
		resp, err := c.client.Do(req)
		if err != nil {
			lastErr = fmt.Errorf("GitHub release check failed: %w", err)
			if ctx.Err() != nil {
				return CheckResult{}, ctx.Err()
			}
			continue // network error is retryable but never "up to date"
		}
		var result *CheckResult
		func() {
			defer resp.Body.Close()
			switch {
			case resp.StatusCode == http.StatusNotModified:
				if etag == "" {
					lastErr = &HTTPError{Status: resp.StatusCode}
					return
				}
				etagOut := resp.Header.Get("ETag")
				if etagOut == "" {
					etagOut = etag
				}
				result = &CheckResult{NotModified: true, ETag: etagOut}
				lastErr = nil
			case resp.StatusCode >= 200 && resp.StatusCode < 300:
				body, readErr := readLimited(resp.Body, maxReleaseJSONSize)
				if readErr != nil {
					lastErr = fmt.Errorf("GitHub release response: %w", readErr)
					return
				}
				var rel Release
				if jsonErr := json.Unmarshal(body, &rel); jsonErr != nil {
					lastErr = fmt.Errorf("GitHub release JSON: %w", jsonErr)
					return
				}
				result = &CheckResult{Release: &rel, ETag: resp.Header.Get("ETag")}
				lastErr = nil
			case resp.StatusCode == http.StatusForbidden || resp.StatusCode == http.StatusTooManyRequests:
				he := &HTTPError{Status: resp.StatusCode}
				he.RetryAfter = parseRetryAfter(resp.Header, c.now())
				lastErr = he
			default:
				lastErr = &HTTPError{Status: resp.StatusCode}
			}
		}()
		if ctx.Err() != nil {
			return CheckResult{}, ctx.Err()
		}
		if result != nil {
			return *result, nil
		}
		var he *HTTPError
		if errors.As(lastErr, &he) {
			if he.Status == http.StatusForbidden || he.Status == http.StatusTooManyRequests || !he.Retryable() {
				return CheckResult{}, he
			}
		}
		// 5xx or transient error: retry while attempts remain.
	}
	return CheckResult{}, lastErr
}

// parseRetryAfter interprets Retry-After (delta-seconds or HTTP-date) and
// x-ratelimit-reset (Unix seconds) headers. GitHub sends 403 with
// x-ratelimit-reset when the hourly quota is exhausted.
func parseRetryAfter(h http.Header, now time.Time) time.Duration {
	if raw := strings.TrimSpace(h.Get("Retry-After")); raw != "" {
		if secs, err := strconv.Atoi(raw); err == nil {
			if secs < 0 {
				secs = 0
			}
			return time.Duration(secs) * time.Second
		}
		if t, err := http.ParseTime(raw); err == nil {
			d := t.Sub(now)
			if d < 0 {
				d = 0
			}
			return d
		}
	}
	if raw := strings.TrimSpace(h.Get("X-RateLimit-Reset")); raw != "" {
		if unix, err := strconv.ParseInt(raw, 10, 64); err == nil {
			d := time.Unix(unix, 0).Sub(now)
			if d < 0 {
				d = 0
			}
			return d
		}
	}
	return 0
}

// fetchAsset downloads one release asset into dst while hashing it. The URL
// is derived from the fixed repository, validated release tag and filename;
// redirects are checked by the client's CheckRedirect policy.
func (c *httpClient) assetURL(tag, name string) string {
	return c.githubBase + "/" + c.repo + "/releases/download/" + url.PathEscape(tag) + "/" + url.PathEscape(name)
}

func (c *httpClient) fetchBytes(ctx context.Context, rawURL string, limit int64) ([]byte, error) {
	if _, err := c.validateURL(rawURL); err != nil {
		return nil, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, rawURL, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", c.userAgent)
	resp, err := c.client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("download failed: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		he := &HTTPError{Status: resp.StatusCode}
		if resp.StatusCode == http.StatusForbidden || resp.StatusCode == http.StatusTooManyRequests {
			he.RetryAfter = parseRetryAfter(resp.Header, c.now())
		}
		return nil, he
	}
	return readLimited(resp.Body, limit)
}

func (c *httpClient) downloadPackage(ctx context.Context, rawURL string, expectedSize int64, dst io.Writer, progress func(downloaded, total int64)) (int64, error) {
	if expectedSize <= 0 || expectedSize > maxPackageSize {
		return 0, fmt.Errorf("package size %d is outside the allowed range", expectedSize)
	}
	if _, err := c.validateURL(rawURL); err != nil {
		return 0, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, rawURL, nil)
	if err != nil {
		return 0, err
	}
	req.Header.Set("User-Agent", c.userAgent)
	resp, err := c.client.Do(req)
	if err != nil {
		return 0, fmt.Errorf("download failed: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		he := &HTTPError{Status: resp.StatusCode}
		if resp.StatusCode == http.StatusForbidden || resp.StatusCode == http.StatusTooManyRequests {
			he.RetryAfter = parseRetryAfter(resp.Header, c.now())
		}
		return 0, he
	}
	if resp.ContentLength > 0 && resp.ContentLength != expectedSize {
		return 0, fmt.Errorf("download size %d does not match release asset size %d", resp.ContentLength, expectedSize)
	}
	limited := io.LimitReader(resp.Body, expectedSize+1)
	buf := make([]byte, 64*1024)
	var written int64
	for {
		if ctx.Err() != nil {
			return written, ctx.Err()
		}
		n, rerr := limited.Read(buf)
		if n > 0 {
			written += int64(n)
			if written > expectedSize {
				return written, fmt.Errorf("download exceeded expected size %d", expectedSize)
			}
			if _, werr := dst.Write(buf[:n]); werr != nil {
				return written, werr
			}
			if progress != nil {
				progress(written, expectedSize)
			}
		}
		if rerr == io.EOF {
			break
		}
		if rerr != nil {
			return written, rerr
		}
	}
	if written != expectedSize {
		return written, fmt.Errorf("download truncated: got %d bytes, expected %d", written, expectedSize)
	}
	return written, nil
}

func readLimited(r io.Reader, limit int64) ([]byte, error) {
	data, err := io.ReadAll(io.LimitReader(r, limit+1))
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > limit {
		return nil, fmt.Errorf("response exceeds %d byte limit", limit)
	}
	return data, nil
}

// redirectPolicy validates every redirect target against the HTTPS host
// allowlist before the request is followed.
func (c *httpClient) redirectPolicy(req *http.Request, via []*http.Request) error {
	if len(via) >= 5 {
		return fmt.Errorf("too many update download redirects")
	}
	_, err := c.validateURL(req.URL.String())
	return err
}

// ParseSHA256SUMS finds filename in a SHA256SUMS file ("<64-hex>  <name>" or
// BSD-style "<64-hex> *<name>"), rejecting malformed lines and duplicate
// conflicting entries.
func ParseSHA256SUMS(data []byte, filename string) (string, error) {
	var found string
	for _, line := range strings.Split(string(data), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		hash := ""
		name := ""
		if len(line) >= 34 && (line[32] == ' ' || line[32] == '\t') {
			hash = strings.ToLower(line[:32])
		} else if idx := strings.IndexAny(line, " \t"); idx > 0 {
			hash = strings.ToLower(line[:idx])
			if strings.HasPrefix(hash, "\\") {
				hash = hash[1:]
			}
			name = strings.TrimSpace(line[idx:])
		}
		if !isSHA256Hex(hash) {
			return "", fmt.Errorf("malformed SHA256SUMS line")
		}
		name = strings.TrimPrefix(name, "*")
		name = strings.TrimSpace(name)
		// Some producers prefix paths (e.g. "out/singctl-1.17.5.pkg").
		base := name
		if i := strings.LastIndex(base, "/"); i >= 0 {
			base = base[i+1:]
		}
		if base != filename {
			continue
		}
		if found != "" && found != hash {
			return "", fmt.Errorf("conflicting SHA256SUMS entries for %s", filename)
		}
		found = hash
	}
	if found == "" {
		return "", fmt.Errorf("SHA256SUMS has no entry for %s", filename)
	}
	return found, nil
}

func isSHA256Hex(s string) bool {
	if len(s) != 64 {
		return false
	}
	for _, r := range s {
		if !((r >= '0' && r <= '9') || (r >= 'a' && r <= 'f')) {
			return false
		}
	}
	return true
}

func parseDigest(raw string) (string, error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return "", nil
	}
	lower := strings.ToLower(raw)
	if !strings.HasPrefix(lower, "sha256:") {
		return "", fmt.Errorf("unsupported release asset digest %q", raw)
	}
	sum := strings.TrimSpace(lower[len("sha256:"):])
	if !isSHA256Hex(sum) {
		return "", fmt.Errorf("malformed release asset sha256 digest")
	}
	return sum, nil
}

// sanitizeNotes strips control characters (except newline and tab), normalizes
// line endings and caps display-only release notes.
func sanitizeNotes(raw string) string {
	raw = strings.ReplaceAll(raw, "\r\n", "\n")
	raw = strings.ReplaceAll(raw, "\r", "\n")
	var b strings.Builder
	for _, r := range raw {
		switch {
		case r == '\n' || r == '\t':
			b.WriteRune(r)
		case r < 0x20 || r == 0x7f:
			// drop other control characters
		default:
			b.WriteRune(r)
		}
	}
	out := strings.TrimSpace(b.String())
	const maxNotes = 12000
	if len(out) > maxNotes {
		out = strings.TrimSpace(out[:maxNotes]) + "…"
	}
	return out
}
