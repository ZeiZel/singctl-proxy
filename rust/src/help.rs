pub const MAN_PAGE: &str = include_str!("../compat/singctl.1");

pub const HELP_TEXT: &str = r#"singctl — Proxy / VPN client with a native Rust engine and desktop GUI

Usage:
  sudo singctl [flags]

Keys — connection server(s)
  -k, --key <vless://... | ss://... | ...>
                            share link; repeat for multiple servers (failover) (repeatable)
  --sub <https://...>       subscription URL to fetch keys from; repeat for several (repeatable)
  --no-save                 do not save the key to ~/.config/singctl

Mode
  -p, --proxy               enable proxy mode on start
  --vpn                     enable VPN (TUN) mode on start
  --port <n>                local SOCKS proxy port (HTTP listens on port+1)
  --headless                run without the terminal UI
  -l, --logs                stream sing-box logs to stdout
  --verbose                 verbose sing-box logging (level=info; default is quiet warn)
  --daemon                  run detached in the background and exit (manage with --status/--stop)
  --vpn-fail-closed         opt in (macOS): on unexpected VPN loss start a best-effort blocking TUN instead of proxy fallback; only packets reaching it are rejected (no all-traffic/DNS guarantee, no protection if singctl stops)

Clash API
  --clash-api <host:port>   Clash API address host:port (connection logging + latency) (default: 127.0.0.1:9090)
  --no-clash-api            disable the Clash API
  --clash-secret <s>        Clash API secret (default: random per run)
  --urltest-url <url>       failover probe URL (default: gstatic generate_204)
  --urltest-interval <d>    failover probe interval (default: 3m)
  --urltest-tolerance <ms>  failover switch hysteresis in ms (default: 50)

Per-process routing
  --route-pid <pid>         PID to route through the proxy (macOS system extension; repeatable) (repeatable)
  --restart-pid <pid>       PID to restart in proxy mode (repeatable) (repeatable)
  --launch                  run the trailing command through the proxy (use: --launch -- cmd args)

Instance control
  --attach                  follow the logs of a running singctl instance
  --stop                    stop a running singctl instance
  --status                  print the status of a running singctl instance

Global
  -v, --version             print version and exit
  --man                     print the man page and exit
  -y, --yes                 skip confirmation prompts for destructive actions
  --env-file <path>         load environment from this file (default: ./.env if present)

Other commands:
  singctl gui               open the desktop window
  singctl update <args>     check for or install a confirmed update
  singctl ctl VERB [arg]    send a control-socket request (all 43 verbs)

Environment:
  SINGCTL_KEY, SINGCTL_KEYS   share link; repeat for multiple servers (failover)
  SINGCTL_SUB                 subscription URL to fetch keys from; repeat for several
  SINGCTL_PORT                local SOCKS proxy port (HTTP listens on port+1)
  SINGCTL_CLASH_API           Clash API address host:port (connection logging + latency)
  SINGCTL_CLASH_SECRET        Clash API secret (default: random per run)
"#;
