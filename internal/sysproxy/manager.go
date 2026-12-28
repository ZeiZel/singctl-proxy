package sysproxy

import (
	"errors"
	"fmt"
	"net"
	"slices"
	"strings"
	"sync"
	"syscall"
	"time"
)

// ErrUnsupported is returned on platforms without macOS `networksetup` /
// SystemConfiguration support. The Manager may still hold/validate rules in
// memory, but applying them never fakes success.
var ErrUnsupported = errors.New("sysproxy: macOS system proxy is not supported on this platform")

// Status is the daemon-facing snapshot the SYSPROXY-STATUS control command
// returns.
type Status struct {
	Mode Mode `json:"mode"`
	// SavedMode is the configured/desired mode even while the proxy is
	// stopped (Mode reports ModeOff with no PAC until Resume applies it).
	SavedMode Mode `json:"saved_mode"`
	// Service is the macOS network service the current config targets.
	Service string `json:"service"`
	// PACURL is the localhost URL the PAC is served from, "" in ModeOff or
	// before Apply has ever run in a non-off mode.
	PACURL string `json:"pac_url,omitempty"`
	// PACServerUp reports whether the PAC server is currently reachable.
	PACServerUp bool `json:"pac_server_up"`
	// DomainCount is len(Proxy) in ModeInclude, len(Direct) in ModeExclude
	// (after normalization/dedup), 0 in ModeOff.
	DomainCount int `json:"domain_count"`
}

// Manager owns the current Config, the injected NetworkSetup port, and the
// in-process PAC server, and is the only thing in this package that actually
// changes macOS proxy state. See the package doc's SAFETY note: a freshly
// constructed Manager has touched nothing — Apply/Import only run when a
// caller explicitly asks.
type Manager struct {
	ns     NetworkSetup
	server *pacServer
	diag   PortDiagnostics

	mu      sync.Mutex
	cfg     Config
	overlay PACOverlay
	// Keep the desired rules separate from the network state we own.
	previous *State // pre-activation settings, preserved through live edits
	paused   bool   // the runtime has no local listeners
	released *State // detect user changes between Off and the next start
}

// NewManager returns a Manager backed by ns, starting from DefaultConfig()
// (ModeOff) and with no system state touched yet. It has no PortDiagnostics
// until WithPortDiagnostics is called — see that method's doc for what a
// Manager without one still does (and doesn't do).
func NewManager(ns NetworkSetup) *Manager {
	return &Manager{ns: ns, server: newPACServer(), cfg: DefaultConfig()}
}

// WithPortDiagnostics attaches diag — used to name a pinned PAC port's
// holder on a failed bind (see diagnoseBindError) and to back ReclaimPort.
// Optional: a Manager with none behaves exactly as it did before F1 — a
// bind-failure error carries no pid/path detail, and ReclaimPort refuses
// outright rather than doing anything. Returns m so callers can chain it
// onto NewManager. Not safe to call concurrently with Apply/ReclaimPort.
func (m *Manager) WithPortDiagnostics(diag PortDiagnostics) *Manager {
	m.diag = diag
	return m
}

// StageRoutingOverlay stores the runtime-only PAC overlay without applying
// anything. The daemon calls this before Restore/Apply so the generated PAC
// and bypass list already reflect the active routing profile.
func (m *Manager) StageRoutingOverlay(o PACOverlay) {
	m.mu.Lock()
	m.overlay = o.clone()
	m.mu.Unlock()
}

// UpdateRoutingOverlay replaces the overlay and, when a PAC is active,
// regenerates and applies it immediately (updating both PAC body and bypass
// list). It is transactional: if applying the new overlay fails, the previous
// overlay is restored and re-applied, and the original failure is returned
// (joined with any rollback failure). While paused/off it only stages the
// overlay for the next start.
func (m *Manager) UpdateRoutingOverlay(o PACOverlay) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	prev := m.overlay
	m.overlay = o.clone()
	if m.paused || m.cfg.Mode == ModeOff {
		return nil
	}
	if err := m.applyLocked(m.cfg); err != nil {
		m.overlay = prev
		if restoreErr := m.applyLocked(m.cfg); restoreErr != nil {
			return fmt.Errorf("%w (restore previous routing overlay: %v)", err, restoreErr)
		}
		return err
	}
	return nil
}

