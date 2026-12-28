package main

import (
	"flag"
	"fmt"
	"io"
	"strconv"
	"strings"

	"singctl/internal/clashapi"
	"singctl/internal/control"
	"singctl/internal/feature"
	"singctl/internal/proclist"
	"singctl/internal/procproxy"
	"singctl/internal/protocol"
	"singctl/internal/runtime"
)

// keysFeatureDescriptor describes the connection-keys feature for the CLI
// registry. It used to live in internal/link (internal/link.FeatureDescriptor);
// that package is gone, and this is CLI-facing text with no other owner, so it
// lives here next to the flag definitions that use it. reg's scheme list
// drives the doc text so it can never drift from what is actually registered
// (see docs/protocol-modules.md).
func keysFeatureDescriptor(reg *protocol.Registry) feature.Descriptor {
	schemes := reg.Schemes()
	quoted := make([]string, len(schemes))
	for i, s := range schemes {
		quoted[i] = s + "://"
	}
	return feature.Descriptor{
		Name:    "keys",
		Title:   "Keys",
		Summary: "connection server(s)",
		Doc: "One or more share links. The protocol is taken from the link's " +
			"scheme — " + strings.Join(quoted, ", ") + " — so there is nothing to select " +
			"(a WireGuard config is the one exception: it carries no scheme, so it is " +
			"recognised by its [Interface] section instead). " +
			"With multiple keys, sing-box builds a urltest group and automatically picks " +
			"the fastest available server (input order sets priority); the keys need not " +
			"share a protocol.\n\n" +
			"A subscription (--sub) is a panel URL returning a list of such links. " +
			"Its servers are owned by the subscription: they are refreshed automatically " +
			"and cannot be renamed or deleted individually, because the next refresh " +
			"would undo that. Manual keys and subscription servers coexist.",
		Flags: []feature.FlagSpec{
			{Names: []string{"k", "key"}, Placeholder: "<vless://... | ss://... | ...>",
				Usage: "share link; repeat for multiple servers (failover)",
				Env:   []string{"SINGCTL_KEY", "SINGCTL_KEYS"}, Repeatable: true},
			{Names: []string{"sub"}, Placeholder: "<https://...>",
				Usage: "subscription URL to fetch keys from; repeat for several",
				Env:   []string{"SINGCTL_SUB"}, Repeatable: true},
			{Names: []string{"no-save"}, Usage: "do not save the key to ~/.config/singctl"},
		},
	}
}

// Environment variables (also read from a .env file via godotenv) that provide
// defaults for the corresponding flags.
const (
	envKey         = "SINGCTL_KEY"
	envKeys        = "SINGCTL_KEYS"
	envSubs        = "SINGCTL_SUB"
	envPort        = "SINGCTL_PORT"
	envClashAPI    = "SINGCTL_CLASH_API"
	envClashSecret = "SINGCTL_CLASH_SECRET"

	defaultClashAPI = "127.0.0.1:9090"
)

// stringList is a repeatable string flag: each occurrence appends a value, so
// -k can be given several times (failover priority follows the order).
type stringList []string

func (s *stringList) String() string { return strings.Join(*s, ",") }
func (s *stringList) Set(v string) error {
	*s = append(*s, v)
	return nil
}

// --- feature modules: each owns its flags + parsed values + a descriptor ---

// keysModule: -k/--key, --no-save (feature: protocol keys).
type keysModule struct {
	reg    *protocol.Registry
	keys   stringList
	subs   stringList
	noSave bool
}

func (m *keysModule) Descriptor() feature.Descriptor { return keysFeatureDescriptor(m.reg) }
func (m *keysModule) Bind(fs *flag.FlagSet) {
	fs.Var(&m.keys, "k", "")
	fs.Var(&m.keys, "key", "share link (vless/vmess/trojan/ss/hysteria2/hysteria/tuic/anytls); repeat for failover")
	fs.Var(&m.subs, "sub", "subscription URL (https://…) to fetch keys from; repeat for several")
	fs.BoolVar(&m.noSave, "no-save", false, "do not persist the key")
}
func (m *keysModule) applyEnv(getenv func(string) string) {
	if len(m.subs) == 0 {
		if v := strings.TrimSpace(getenv(envSubs)); v != "" {
			m.subs = append(m.subs, v)
		}
	}
	if len(m.keys) > 0 {
		return
	}
	if v := strings.TrimSpace(getenv(envKeys)); v != "" {
		m.keys = append(m.keys, v) // ParseLinks splits a multi-link blob
		return
	}
	if v := strings.TrimSpace(getenv(envKey)); v != "" {
		m.keys = append(m.keys, v)
	}
}
func (m *keysModule) combined() string { return strings.Join(m.keys, "\n") }

