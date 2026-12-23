package all

import (
	"strings"
	"testing"

	"singctl/internal/protocol"
)

func TestNodeIdentity_RenameKeepsExact_CredentialRotationMatchesUnambiguously(t *testing.T) {
	baseRaw := "vless://4ce58870-27d3-489b-87a0-3109db4fb919@Server.Example.com:443?security=reality&pbk=old-key&sid=4d04&sni=cursor.com#Old%20Name"
	base := mustParse(t, baseRaw)
	baseFP := testReg.NodeFingerprints(base)
	baseToken := baseFP.Token()

	renamed := mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@Server.Example.com:443?security=reality&pbk=old-key&sid=4d04&sni=cursor.com#New%20Name")
	if renamedFP := testReg.NodeFingerprints(renamed); renamedFP.Token() != baseToken {
		t.Fatalf("rename changed identity: %q != %q", renamedFP.Token(), baseToken)
	}
	hostCase := mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@server.example.com:443?security=reality&pbk=old-key&sid=4d04&sni=cursor.com#Old%20Name")
	if testReg.NodeIdentity(hostCase) != baseToken {
		t.Fatal("host case changed exact identity token")
	}

	rotatedUUID := mustParse(t, "vless://00000000-0000-0000-0000-000000000001@server.example.com:443?security=reality&pbk=old-key&sid=4d04&sni=cursor.com#Old%20Name")
	rotatedKey := mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@server.example.com:443?security=reality&pbk=new-key&sid=4d04&sni=cursor.com#Old%20Name")
	for _, rotated := range []protocol.Profile{rotatedUUID, rotatedKey} {
		if testReg.NodeIdentity(rotated) == baseToken {
			t.Fatal("credential rotation should change Exact token")
		}
		if testReg.NodeFingerprints(rotated).Structural != baseFP.Structural {
			t.Fatal("credential rotation should keep Structural fingerprint")
		}
		if idx, ok := testReg.MatchNodeIdentity(baseToken, []protocol.Profile{secondProfile(t), rotated}); !ok || idx != 1 {
			t.Fatalf("unambiguous credential rotation match = (%d,%v), want (1,true)", idx, ok)
		}
	}
	// Structural match must never pick one of two rotated candidates.
	if _, ok := testReg.MatchNodeIdentity(baseToken, []protocol.Profile{rotatedUUID, rotatedKey}); ok {
		t.Fatal("ambiguous rotation matched a candidate by position")
	}
	for _, token := range []string{baseToken, baseFP.Exact, baseFP.Structural} {
		if strings.Contains(token, "4ce58870") || strings.Contains(token, "old-key") || strings.Contains(strings.ToLower(token), "server") {
			t.Fatalf("identity leaked raw node fields: %q", token)
		}
	}
}

func secondProfile(t *testing.T) protocol.Profile {
	t.Helper()
	return mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@other.example.com:443#x")
}

func TestNodeIdentity_CollisionsSameHostPortDistinguished(t *testing.T) {
	// Same protocol, host and port, distinct path and credentials.
	pathA := mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@shared.example.com:443?type=ws&security=tls&path=%2Fa&sni=shared.example.com#A")
	pathB := mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@shared.example.com:443?type=ws&security=tls&path=%2Fb&sni=shared.example.com#B")
	credA := mustParse(t, "vless://4ce58870-27d3-489b-87a0-3109db4fb919@shared.example.com:443?type=ws&security=tls&path=%2Fa&sni=shared.example.com#A-cred1")
	credB := mustParse(t, "vless://00000000-0000-0000-0000-000000000001@shared.example.com:443?type=ws&security=tls&path=%2Fa&sni=shared.example.com#A-cred2")

	if testReg.NodeIdentity(pathA) == testReg.NodeIdentity(pathB) {
		t.Fatal("same host:port with different transport path collided")
	}
	if testReg.NodeIdentity(credA) == testReg.NodeIdentity(credB) {
		t.Fatal("same host:port/path with different credentials collided")
	}
	if testReg.NodeFingerprints(pathA).Structural == testReg.NodeFingerprints(pathB).Structural {
		t.Fatal("different transport path should have distinct structural fingerprints")
	}
	if testReg.NodeFingerprints(credA).Structural != testReg.NodeFingerprints(credB).Structural {
		t.Fatal("credential-only difference should share structural fingerprint")
	}

	// Selecting pathB persists its exact unique token; with both loaded,
	// exact matching must pick pathB (index 1), never pathA.
	tokenB := testReg.NodeIdentity(pathB)
	if idx, ok := testReg.MatchNodeIdentity(tokenB, []protocol.Profile{pathA, pathB}); !ok || idx != 1 {
		t.Fatalf("exact match for duplicate endpoint = (%d,%v), want (1,true)", idx, ok)
	}
	// Credential rotation of pathB with pathA still present: structural differs
	// by path, so it remains unambiguous.
	pathBRotated := mustParse(t, "vless://aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee@shared.example.com:443?type=ws&security=tls&path=%2Fb&sni=shared.example.com#B-rotated")
	if idx, ok := testReg.MatchNodeIdentity(tokenB, []protocol.Profile{pathA, pathBRotated}); !ok || idx != 1 {
		t.Fatalf("unambiguous path-scoped rotation = (%d,%v), want (1,true)", idx, ok)
	}
	// Two identical-credential-shape profiles (credA/credB) rotate: structural
	// fingerprint is shared, so matching must be refused, never first.
	credA2 := mustParse(t, "vless://aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee@shared.example.com:443?type=ws&security=tls&path=%2Fa&sni=shared.example.com#A-cred1-rotated")
	if _, ok := testReg.MatchNodeIdentity(testReg.NodeIdentity(credA), []protocol.Profile{credA2, credB}); ok {
		t.Fatal("ambiguous duplicate credentials matched first candidate after rotation")
	}
	// Multiple exact duplicates are also refused (credA and pathA are the
	// same node in every field except their labels).
	if _, ok := testReg.MatchNodeIdentity(testReg.NodeIdentity(credA), []protocol.Profile{credA, pathA}); ok {
		t.Fatal("multiple exact matches must be ambiguous, not first")
	}
}

func TestNodeIdentity_AllBuiltInModulesProduceOpaqueDistinctTokens(t *testing.T) {
	links := []string{
		realLink,
		secondLink,
		hysteria2Link,
		shadowsocksLink,
		trojanLink,
		hysteriaLink,
		tuicLink,
		anytlsLink,
	}
	seen := map[string]string{}
	for _, raw := range links {
		p := mustParse(t, raw)
		id := testReg.NodeIdentity(p)
		if len(id) != 128 {
			t.Errorf("%s: identity length = %d, want 128: %q", p.Label, len(id), id)
		}
		if other, dup := seen[id]; dup {
			t.Errorf("%s and %s share identity %s", other, p.Label, id)
		}
		seen[id] = p.Label
	}
}