func (m *Manager) effectiveLocked(cfg Config) Config {
	if m.overlay.Empty() {
		cfg.Overlay = nil
		return cfg
	}
	o := m.overlay.clone()
	cfg.Overlay = &o
	return cfg
}

// Config returns the desired rules, including while the runtime is off.
func (m *Manager) Config() Config {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.cfg
}

// ConfigYAML renders Config() as YAML. Retained for callers still on the
// pre-INI wire format; SYSPROXY-CONFIG itself now returns ConfigINI.
func (m *Manager) ConfigYAML() ([]byte, error) {
	return m.Config().YAML()
}

// ConfigINI renders Config() as INI (Config.INI) — the SYSPROXY-CONFIG
// payload.
func (m *Manager) ConfigINI() []byte {
	return m.Config().INI()
}

// Status reports the current mode/service/PAC state — the SYSPROXY-STATUS
// payload.
func (m *Manager) Status() Status {
	m.mu.Lock()
	defer m.mu.Unlock()
	cfg := m.cfg
	if m.paused || cfg.Mode == ModeOff {
		return Status{Mode: ModeOff, SavedMode: cfg.Mode, Service: cfg.Service}
	}
	count := len(normalizeDomains(cfg.Proxy))
	if cfg.Mode == ModeExclude {
		count = len(normalizeDomains(cfg.Direct))
	}
	return Status{
		Mode:        cfg.Mode,
		SavedMode:   cfg.Mode,
		Service:     cfg.Service,
		PACURL:      m.server.url(),
		PACServerUp: m.server.answers(),
		DomainCount: count,
	}
}

// Apply validates rules before touching the network. While paused, stage
// changes for the next start without pointing macOS at an absent listener.
func (m *Manager) Apply(cfg Config) error {
	// Check the injected implementation, not the build OS: unit tests inject
	// portable fake NetworkSetup implementations on every platform.
	if _, unsupported := m.ns.(interface{ unsupported() }); unsupported {
		return ErrUnsupported
	}
	if err := cfg.Validate(); err != nil {
		return err
	}

	m.mu.Lock()
	defer m.mu.Unlock()

	if m.paused {
		m.cfg = cfg
		m.released = nil
		return nil
	}
	return m.applyLocked(cfg)
}

func (m *Manager) applyLocked(cfg Config) error {
	cfg = m.effectiveLocked(cfg)
	switch cfg.Mode {
	case ModeOff:
		if _, err := m.releaseLocked(); err != nil {
			return err
		}
		if err := m.server.close(); err != nil {
			return fmt.Errorf("sysproxy: stop pac server: %w", err)
		}
		m.previous = nil
	case ModeInclude, ModeExclude:
		pac, err := GeneratePAC(cfg)
		if err != nil {
			return err
		}
		candidate, err := m.server.prepare(cfg.PACPort, []byte(pac))
		if err != nil {
			// 21080 is the port used by the pre-2.0 standalone LaunchAgent
			// and is still present in older imported INI/YAML configs. Keep
			// explicit non-legacy pins strict and actionable, but migrate this
			// known legacy pin to an OS-assigned port without touching its
			// holder. The effective config is persisted by the caller, and the
			// actual URL is published through Status/NetworkSetup below.
			if cfg.PACPort != LegacyPACPort || !errors.Is(err, syscall.EADDRINUSE) {
				return m.diagnoseBindError(cfg.PACPort, err)
			}
			var fallbackErr error
			candidate, fallbackErr = m.server.prepare(0, []byte(pac))
			if fallbackErr != nil {
				return m.diagnoseBindError(cfg.PACPort, err)
			}
			cfg.PACPort = 0
		}
		newURL := m.server.candidateURL(candidate)
		before, err := m.ns.Status(cfg.Service)
		if err != nil {
			m.server.abort(candidate)
			return fmt.Errorf("sysproxy: read settings before applying PAC: %w", err)
		}
		rollback := func(cause error) error {
			restoreErr := m.restoreSettings(cfg.Service, before)
			m.server.abort(candidate)
			if restoreErr != nil {
				return fmt.Errorf("%w (rollback failed: %v)", cause, restoreErr)
			}
			return cause
		}
		active := State{AutoProxyEnabled: true, AutoProxyURL: newURL,
			BypassDomains: bypassDomainsForConfig(cfg)}
		if err := m.activate(cfg.Service, active); err != nil {
			return rollback(err)
		}
		if m.previous != nil && m.cfg.Service != cfg.Service {
			if _, err := m.releaseLocked(); err != nil {
				return rollback(err)
			}
		}
		if m.previous == nil || m.cfg.Service != cfg.Service || before.AutoProxyURL != m.server.url() {
			m.previous = &before
		}
		m.server.commit(candidate, []byte(pac))
	}

	m.cfg = cfg
	m.released = nil
	return nil
}