// subscriptions returns the subscription URLs given on the command line or in
// the environment, trimmed and de-duplicated.
func (m *keysModule) subscriptions() []string {
	seen := make(map[string]bool, len(m.subs))
	out := make([]string, 0, len(m.subs))
	for _, raw := range m.subs {
		for _, u := range strings.FieldsFunc(raw, func(r rune) bool {
			return r == '\n' || r == '\r' || r == '\t' || r == ' ' || r == ';' || r == ','
		}) {
			if u = strings.TrimSpace(u); u != "" && !seen[u] {
				seen[u] = true
				out = append(out, u)
			}
		}
	}
	return out
}

// proxyModule: -p/--proxy, --vpn, --port, --headless, -l/--logs (feature: mode).
type proxyModule struct {
	proxy         bool
	vpn           bool
	headless      bool
	logs          bool
	verbose       bool
	daemon        bool
	port          int
	vpnFailClosed bool
}

func (m *proxyModule) Descriptor() feature.Descriptor { return runtime.FeatureDescriptor() }
func (m *proxyModule) Bind(fs *flag.FlagSet) {
	fs.BoolVar(&m.proxy, "p", false, "")
	fs.BoolVar(&m.proxy, "proxy", false, "enable proxy mode on start")
	fs.BoolVar(&m.vpn, "vpn", false, "enable VPN (TUN) mode on start")
	fs.IntVar(&m.port, "port", 0, "local SOCKS proxy port (HTTP listens on port+1)")
	fs.BoolVar(&m.headless, "headless", false, "run without the terminal UI")
	fs.BoolVar(&m.logs, "l", false, "")
	fs.BoolVar(&m.logs, "logs", false, "stream sing-box logs to stdout")
	fs.BoolVar(&m.verbose, "verbose", false, "verbose sing-box logging (level=info; default is quiet warn)")
	fs.BoolVar(&m.daemon, "daemon", false, "run detached in the background and exit (manage with --status/--stop)")
	if runtime.FailClosedSupported {
		fs.BoolVar(&m.vpnFailClosed, "vpn-fail-closed", false, "opt in (macOS): on unexpected VPN loss start a best-effort blocking TUN instead of proxy fallback; only packets reaching it are rejected (no all-traffic/DNS guarantee, no protection if singctl stops)")
	}
}
func (m *proxyModule) applyEnv(getenv func(string) string) error {
	if m.port == 0 {
		if raw := strings.TrimSpace(getenv(envPort)); raw != "" {
			p, err := strconv.Atoi(raw)
			if err != nil {
				return fmt.Errorf("%s: invalid port %q", envPort, raw)
			}
			m.port = p
		}
	}
	return nil
}
func (m *proxyModule) validate() error {
	if m.vpn && m.proxy {
		return fmt.Errorf("--vpn and --proxy are mutually exclusive")
	}
	if m.vpnFailClosed && !runtime.FailClosedSupported {
		return fmt.Errorf("--vpn-fail-closed is supported only on macOS")
	}
	// port+1 is the http listener, so 65534 is the highest usable socks port.
	if m.port != 0 && (m.port < 1 || m.port > 65534) {
		return fmt.Errorf("--port must be in range 1..65534, got %d", m.port)
	}
	return nil
}

// obsModule: --clash-api, --no-clash-api, --clash-secret, --urltest-* (Clash API).
type obsModule struct {
	clashAPI         string
	noClash          bool
	clashSecret      string
	urltestURL       string
	urltestInterval  string
	urltestTolerance int
}

