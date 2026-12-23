package protocol

import (
	"crypto/sha256"
	"encoding/hex"
	"strconv"
	"strings"
)

// Fingerprints identifies one loaded server without leaking credentials or
// depending on its display label.
//
//   - Exact is an opaque hash of the whole parsed node (endpoint, transport,
//     TLS/REALITY settings and credentials), excluding only its label. Two
//     profiles on the same host:port with different credentials, transports or
//     paths therefore get different Exact values.
//   - Structural is an opaque hash of the non-credential shape of the node
//     (endpoint + transport/TLS/SNI, no UUID/password/private keys). It lets a
//     pinned node survive an unambiguous credential/key rotation: matching by
//     Structural is accepted only when exactly one loaded profile has it.
type Fingerprints struct {
	Exact      string
	Structural string
}

// ExactOnlyStructural is the all-zero structural half persisted for a pin whose
// structural fingerprint is shared with another candidate at selection time.
// Such a token can match only its own exact node (never a sibling via fallback).
const ExactOnlyStructural = "0000000000000000000000000000000000000000000000000000000000000000"

// Valid reports whether f carries both opaque fingerprints.
func (f Fingerprints) Valid() bool {
	return len(f.Exact) == 64 && len(f.Structural) == 64
}

// Token returns the opaque fallback-capable token: 128 lower-case hex
// characters (exact + structural), never plaintext host, label or credential
// material.
func (f Fingerprints) Token() string {
	if !f.Valid() {
		return ""
	}
	return f.Exact + f.Structural
}

// ExactOnlyToken returns an opaque token that matches only this exact node
// (structural fallback disabled).
func (f Fingerprints) ExactOnlyToken() string {
	if len(f.Exact) != 64 {
		return ""
	}
	return f.Exact + ExactOnlyStructural
}

// IdentityProvider is implemented by protocol modules that can derive exact
// and structural fingerprints for a parsed server. Implementations must never
// include Profile.Label (rename must keep identity) and must never return raw
// credential text from Token (modules return hashes via EndpointFingerprints).
type IdentityProvider interface {
	NodeFingerprints(Profile) Fingerprints
}

// NormalizeNodeHost canonicalizes a server host for identity hashing.
func NormalizeNodeHost(host string) string {
	host = strings.ToLower(strings.TrimSpace(host))
	host = strings.TrimPrefix(host, "[")
	host = strings.TrimSuffix(host, "]")
	return host
}

// JoinIdentityParts length-prefixes each field so field boundaries can never
// collide in a concatenated fingerprint material.
func JoinIdentityParts(parts ...string) string {
	var b strings.Builder
	for _, part := range parts {
		b.WriteString(strconv.Itoa(len(part)))
		b.WriteByte(':')
		b.WriteString(part)
		b.WriteByte('|')
	}
	return b.String()
}

func hashIdentity(domain, material string) string {
	sum := sha256.Sum256([]byte(domain + "\x00" + material))
	return hex.EncodeToString(sum[:])
}

// EndpointFingerprints builds the opaque fingerprints for a module.
// exactDetails and structuralDetails are canonical strings produced by the
// module: exact includes credentials, structural excludes them; neither
// includes the label.
func EndpointFingerprints(protocolName Name, host string, port int, exactDetails, structuralDetails string) Fingerprints {
	base := strings.TrimSpace(string(protocolName)) + "\x00" + NormalizeNodeHost(host) + "\x00" + strconv.Itoa(port)
	return Fingerprints{
		Exact:      hashIdentity("singctl-node-exact-v2", base+"\x00"+exactDetails),
		Structural: hashIdentity("singctl-node-structural-v2", base+"\x00"+structuralDetails),
	}
}