// The macOS shipping build edits just the Proxies dictionary. Applying the
// entire service using networksetup resets temporary DNS supplied by VPNs.
type proxyStateWriter interface {
	SetProxyState(service string, state State) error
}

func (m *Manager) activate(service string, state State) error {
	if writer, ok := m.ns.(proxyStateWriter); ok {
		return writer.SetProxyState(service, state)
	}
	if err := m.ns.DisableWebProxy(service); err != nil {
		return fmt.Errorf("sysproxy: disable manual web proxy: %w", err)
	}
	if err := m.ns.SetAutoProxyURL(service, state.AutoProxyURL); err != nil {
		return fmt.Errorf("sysproxy: set auto proxy url: %w", err)
	}
	if err := m.ns.SetBypassDomains(service, state.BypassDomains); err != nil {
		return fmt.Errorf("sysproxy: set bypass domains: %w", err)
	}
	return nil
}

// Restore manual proxy switches without modifying addresses or credentials.
func (m *Manager) restoreSettings(service string, state State) error {
	if writer, ok := m.ns.(proxyStateWriter); ok {
		return writer.SetProxyState(service, state)
	}
	var pacErr error
	if state.AutoProxyURL != "" {
		pacErr = m.ns.SetAutoProxyURL(service, state.AutoProxyURL)
	}
	if !state.AutoProxyEnabled || state.AutoProxyURL == "" {
		pacErr = errors.Join(pacErr, m.ns.DisableAutoProxy(service))
	}
	return errors.Join(pacErr,
		m.ns.SetWebProxyStates(service, state.WebProxyEnabled, state.SecureWebProxyEnabled),
		m.ns.SetBypassDomains(service, state.BypassDomains))
}

func sameSettings(a, b State) bool {
	return a.AutoProxyEnabled == b.AutoProxyEnabled && a.AutoProxyURL == b.AutoProxyURL &&
		a.WebProxyEnabled == b.WebProxyEnabled && a.SecureWebProxyEnabled == b.SecureWebProxyEnabled &&
		slices.Equal(a.BypassDomains, b.BypassDomains)
}

// releaseLocked returns the settings expected on the next start. A different
// PAC URL means another app took ownership. Do not write to that service.
func (m *Manager) releaseLocked() (*State, error) {
	if m.previous == nil {
		return nil, nil
	}
	service := m.cfg.Service
	current, err := m.ns.Status(service)
	if err != nil {
		return nil, fmt.Errorf("sysproxy: read settings on %s: %w", service, err)
	}
	target := *m.previous
	if current.AutoProxyURL != m.server.url() || !current.AutoProxyEnabled {
		return &target, nil
	}
	if !slices.Equal(current.BypassDomains, bypassDomainsForConfig(m.cfg)) {
		target.BypassDomains = current.BypassDomains
	}
	target.WebProxyEnabled = target.WebProxyEnabled || current.WebProxyEnabled
	target.SecureWebProxyEnabled = target.SecureWebProxyEnabled || current.SecureWebProxyEnabled
	if err := m.restoreSettings(service, target); err != nil {
		// Keep the currently served PAC usable until a retry succeeds.
		return nil, errors.Join(fmt.Errorf("sysproxy: restore settings on %s: %w", service, err),
			m.restoreSettings(service, current))
	}
	if _, exact := m.ns.(proxyStateWriter); !exact && target.AutoProxyURL == "" {
		// networksetup retains the most recent URL while disabled.
		target.AutoProxyURL = current.AutoProxyURL
	}
	return &target, nil
}

