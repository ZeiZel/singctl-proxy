package routing

import (
	"encoding/base64"
	"fmt"
	"net/url"
	"strings"
)

// SourceKind identifies how a routing profile was imported.
type SourceKind string

const (
	SourcePreset SourceKind = "preset"
	SourceHTTPS  SourceKind = "https"
	SourceHapp   SourceKind = "happ"
)

// Source is the durable import origin. For preset/https Value is the profile
// URL; for happ it is the original happ:// link (whose base64 payload is the
// profile JSON).
type Source struct {
	Kind  SourceKind `json:"kind"`
	Value string     `json:"value"`
}

const happOnAddPrefix = "happ://routing/onadd/"

// ParseSource accepts the one-click preset aliases, a public HTTPS profile
// URL, or a happ://routing/onadd/<base64-json> deep link. For a deep link it
// also returns the decoded profile JSON. No network or file access happens
// here.
func ParseSource(raw string) (Source, []byte, error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return Source{}, nil, fmt.Errorf("routing: empty import source")
	}
	if len(raw) > 2*maxProfileBytes {
		return Source{}, nil, fmt.Errorf("routing: import source is too large")
	}
	if hasControl(raw) {
		return Source{}, nil, fmt.Errorf("routing: import source contains control characters")
	}
	lower := strings.ToLower(raw)
	if lower == strings.ToLower(PresetURL) {
		return Source{Kind: SourcePreset, Value: PresetURL}, nil, nil
	}
	switch lower {
	case "preset", "preset:roscom", "preset:roscomvpn", "roscomvpn-preset":
		return Source{Kind: SourcePreset, Value: PresetURL}, nil, nil
	}
	if strings.HasPrefix(lower, "happ://") {
		if !strings.HasPrefix(lower, happOnAddPrefix) {
			if strings.HasPrefix(lower, "happ://routing/add/") {
				return Source{}, nil, fmt.Errorf("routing: happ://routing/add only adds a profile; use happ://routing/onadd/<base64> to enable it")
			}
			return Source{}, nil, fmt.Errorf("routing: unsupported Happ link (expected happ://routing/onadd/<base64>)")
		}
		payload := strings.TrimSpace(raw[len(happOnAddPrefix):])
		if payload == "" {
			return Source{}, nil, fmt.Errorf("routing: empty Happ routing payload")
		}
		if strings.Contains(payload, "%") {
			unescaped, err := url.PathUnescape(payload)
			if err != nil {
				return Source{}, nil, fmt.Errorf("routing: invalid Happ routing payload escape")
			}
			payload = unescaped
		}
		decoded, err := decodeHappPayload(payload)
		if err != nil {
			return Source{}, nil, fmt.Errorf("routing: invalid Happ routing payload: %w", err)
		}
		return Source{Kind: SourceHapp, Value: raw}, decoded, nil
	}
	if strings.HasPrefix(lower, "https://") {
		if err := ValidateHTTPSURL(raw); err != nil {
			return Source{}, nil, fmt.Errorf("routing: profile URL: %w", err)
		}
		return Source{Kind: SourceHTTPS, Value: raw}, nil, nil
	}
	if strings.Contains(raw, "://") {
		scheme, _, _ := strings.Cut(raw, "://")
		return Source{}, nil, fmt.Errorf("routing: unsupported source scheme %q (use preset, https://, or happ://routing/onadd/...)", scheme)
	}
	return Source{}, nil, fmt.Errorf("routing: import source must be the preset, an https:// Happ profile URL, or happ://routing/onadd/<base64>")
}

func decodeHappPayload(payload string) ([]byte, error) {
	if len(payload) > 2*maxProfileBytes {
		return nil, fmt.Errorf("payload too large")
	}
	compact := strings.Map(func(r rune) rune {
		switch r {
		case ' ', '\t', '\r', '\n':
			return -1
		default:
			return r
		}
	}, payload)
	encodings := []*base64.Encoding{
		base64.StdEncoding, base64.RawStdEncoding,
		base64.URLEncoding, base64.RawURLEncoding,
	}
	for _, enc := range encodings {
		decoded, err := enc.DecodeString(compact)
		if err != nil {
			continue
		}
		if len(decoded) == 0 {
			continue
		}
		if len(decoded) > maxProfileBytes {
			return nil, fmt.Errorf("decoded profile exceeds %d bytes", maxProfileBytes)
		}
		decoded = []byte(strings.TrimSpace(string(decoded)))
		if len(decoded) > 0 && decoded[0] == '{' {
			return decoded, nil
		}
	}
	return nil, fmt.Errorf("payload is not base64-encoded JSON")
}