// NodeFingerprints resolves p's module and asks it for exact + structural
// fingerprints. Modules without IdentityProvider fall back to an opaque hash
// of the raw input (not stable across label/key edits, but still opaque).
func (r *Registry) NodeFingerprints(p Profile) Fingerprints {
	if r != nil {
		if m, ok := r.byName[p.Protocol]; ok {
			if provider, ok := m.(IdentityProvider); ok {
				if fp := provider.NodeFingerprints(p); fp.Valid() {
					return fp
				}
			}
		}
	}
	exact := hashIdentity("singctl-node-exact-v2", string(p.Protocol)+"\x00raw\x00"+p.Raw)
	structural := hashIdentity("singctl-node-structural-v2", string(p.Protocol)+"\x00raw\x00"+p.Raw)
	return Fingerprints{Exact: exact, Structural: structural}
}

// NodeIdentity returns the opaque 128-hex persisted token for p.
func (r *Registry) NodeIdentity(p Profile) string {
	return r.NodeFingerprints(p).Token()
}

// ValidIdentityToken accepts only the actual persisted pin format: exactly 128
// lower-case hex characters (exact + structural/zero halves). No coarse/legacy
// 64-hex format exists in 1.17.0.
func ValidIdentityToken(token string) bool {
	if len(token) != 128 {
		return false
	}
	for _, r := range token {
		if (r < '0' || r > '9') && (r < 'a' || r > 'f') {
			return false
		}
	}
	return true
}

// IdentityMatchKind describes how a persisted token matched a profile.
type IdentityMatchKind uint8

const (
	IdentityMatchNone IdentityMatchKind = iota
	IdentityMatchExact
	IdentityMatchStructural
)

// SelectionIdentityToken returns the token to persist when p is explicitly
// selected from profiles. Structural fallback is retained only when p's
// structural fingerprint identifies it uniquely; otherwise an exact-only token
// is persisted so a later disappearance can never pin a sibling with the same
// structural shape.
func (r *Registry) SelectionIdentityToken(p Profile, profiles []Profile) string {
	fp := r.NodeFingerprints(p)
	if !fp.Valid() {
		return ""
	}
	count := 0
	for _, candidate := range profiles {
		cfp := r.NodeFingerprints(candidate)
		if cfp.Valid() && cfp.Structural == fp.Structural {
			count++
		}
	}
	if count == 1 {
		return fp.Token()
	}
	return fp.ExactOnlyToken()
}

// MatchNodeIdentityKind resolves an actual 128-hex token against profiles.
// Exact matches win and must be unique. Only when there is no exact match and
// the token carries a non-zero structural half may one unique structural match
// be accepted (unambiguous credential rotation). Multiple matches are never
// resolved by position.
func (r *Registry) MatchNodeIdentityKind(token string, profiles []Profile) (int, IdentityMatchKind, bool) {
	if !ValidIdentityToken(token) {
		return 0, IdentityMatchNone, false
	}
	exactPrefix, structural := token[:64], token[64:]
	fps := make([]Fingerprints, len(profiles))
	for i, p := range profiles {
		fps[i] = r.NodeFingerprints(p)
	}
	var exactMatches []int
	for i := range profiles {
		if fps[i].Valid() && fps[i].Exact == exactPrefix {
			exactMatches = append(exactMatches, i)
		}
	}
	if len(exactMatches) == 1 {
		return exactMatches[0], IdentityMatchExact, true
	}
	if len(exactMatches) > 1 {
		return 0, IdentityMatchNone, false // duplicate exact node: never first
	}
	if structural == ExactOnlyStructural {
		return 0, IdentityMatchNone, false // exact-only token: no fallback
	}
	var structuralMatches []int
	for i := range profiles {
		if fps[i].Valid() && fps[i].Structural == structural {
			structuralMatches = append(structuralMatches, i)
		}
	}
	if len(structuralMatches) == 1 {
		return structuralMatches[0], IdentityMatchStructural, true
	}
	return 0, IdentityMatchNone, false
}

// MatchNodeIdentity is the index-only form of MatchNodeIdentityKind.
func (r *Registry) MatchNodeIdentity(token string, profiles []Profile) (int, bool) {
	idx, _, ok := r.MatchNodeIdentityKind(token, profiles)
	return idx, ok
}