// Suspend releases the service and PAC listener but keeps the user's rules.
func (m *Manager) Suspend() error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.paused {
		return nil
	}
	released, err := m.releaseLocked()
	if err != nil {
		return err
	}
	m.released = released
	m.previous = nil
	m.paused = true
	return m.server.close()
}

// Resume is called only after the proxy starts. Explicit network edits made
// during the pause take precedence over automatically reapplying the PAC.
func (m *Manager) Resume() error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.paused {
		return nil
	}
	if m.released != nil {
		current, err := m.ns.Status(m.cfg.Service)
		if err != nil {
			return err
		}
		if !sameSettings(current, *m.released) {
			m.cfg.Mode = ModeOff
		}
	}
	if err := m.applyLocked(m.cfg); err != nil {
		return err
	}
	m.paused = false
	return nil
}

// Restore loads the persisted rules on daemon startup. A persisted ModeOff
// is inert. Until the proxy starts, clean up a stale PAC left behind by an
// older singctl using only conservative, reversible evidence.
func (m *Manager) Restore(cfg Config) error {
	if err := cfg.Validate(); err != nil {
		return err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	cfg = m.effectiveLocked(cfg)
	if cfg.Mode == ModeOff && m.previous == nil {
		m.cfg = cfg
		return nil
	}
	if m.paused {
		m.cfg = cfg
		m.released = nil
		return m.cleanupStalePAC(cfg)
	}
	if err := m.cleanupStalePAC(cfg); err != nil {
		return err
	}
	return m.applyLocked(cfg)
}

const (
	legacyPACPath = "/proxy.pac"
	// RFC 6335 dynamic (ephemeral) port range; macOS allocates PACPort=0
	// listeners from this high range.
	legacyEphemeralPACPortMin = 49152
	legacyPACDialTimeout      = 250 * time.Millisecond
)

// dialPACProbe is a variable so tests can exercise ambiguous connection
// failures without touching real network configuration.
var dialPACProbe = func(addr string) (net.Conn, error) {
	return net.DialTimeout("tcp", addr, legacyPACDialTimeout)
}

// legacyEphemeralPACAddress accepts only the canonical URL emitted by singctl's
// in-process PAC server on an OS-assigned high port. Alternate loopback
// spellings, userinfo, queries, fragments, other paths, leading zeroes and
// ordinary/fixed ports all remain unowned.
func legacyEphemeralPACAddress(rawURL string) (string, bool) {
	const prefix = "http://127.0.0.1:"
	if !strings.HasPrefix(rawURL, prefix) || !strings.HasSuffix(rawURL, legacyPACPath) {
		return "", false
	}
	portText := rawURL[len(prefix) : len(rawURL)-len(legacyPACPath)]
	if portText == "" || portText[0] == '0' {
		return "", false
	}
	port := 0
	for i := 0; i < len(portText); i++ {
		if portText[i] < '0' || portText[i] > '9' {
			return "", false
		}
		port = port*10 + int(portText[i]-'0')
		if port > 65535 {
			return "", false
		}
	}
	if port < legacyEphemeralPACPortMin {
		return "", false
	}
	return fmt.Sprintf("127.0.0.1:%d", port), true
}

func pacEndpointRefused(addr string) bool {
	conn, err := dialPACProbe(addr)
	if err == nil {
		conn.Close()
		return false
	}
	return errors.Is(err, syscall.ECONNREFUSED)
}

// Older versions kept the PAC enabled after stopping the proxy. A live
// listener or an ambiguous connection error means we cannot claim the
// endpoint.
func (m *Manager) cleanupStalePAC(cfg Config) error {
	if cfg.Mode == ModeOff {
		return nil
	}
	if cfg.PACPort == 0 {
		return m.cleanupLegacyEphemeralPAC(cfg)
	}
	current, err := m.ns.Status(cfg.Service)
	if err != nil {
		return err
	}
	addr := fmt.Sprintf("127.0.0.1:%d", cfg.PACPort)
	if !current.AutoProxyEnabled || current.AutoProxyURL != "http://"+addr+legacyPACPath ||
		!slices.Equal(current.BypassDomains, bypassDomainsForConfig(cfg)) {
		return nil
	}
	if !pacEndpointRefused(addr) {
		return nil
	}
	if writer, ok := m.ns.(proxyStateWriter); ok {
		current.AutoProxyEnabled = false
		current.AutoProxyURL = ""
		current.BypassDomains = nil
		return writer.SetProxyState(cfg.Service, current)
	}
	if err := m.ns.DisableAutoProxy(cfg.Service); err != nil {
		return err
	}
	if len(current.BypassDomains) != 0 {
		return m.ns.SetBypassDomains(cfg.Service, nil)
	}
	return nil
}

// cleanupLegacyEphemeralPAC migrates the dead URL left by 1.16.2's default
// PACPort=0 run. The URL has no ownership marker, so every signal must agree:
// canonical loopback URL/path on a high port, enabled auto config with no
// manual web proxy, a nonempty bypass list exactly matching the saved rules,
// and a connection attempt that fails specifically with ECONNREFUSED. Even
// then ownership is an inference: another local process could have left the
// same URL, path, bypass list and closed high port. Any ambiguity leaves the
// settings untouched. When it does match, only the enable switch is turned
// off; the exact URL and bypass list stay in place (disabled) for
// reversibility and so Off preserves them.
func (m *Manager) cleanupLegacyEphemeralPAC(cfg Config) error {
	current, err := m.ns.Status(cfg.Service)
	if err != nil {
		return err
	}
	if !current.AutoProxyEnabled || current.WebProxyEnabled || current.SecureWebProxyEnabled {
		return nil
	}
	savedBypass := bypassDomainsForConfig(cfg)
	// With an active routing overlay the OS bypass list is intentionally
	// suppressed (empty). That empty list is still the exact value singctl
	// installed, so it must not prevent recognizing our own dead ephemeral
	// PAC after a crash/restart. Without overlay, keep the original non-empty
	// evidence requirement.
	if (len(savedBypass) == 0 && (cfg.Overlay == nil || cfg.Overlay.Empty())) ||
		!slices.Equal(current.BypassDomains, savedBypass) {
		return nil
	}
	addr, ok := legacyEphemeralPACAddress(current.AutoProxyURL)
	if !ok || !pacEndpointRefused(addr) {
		return nil
	}
	if writer, ok := m.ns.(proxyStateWriter); ok {
		current.AutoProxyEnabled = false
		return writer.SetProxyState(cfg.Service, current)
	}
	return m.ns.DisableAutoProxy(cfg.Service)
}

// Import decodes a SYSPROXY-IMPORT payload (see DecodeImport: an INI Config,
// a full legacy YAML Config, or a plain domain list that updates only the
// current config's Proxy — see Config.ApplyImport) and Applies the result.
// Like Apply, a payload that decodes to an invalid config touches nothing.
func (m *Manager) Import(data []byte) error {
	imported, full, err := DecodeImport(data)
	if err != nil {
		return err
	}
	return m.Apply(m.Config().ApplyImport(imported, full))
}

// Close shuts down the PAC server, if running. Best-effort; safe to call
// multiple times or never (the daemon's process exit reclaims the socket
// either way).
func (m *Manager) Close() error {
	return m.server.close()
}

// diagnoseBindError enriches a failed PAC-server bind with who holds the
// port and, when that's verifiably singctl's own legacy PAC LaunchAgent,
// exactly how to remove it — F1 item 3 in docs/v2-spec.md. port == 0 (the
// new default — "let the OS pick") never reaches here: an ephemeral bind
// cannot lose a race for a specific port, so bindErr is only ever the result
// of a caller explicitly pinning PACPort.
//
// With no PortDiagnostics attached (m.diag == nil) this just returns bindErr
// unchanged — the plain, pre-F1 "address already in use" error — rather than
// failing to report anything at all.
func (m *Manager) diagnoseBindError(port int, bindErr error) error {
	if m.diag == nil {
		return bindErr
	}
	holder, ok, err := m.diag.HolderOf(port)
	if err != nil || !ok {
		// Couldn't identify the holder (lookup unsupported, raced with the
		// bind, or errored) — the plain bind error is still better than
		// nothing, and is not itself a reason to fail differently.
		return bindErr
	}
	detail := fmt.Sprintf(" (held by pid %d: %s)", holder.PID, holder.Path)
	if present, owned, path, lerr := m.diag.LegacyPACAgent(); lerr == nil && present && owned {
		detail += fmt.Sprintf(
			"; this is singctl's own legacy PAC LaunchAgent (%s) — remove it by running "+
				"`launchctl bootout gui/$(id -u)/com.singctl.pacserver` and deleting that file, "+
				"or send the SYSPROXY-RECLAIM-PORT control command to have singctl do it",
			path,
		)
	}
	return fmt.Errorf("%w%s", bindErr, detail)
}

// ReclaimPort removes singctl's own legacy PAC LaunchAgent — the standalone
// mac-proxy utility's (and singctl's own pre-2.0 `make pac-server` target's)
// com.singctl.pacserver LaunchAgent, which can hold the exact port singctl's
// in-process PAC server wants (F1 item 4 in docs/v2-spec.md). It ONLY
// proceeds when the on-disk plist verifiably matches singctl's own legacy
// shape (IsLegacyPACAgentPlist, via PortDiagnostics.LegacyPACAgent) — never
// for a foreign LaunchAgent, even one occupying the same port. This is never
// called automatically (in particular, never from Apply/diagnoseBindError);
// it only runs in response to an explicit user action — the daemon's
// SYSPROXY-RECLAIM-PORT control command.
func (m *Manager) ReclaimPort() error {
	if m.diag == nil {
		return errors.New("sysproxy: reclaim port: no port diagnostics available")
	}
	present, owned, path, err := m.diag.LegacyPACAgent()
	if err != nil {
		return fmt.Errorf("sysproxy: reclaim port: %w", err)
	}
	if !present {
		return errors.New("sysproxy: reclaim port: no legacy PAC LaunchAgent found — nothing to remove")
	}
	if !owned {
		return fmt.Errorf("sysproxy: reclaim port: %s does not match singctl's own legacy PAC agent shape — refusing to touch a LaunchAgent that isn't verifiably ours", path)
	}
	return m.diag.RemoveLegacyPACAgent()
}

// bypassDomainsForConfig returns the OS bypass list for cfg. When a routing
// overlay is active it returns nil: OS bypass matching happens outside the
// PAC, so a direct wildcard such as "*.ru" would otherwise bypass a routing
// profile's block/proxy override. The PAC itself still returns DIRECT for the
// direct rules, so no direct match is lost.
func bypassDomainsForConfig(cfg Config) []string {
	if cfg.Overlay != nil && !cfg.Overlay.Empty() {
		return nil
	}
	return bypassDomainsFor(cfg.Direct)
}

// bypassDomainsFor extracts the domain/glob-shaped entries from a Direct
// rule list for NetworkSetup.SetBypassDomains — CIDR entries are dropped:
// macOS bypass lists take hosts/domains, not CIDRs (see Manager.Apply).
func bypassDomainsFor(direct []string) []string {
	domains, globs, _, _ := classifyRules(direct)
	if len(domains) == 0 && len(globs) == 0 {
		return nil
	}
	out := make([]string, 0, len(domains)+len(globs))
	out = append(out, domains...)
	out = append(out, globs...)
	return out
}
