package protocol

import (
	"strings"
	"testing"
)

type identityModule struct{}

func (identityModule) Descriptor() Descriptor {
	return Descriptor{Name: "fakeid", Title: "Fake ID", Input: InputLink, Schemes: []string{"fakeid"}}
}

func (identityModule) Parse(raw string) (Profile, error) {
	host := raw
	if i := strings.Index(raw, "@"); i >= 0 {
		host = raw[i+1:]
	}
	if i := strings.Index(host, "#"); i >= 0 {
		host = host[:i]
	}
	return Profile{Protocol: "fakeid", Raw: raw, Params: host}, nil
}

func (identityModule) NodeFingerprints(p Profile) Fingerprints {
	// Params encodes "<structural>|<credential>".
	parts := strings.SplitN(p.Params.(string), "|", 2)
	exact, structural := p.Params.(string), parts[0]
	return EndpointFingerprints(p.Protocol, "host.example", 443, exact, structural)
}

func TestEndpointFingerprints_TokenIsOpaqueAndDistinguishes(t *testing.T) {
	a := EndpointFingerprints("vless", "Example.COM", 443, "uuid-a|path-a", "path-a")
	b := EndpointFingerprints("vless", "example.com", 443, "uuid-a|path-a", "path-a")
	c := EndpointFingerprints("vless", "example.com", 443, "uuid-b|path-a", "path-a")
	d := EndpointFingerprints("vless", "example.com", 443, "uuid-a|path-b", "path-b")
	if a.Token() != b.Token() {
		t.Fatal("same node with host case/spacing difference must produce the same token")
	}
	if a.Exact == c.Exact {
		t.Fatal("credential change must change Exact")
	}
	if a.Structural != c.Structural {
		t.Fatal("credential-only change must keep Structural for unambiguous rotation matching")
	}
	if a.Token() == d.Token() || a.Structural == d.Structural {
		t.Fatal("different transport/path must produce distinct exact and structural fingerprints")
	}
	token := a.Token()
	if !ValidIdentityToken(token) || len(token) != 128 {
		t.Fatalf("token = %q, want valid 128 lower-case hex", token)
	}
	if strings.Contains(token, "example") || strings.Contains(token, "uuid") || strings.Contains(token, "path") {
		t.Fatalf("token leaked raw material: %q", token)
	}
	exactOnly := a.ExactOnlyToken()
	if !ValidIdentityToken(exactOnly) || exactOnly[64:] != ExactOnlyStructural {
		t.Fatalf("exact-only token = %q, want exact + zero structural half", exactOnly)
	}
	if exactOnly[:64] != a.Exact {
		t.Fatalf("exact-only token prefix = %q, want %q", exactOnly[:64], a.Exact)
	}
}

func TestValidIdentityToken_OnlyActual128LowerHexFormat(t *testing.T) {
	valid := strings.Repeat("a1", 64)
	if !ValidIdentityToken(valid) {
		t.Fatal("128 lower-case hex token rejected")
	}
	for _, bad := range []string{
		"",
		strings.Repeat("a1", 32), // old 64-hex coarse format, never released
		strings.Repeat("A1", 64), // upper case
		valid + "0",
		"vless://" + valid,
	} {
		if ValidIdentityToken(bad) {
			t.Errorf("ValidIdentityToken(%q) = true, want false", bad)
		}
	}
}

func TestRegistryNodeIdentity_UsesIdentityProvider(t *testing.T) {
	reg, err := NewRegistry(identityModule{})
	if err != nil {
		t.Fatal(err)
	}
	p, err := reg.Parse("fakeid://uuid-secret@host.example:443#label")
	if err != nil {
		t.Fatal(err)
	}
	got := reg.NodeIdentity(p)
	want := EndpointFingerprints("fakeid", "host.example", 443, "host.example:443", "host.example:443").Token()
	if got != want {
		t.Fatalf("Registry.NodeIdentity = %q, want provider output %q", got, want)
	}
	if !ValidIdentityToken(got) || strings.Contains(got, "secret") || strings.Contains(got, "uuid") {
		t.Fatalf("identity = %q, want opaque 128-hex token", got)
	}
}

