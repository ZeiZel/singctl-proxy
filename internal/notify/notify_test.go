package notify

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestRunModeStrings(t *testing.T) {
	want := map[RunMode]string{
		RunOff:        "OFF",
		RunProxy:      "PROXY",
		RunVPN:        "VPN",
		RunStopping:   "STOPPING",
		RunProtecting: "PROTECTING",
		RunVPNLost:    "VPN-LOST",
	}
	for mode, s := range want {
		if got := mode.String(); got != s {
			t.Errorf("RunMode(%d).String() = %q, want %q", mode, got, s)
		}
	}
}

func TestSettingsVPNFailClosedJSONCompatibility(t *testing.T) {
	// Older clients omit the field: decode as nil (leave preference unchanged).
	var old Settings
	if err := json.Unmarshal([]byte(`{"SocksPort":1080,"AutostartMode":"off"}`), &old); err != nil {
		t.Fatal(err)
	}
	if old.VPNFailClosed != nil {
		t.Fatalf("omitted VPNFailClosed = %v, want nil", *old.VPNFailClosed)
	}
	// Explicit false must survive as non-nil so it can turn the opt-in off.
	var off Settings
	if err := json.Unmarshal([]byte(`{"VPNFailClosed":false}`), &off); err != nil {
		t.Fatal(err)
	}
	if off.VPNFailClosed == nil || *off.VPNFailClosed {
		t.Fatalf("explicit false VPNFailClosed = %v, want non-nil false", off.VPNFailClosed)
	}
	on := true
	data, err := json.Marshal(Settings{VPNFailClosed: &on})
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), `"VPNFailClosed":true`) {
		t.Fatalf("marshalled settings = %s, want PascalCase VPNFailClosed true", data)
	}
}
