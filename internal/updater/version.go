// Package updater implements the signed macOS package updater used by the
// singctl daemon. It checks the stable release of ZeiZel/singctl-proxy on
// GitHub, validates the downloadable pkg against the release SHA-256 digest /
// SHA256SUMS asset, verifies the Apple Developer ID Installer signature, Team
// ID, package identifier and version, and stages + installs the package from
// a root-controlled directory using a detached system installer.
//
// The updater intentionally accepts no URL, filesystem path, command or
// arbitrary version selector from the control socket. Download locations are
// derived exclusively from the fixed GitHub repository and a validated stable
// version. The Apple Developer ID Installer signature is the package trust
// anchor; no new private signing keys are introduced.
package updater

import (
	"fmt"
	"strconv"
	"strings"
)

// Version is a parsed SemVer release version. Build metadata is ignored for
// precedence; pre-release identifiers are parsed so callers can reject
// non-stable releases explicitly.
type Version struct {
	Major int
	Minor int
	Patch int
	Pre   string
	Build string
	Raw   string
}

// ParseVersion parses an optional leading v/V followed by X.Y.Z with optional
// SemVer pre-release and build metadata. It intentionally rejects partial
// versions, leading zeros in numeric components and arbitrary tags so a tag
// such as "latest" or "v1.17" can never be mistaken for a stable release.
func ParseVersion(raw string) (Version, error) {
	original := raw
	s := strings.TrimSpace(raw)
	if len(s) > 1 && (s[0] == 'v' || s[0] == 'V') && s[1] >= '0' && s[1] <= '9' {
		s = s[1:]
	}
	if s == "" {
		return Version{}, fmt.Errorf("empty version")
	}
	var build, pre string
	if i := strings.IndexByte(s, '+'); i >= 0 {
		build = s[i+1:]
		s = s[:i]
		if !validIdentifiers(build, false) {
			return Version{}, fmt.Errorf("invalid build metadata in version %q", original)
		}
	}
	if i := strings.IndexByte(s, '-'); i >= 0 {
		pre = s[i+1:]
		s = s[:i]
		if !validIdentifiers(pre, true) {
			return Version{}, fmt.Errorf("invalid pre-release in version %q", original)
		}
	}
	parts := strings.Split(s, ".")
	if len(parts) != 3 {
		return Version{}, fmt.Errorf("version %q must be X.Y.Z", original)
	}
	nums := make([]int, 3)
	for i, p := range parts {
		if p == "" || (len(p) > 1 && p[0] == '0') {
			return Version{}, fmt.Errorf("invalid numeric component in version %q", original)
		}
		for _, r := range p {
			if r < '0' || r > '9' {
				return Version{}, fmt.Errorf("invalid numeric component in version %q", original)
			}
		}
		n, err := strconv.Atoi(p)
		if err != nil {
			return Version{}, fmt.Errorf("invalid numeric component in version %q", original)
		}
		nums[i] = n
	}
	return Version{
		Major: nums[0], Minor: nums[1], Patch: nums[2],
		Pre: pre, Build: build, Raw: original,
	}, nil
}

func validIdentifiers(s string, prerelease bool) bool {
	if s == "" {
		return false
	}
	for _, part := range strings.Split(s, ".") {
		if part == "" {
			return false
		}
		allDigits := true
		for _, r := range part {
			ok := (r >= '0' && r <= '9') || (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || r == '-'
			if !ok {
				return false
			}
			if r < '0' || r > '9' {
				allDigits = false
			}
		}
		if prerelease && allDigits && len(part) > 1 && part[0] == '0' {
			return false
		}
	}
	return true
}

// Stable reports whether the version has no pre-release suffix.
func (v Version) Stable() bool { return v.Pre == "" }

// String returns the canonical X.Y.Z form (without a leading v and without
// build metadata), suitable for package filenames and metadata checks.
func (v Version) String() string {
	if v.Pre == "" {
		return fmt.Sprintf("%d.%d.%d", v.Major, v.Minor, v.Patch)
	}
	return fmt.Sprintf("%d.%d.%d-%s", v.Major, v.Minor, v.Patch, v.Pre)
}

// CompareVersions compares two version strings by SemVer precedence. It
// returns -1 when a < b, 0 when equal and +1 when a > b.
func CompareVersions(a, b string) (int, error) {
	va, err := ParseVersion(a)
	if err != nil {
		return 0, err
	}
	vb, err := ParseVersion(b)
	if err != nil {
		return 0, err
	}
	return compareParsed(va, vb), nil
}

func compareParsed(a, b Version) int {
	if c := cmpInt(a.Major, b.Major); c != 0 {
		return c
	}
	if c := cmpInt(a.Minor, b.Minor); c != 0 {
		return c
	}
	if c := cmpInt(a.Patch, b.Patch); c != 0 {
		return c
	}
	if a.Pre == b.Pre {
		return 0
	}
	// A version without a pre-release has higher precedence.
	if a.Pre == "" {
		return 1
	}
	if b.Pre == "" {
		return -1
	}
	pa, pb := strings.Split(a.Pre, "."), strings.Split(b.Pre, ".")
	for i := 0; i < len(pa) && i < len(pb); i++ {
		na, ea := strconv.Atoi(pa[i])
		nb, eb := strconv.Atoi(pb[i])
		switch {
		case ea == nil && eb == nil:
			if c := cmpInt(na, nb); c != 0 {
				return c
			}
		case ea == nil:
			return -1
		case eb == nil:
			return 1
		default:
			if pa[i] < pb[i] {
				return -1
			}
			if pa[i] > pb[i] {
				return 1
			}
		}
	}
	return cmpInt(len(pa), len(pb))
}

func cmpInt(a, b int) int {
	switch {
	case a < b:
		return -1
	case a > b:
		return 1
	default:
		return 0
	}
}
