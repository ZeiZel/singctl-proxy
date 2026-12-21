//go:build !darwin

package sysproxy

import (
	"errors"
	"testing"
)

func TestUnsupportedAdapterReturnsExplicitErrors(t *testing.T) {
	if err := NewManager(New()).Apply(Config{}); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("Manager.Apply = %v, want ErrUnsupported", err)
	}
	ns := New()
	if err := ns.SetAutoProxyURL("Wi-Fi", "http://127.0.0.1:1/proxy.pac"); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("SetAutoProxyURL = %v, want ErrUnsupported", err)
	}
	if err := ns.DisableAutoProxy("Wi-Fi"); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("DisableAutoProxy = %v, want ErrUnsupported", err)
	}
	if err := ns.DisableWebProxy("Wi-Fi"); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("DisableWebProxy = %v, want ErrUnsupported", err)
	}
	if err := ns.SetWebProxyStates("Wi-Fi", false, false); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("SetWebProxyStates = %v, want ErrUnsupported", err)
	}
	if err := ns.SetBypassDomains("Wi-Fi", nil); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("SetBypassDomains = %v, want ErrUnsupported", err)
	}
	if _, err := ns.Status("Wi-Fi"); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("Status = %v, want ErrUnsupported", err)
	}
	if _, err := ns.Services(); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("Services = %v, want ErrUnsupported", err)
	}

	diag := NewPortDiagnostics()
	if _, _, err := diag.HolderOf(1); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("HolderOf = %v, want ErrUnsupported", err)
	}
	if _, _, _, err := diag.LegacyPACAgent(); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("LegacyPACAgent = %v, want ErrUnsupported", err)
	}
	if err := diag.RemoveLegacyPACAgent(); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("RemoveLegacyPACAgent = %v, want ErrUnsupported", err)
	}
}
