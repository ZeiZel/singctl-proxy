//go:build !darwin

package procproxy

// NewRouter on platforms without a native per-app backend (non-macOS) returns
// the env-injection fallback: Launch starts a child with proxy env set; per-PID
// routing of existing processes is unsupported. macOS has the system-extension
// router (router_darwin.go); no Linux router is shipped.
func NewRouter(cfg Config) Router { return newEnvRouter(cfg) }