func TestRegistryNodeIdentity_FallbackIsOpaqueAndVaried(t *testing.T) {
	reg, err := NewRegistry(noIdentityModule{})
	if err != nil {
		t.Fatal(err)
	}
	p, err := reg.Parse("noid://secret-password@example.com:443#name")
	if err != nil {
		t.Fatal(err)
	}
	got := reg.NodeIdentity(p)
	if !ValidIdentityToken(got) {
		t.Fatalf("fallback identity = %q, want 128 lower-case hex", got)
	}
	if strings.Contains(got, "secret") || strings.Contains(got, "example") {
		t.Fatalf("fallback identity leaked raw input: %q", got)
	}
}

type noIdentityModule struct{}

func (noIdentityModule) Descriptor() Descriptor {
	return Descriptor{Name: "noid", Title: "No ID", Input: InputLink, Schemes: []string{"noid"}}
}

func (noIdentityModule) Parse(raw string) (Profile, error) {
	return Profile{Protocol: "noid", Raw: raw}, nil
}

func TestMatchNodeIdentity_ExactThenUniqueStructuralNeverFirstDuplicate(t *testing.T) {
	reg, err := NewRegistry(identityModule{})
	if err != nil {
		t.Fatal(err)
	}
	profileA := Profile{Protocol: "fakeid", Raw: "fakeid://a", Params: "shared|credA"}
	profileA2 := Profile{Protocol: "fakeid", Raw: "fakeid://a2", Params: "shared|credA"}
	profileB := Profile{Protocol: "fakeid", Raw: "fakeid://b", Params: "shared|credB"}
	rotatedB := Profile{Protocol: "fakeid", Raw: "fakeid://b2", Params: "shared|credB-rotated"}
	uniqueRotated := Profile{Protocol: "fakeid", Raw: "fakeid://u", Params: "other|credU2"}

	tokenA := reg.NodeIdentity(profileA)
	if idx, ok := reg.MatchNodeIdentity(tokenA, []Profile{profileB, profileA}); !ok || idx != 1 {
		t.Fatalf("exact match = (%d,%v), want (1,true)", idx, ok)
	}
	if _, ok := reg.MatchNodeIdentity(tokenA, []Profile{profileA, profileA2}); ok {
		t.Fatal("multiple exact matches must be ambiguous, not first")
	}

	// Structural fallback is allowed only for an actual full token and only
	// when exactly one profile has the matching structural fingerprint.
	fpUnique := reg.NodeFingerprints(uniqueRotated)
	rotatedToken := strings.Repeat("f", 64) + fpUnique.Structural
	if idx, ok := reg.MatchNodeIdentity(rotatedToken, []Profile{profileB, uniqueRotated}); !ok || idx != 1 {
		t.Fatalf("unique structural match = (%d,%v), want (1,true)", idx, ok)
	}
	// Shared structural fingerprint with sibling credential: exact-only token
	// must NOT fall back to sibling; full token fallback would be ambiguous
	// because two profiles share structural.
	exactOnlyB := reg.NodeFingerprints(profileB).ExactOnlyToken()
	if _, ok := reg.MatchNodeIdentity(exactOnlyB, []Profile{profileA}); ok {
		t.Fatal("exact-only token must not fall back to another credential on same structural profile")
	}
	if _, ok := reg.MatchNodeIdentity(exactOnlyB, []Profile{profileB}); !ok {
		t.Fatal("exact-only token should still exact-match its own profile")
	}
	fullB := reg.NodeFingerprints(profileB).Token()
	if _, ok := reg.MatchNodeIdentity(fullB, []Profile{rotatedB, profileA}); ok {
		t.Fatal("shared structural fallback must be refused, never first")
	}
	// Selection token drops fallback whenever structural is shared.
	if got := reg.SelectionIdentityToken(profileB, []Profile{profileA, profileB}); got != exactOnlyB {
		t.Fatalf("SelectionIdentityToken shared = %q, want exact-only %q", got, exactOnlyB)
	}
	if got := reg.SelectionIdentityToken(uniqueRotated, []Profile{profileB, uniqueRotated}); got != fpUnique.Token() {
		t.Fatalf("SelectionIdentityToken unique = %q, want full token %q", got, fpUnique.Token())
	}

	// Old 64-hex coarse tokens and malformed tokens are never accepted.
	if _, ok := reg.MatchNodeIdentity(strings.Repeat("a", 64), []Profile{profileA}); ok {
		t.Fatal("legacy 64-hex token accepted")
	}
}
