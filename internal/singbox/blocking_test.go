package singbox

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestGenerateBlockingConfig_StrictBlockAll(t *testing.T) {
	cfg := GenerateBlockingConfig()
	data, err := MarshalIndented(cfg)
	if err != nil {
		t.Fatalf("MarshalIndented: %v", err)
	}
	var doc struct {
		DNS       json.RawMessage  `json:"dns"`
		Inbounds  []map[string]any `json:"inbounds"`
		Outbounds []map[string]any `json:"outbounds"`
		Route     struct {
			Final string `json:"final"`
		} `json:"route"`
	}
	if err := json.Unmarshal(data, &doc); err != nil {
		t.Fatalf("unmarshal blocking config: %v\n%s", err, data)
	}
	if len(doc.DNS) != 0 {
		t.Errorf("blocking config must not configure a DNS resolver, got %s", doc.DNS)
	}
	if len(doc.Inbounds) != 1 || doc.Inbounds[0]["type"] != "tun" {
		t.Fatalf("inbounds = %#v, want one tun", doc.Inbounds)
	}
	in := doc.Inbounds[0]
	if in["auto_route"] != true || in["strict_route"] != true {
		t.Errorf("tun must have auto_route+strict_route: %#v", in)
	}
	addrs, _ := in["address"].([]any)
	joined := ""
	for _, a := range addrs {
		joined += " " + a.(string)
	}
	if !strings.Contains(joined, "198.18.0.1/30") || !strings.Contains(joined, "fdfe:dcba:9876::1/126") {
		t.Errorf("tun addresses = %q, want strict IPv4 + IPv6", joined)
	}
	if len(doc.Outbounds) != 1 || doc.Outbounds[0]["type"] != "block" || doc.Outbounds[0]["tag"] != blockTag {
		t.Fatalf("outbounds = %#v, want only block", doc.Outbounds)
	}
	if doc.Route.Final != blockTag {
		t.Errorf("route.final = %q, want %q", doc.Route.Final, blockTag)
	}
	for _, forbidden := range []string{`"type": "direct"`, `"type": "socks"`, `"type": "vless"`, `"dns"`} {
		if strings.Contains(string(data), forbidden) {
			t.Errorf("blocking config must not contain %s:\n%s", forbidden, data)
		}
	}
}