func (m *obsModule) Descriptor() feature.Descriptor { return clashapi.FeatureDescriptor() }
func (m *obsModule) Bind(fs *flag.FlagSet) {
	fs.StringVar(&m.clashAPI, "clash-api", defaultClashAPI, "Clash API address host:port (connection logging + latency)")
	fs.BoolVar(&m.noClash, "no-clash-api", false, "disable the Clash API")
	fs.StringVar(&m.clashSecret, "clash-secret", "", "Clash API secret (default: random per run)")
	fs.StringVar(&m.urltestURL, "urltest-url", "", "failover probe URL (default: gstatic generate_204)")
	fs.StringVar(&m.urltestInterval, "urltest-interval", "", "failover probe interval (default: 3m)")
	fs.IntVar(&m.urltestTolerance, "urltest-tolerance", 0, "failover switch hysteresis in ms (default: 50)")
}
func (m *obsModule) applyEnv(getenv func(string) string) {
	if m.clashSecret == "" {
		m.clashSecret = strings.TrimSpace(getenv(envClashSecret))
	}
	// Env overrides the address only when the flag is still at its default.
	if v := strings.TrimSpace(getenv(envClashAPI)); v != "" && m.clashAPI == defaultClashAPI {
		m.clashAPI = v
	}
}
func (m *obsModule) effectiveClashAPI() string {
	if m.noClash {
		return ""
	}
	return m.clashAPI
}

// procModule: --route-pid, --restart-pid, --launch (per-process proxying).
type procModule struct {
	routePIDRaw   stringList
	restartPIDRaw stringList
	launch        bool
	launchArgv    []string
}

func (m *procModule) Descriptor() feature.Descriptor { return procproxy.FeatureDescriptor() }
func (m *procModule) Bind(fs *flag.FlagSet) {
	fs.Var(&m.routePIDRaw, "route-pid", "PID to route through the proxy (macOS system extension; repeatable)")
	fs.Var(&m.restartPIDRaw, "restart-pid", "PID to restart in proxy mode (repeatable)")
	fs.BoolVar(&m.launch, "launch", false, "run the trailing command through the proxy (use: --launch -- cmd args)")
}
func (m *procModule) routePIDs() ([]int, error)   { return parsePIDs("--route-pid", m.routePIDRaw) }
func (m *procModule) restartPIDs() ([]int, error) { return parsePIDs("--restart-pid", m.restartPIDRaw) }
func (m *procModule) validate() error {
	if m.launch && len(m.launchArgv) == 0 {
		return fmt.Errorf("--launch needs a command, e.g. --launch -- curl https://...")
	}
	if _, err := m.routePIDs(); err != nil {
		return err
	}
	if _, err := m.restartPIDs(); err != nil {
		return err
	}
	return nil
}

// controlModule: --attach, --stop, --status (manage a running instance).
type controlModule struct {
	attach         bool
	stop           bool
	status         bool
	routingImport  string
	routingStatus  bool
	routingRefresh bool
	routingRemove  bool
}

func (m *controlModule) Descriptor() feature.Descriptor { return control.FeatureDescriptor() }
func (m *controlModule) Bind(fs *flag.FlagSet) {
	fs.BoolVar(&m.attach, "attach", false, "follow the logs of a running singctl instance")
	fs.BoolVar(&m.stop, "stop", false, "stop a running singctl instance")
	fs.BoolVar(&m.status, "status", false, "print the status of a running singctl instance")
	fs.StringVar(&m.routingImport, "routing-import", "", "enable a Happ routing profile: preset, https://…, or happ://routing/onadd/…")
	fs.BoolVar(&m.routingStatus, "routing-status", false, "show the active routing profile, snapshot and freshness")
	fs.BoolVar(&m.routingRefresh, "routing-refresh", false, "manually refresh the active routing profile and geodata")
	fs.BoolVar(&m.routingRemove, "routing-remove", false, "remove the active routing profile and its snapshots")
}

func (m *controlModule) hasRoutingAction() bool {
	return m.routingImport != "" || m.routingStatus || m.routingRefresh || m.routingRemove
}

// rootModule: global flags --version/-v, --man, --env-file.
type rootModule struct {
	version bool
	man     bool
	envFile string
	yes     bool
}

