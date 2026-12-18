//go:build darwin && cgo

package sysproxy

/*
#cgo LDFLAGS: -framework SystemConfiguration -framework Foundation -framework CoreFoundation
#include <stdlib.h>
int singctlWriteProxies(const char *service, const char *json);
const char *singctlProxyError(int code);
*/
import "C"

import (
	"encoding/json"
	"fmt"
	"strings"
	"unsafe"
)

// These are the only keys singctl owns. null removes a previously unset
// value. No account data, DNS servers, routes or other proxy types are copied.
func proxyFields(s State) map[string]any {
	toggle := func(on bool) int {
		if on {
			return 1
		}
		return 0
	}
	fields := map[string]any{
		"HTTPEnable":               toggle(s.WebProxyEnabled),
		"HTTPSEnable":              toggle(s.SecureWebProxyEnabled),
		"ProxyAutoConfigEnable":    toggle(s.AutoProxyEnabled),
		"ProxyAutoConfigURLString": nil,
		"ExceptionsList":           nil,
	}
	if s.AutoProxyURL != "" {
		fields["ProxyAutoConfigURLString"] = s.AutoProxyURL
	}
	if len(s.BypassDomains) != 0 {
		fields["ExceptionsList"] = s.BypassDomains
	}
	return fields
}

func (darwinNetworkSetup) SetProxyState(service string, state State) error {
	if strings.ContainsRune(service, 0) {
		return fmt.Errorf("sysproxy: invalid service name")
	}
	data, err := json.Marshal(proxyFields(state))
	if err != nil {
		return err
	}
	name := C.CString(service)
	defer C.free(unsafe.Pointer(name))
	payload := C.CString(string(data))
	defer C.free(unsafe.Pointer(payload))
	if code := C.singctlWriteProxies(name, payload); code != 0 {
		return fmt.Errorf("sysproxy: write proxies on %s: %s (%d)", service, C.GoString(C.singctlProxyError(code)), code)
	}
	return nil
}
