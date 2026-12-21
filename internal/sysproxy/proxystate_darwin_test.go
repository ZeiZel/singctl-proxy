//go:build darwin && cgo

package sysproxy

import (
	"reflect"
	"testing"
)

func TestNativeWriterTouchesOnlyProxyKeys(t *testing.T) {
	if _, ok := New().(proxyStateWriter); !ok {
		t.Fatal("shipping adapter falls back to full network reconfiguration")
	}
	settings := State{WebProxyEnabled: true, AutoProxyURL: "https://example.test/office.pac", BypassDomains: []string{"office.test"}}
	want := map[string]any{
		"HTTPEnable": 1, "HTTPSEnable": 0, "ProxyAutoConfigEnable": 0,
		"ProxyAutoConfigURLString": settings.AutoProxyURL, "ExceptionsList": settings.BypassDomains,
	}
	if got := proxyFields(settings); !reflect.DeepEqual(got, want) {
		t.Fatalf("unexpected keys: %v", got)
	}
	if got := proxyFields(State{}); got["ProxyAutoConfigURLString"] != nil || got["ExceptionsList"] != nil {
		t.Fatalf("retained PAC or exceptions: %v", got)
	}
}