func (m *rootModule) Descriptor() feature.Descriptor {
	return feature.Descriptor{
		Name: "global", Title: "Global", Summary: "version / help / environment",
		Flags: []feature.FlagSpec{
			{Names: []string{"v", "version"}, Usage: "print version and exit"},
			{Names: []string{"man"}, Usage: "print the man page and exit"},
			{Names: []string{"y", "yes"}, Usage: "skip confirmation for destructive actions (--stop/--restart-pid)"},
			{Names: []string{"env-file"}, Placeholder: "<path>", Usage: "load environment variables from a file (default: ./.env)"},
		},
	}
}
func (m *rootModule) Bind(fs *flag.FlagSet) {
	fs.BoolVar(&m.version, "v", false, "")
	fs.BoolVar(&m.version, "version", false, "print version and exit")
	fs.BoolVar(&m.man, "man", false, "print the man page (roff) and exit")
	fs.BoolVar(&m.yes, "y", false, "")
	fs.BoolVar(&m.yes, "yes", false, "skip confirmation prompts for destructive actions")
	fs.StringVar(&m.envFile, "env-file", "", "load environment from this file (default: ./.env if present)")
}

// docModule is a doc-only module (no flags): contributes a descriptor for help/man.
type docModule struct{ d feature.Descriptor }

func (m docModule) Descriptor() feature.Descriptor { return m.d }
func (m docModule) Bind(*flag.FlagSet)             {}

// --- aggregate CLI ---

// cli aggregates the feature modules and the registry that documents + binds them.
type cli struct {
	reg   *feature.Registry
	keys  keysModule
	proxy proxyModule
	obs   obsModule
	proc  procModule
	ctl   controlModule
	root  rootModule
}

// buildRegistry wires the modules into a registry in help-display order.
func (c *cli) buildRegistry(protoReg *protocol.Registry) {
	c.keys.reg = protoReg
	c.reg = feature.New("singctl",
		"Proxy / VPN client on an embedded sing-box core",
		"sudo singctl [flags]").
		Add(&c.keys).
		Add(&c.proxy).
		Add(&c.obs).
		Add(&c.proc).
		Add(&c.ctl).
		Add(&c.root).
		Add(docModule{proclist.FeatureDescriptor()})
}

// parseCLI builds the registry, binds + parses flags, captures trailing argv and
// validates. flag.ErrHelp is returned for -h/--help. protoReg is the protocol
// registry (injected from the composition root in main) that drives the
// --key/--help text (see keysFeatureDescriptor).
func parseCLI(args []string, out io.Writer, protoReg *protocol.Registry) (*cli, error) {
	c := &cli{}
	c.buildRegistry(protoReg)
	fs := flag.NewFlagSet("singctl", flag.ContinueOnError)
	fs.SetOutput(out)
	c.reg.Bind(fs)
	fs.Usage = func() { c.reg.Help(out) }
	if err := fs.Parse(args); err != nil {
		return nil, err
	}
	// Trailing args (after `--launch --`) form the command to launch.
	c.proc.launchArgv = fs.Args()
	if !c.proc.launch && len(c.proc.launchArgv) > 0 {
		return nil, fmt.Errorf("unexpected argument %q (see --help)", c.proc.launchArgv[0])
	}
	return c, c.validate()
}

// applyEnv fills missing settings from the environment (flags always win).
func (c *cli) applyEnv(getenv func(string) string) error {
	c.keys.applyEnv(getenv)
	if err := c.proxy.applyEnv(getenv); err != nil {
		return err
	}
	c.obs.applyEnv(getenv)
	return c.validate()
}

func (c *cli) validate() error {
	if err := c.proxy.validate(); err != nil {
		return err
	}
	if c.proxy.daemon {
		if c.ctl.attach || c.ctl.stop || c.ctl.status || c.ctl.hasRoutingAction() {
			return fmt.Errorf("--daemon cannot be combined with --attach/--stop/--status/--routing-*")
		}
		if c.keys.noSave {
			return fmt.Errorf("--daemon needs a saved key (the background process loads it); drop --no-save")
		}
	}
	routingActions := 0
	if c.ctl.routingImport != "" {
		routingActions++
	}
	for _, set := range []bool{c.ctl.routingStatus, c.ctl.routingRefresh, c.ctl.routingRemove} {
		if set {
			routingActions++
		}
	}
	if routingActions > 1 {
		return fmt.Errorf("choose only one of --routing-import, --routing-status, --routing-refresh, --routing-remove")
	}
	return c.proc.validate()
}

func parsePIDs(flagName string, raw stringList) ([]int, error) {
	pids := make([]int, 0, len(raw))
	for _, r := range raw {
		p, err := strconv.Atoi(strings.TrimSpace(r))
		if err != nil || p <= 0 {
			return nil, fmt.Errorf("%s: invalid pid %q", flagName, r)
		}
		pids = append(pids, p)
	}
	return pids, nil
}
