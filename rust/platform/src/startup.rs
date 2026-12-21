use crate::files::{
    MAX_STATE_BYTES, PUBLIC_FILE_MODE, atomic_write, ensure_private_dir, read_limited,
    remove_if_exists,
};
use crate::netstate::TargetOs;
use crate::osrun::CommandRunner;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const AGENT_LABEL: &str = "com.singctl.proxy";
pub const LINUX_UNIT_NAME: &str = "com.singctl.proxy.service";
pub const MAC_PLIST_MARKER: &str = "<!-- singctl user agent (managed); do not edit -->";
pub const LINUX_UNIT_MARKER: &str = "# singctl user unit (managed); do not edit";

fn validate_bin(bin: &Path) -> Result<String, String> {
    let s = bin
        .to_str()
        .ok_or_else(|| "startup: binary path is not valid UTF-8".to_string())?
        .to_string();
    if !bin.is_absolute() {
        return Err(format!("startup: binary path must be absolute (got {s:?})"));
    }
    if s.contains('\n') || s.contains('\r') || s.contains('\0') {
        return Err("startup: binary path contains control characters".to_string());
    }
    Ok(s)
}

fn validate_config_dir(dir: &Path) -> Result<String, String> {
    let s = dir
        .to_str()
        .ok_or_else(|| "startup: config directory is not valid UTF-8".to_string())?
        .to_string();
    if s.contains('\n') || s.contains('\r') || s.contains('\0') {
        return Err("startup: config directory contains control characters".to_string());
    }
    Ok(s)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn systemd_quote(arg: &str) -> String {
    let needs_quote = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'));
    if !needs_quote {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn mac_launch_agent_content(bin: &Path, config_dir: &Path) -> Result<String, String> {
    let bin = validate_bin(bin)?;
    let config = validate_config_dir(config_dir)?;
    let log = Path::new(&config).join("daemon.log");
    let log = xml_escape(&log.to_string_lossy());
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
{MAC_PLIST_MARKER}\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>Label</key>\n\
    <string>{AGENT_LABEL}</string>\n\
    <key>ProgramArguments</key>\n\
    <array>\n\
        <string>{bin}</string>\n\
        <string>--daemon</string>\n\
    </array>\n\
    <key>EnvironmentVariables</key>\n\
    <dict>\n\
        <key>SINGCTL_CONFIG_DIR</key>\n\
        <string>{config}</string>\n\
    </dict>\n\
    <key>RunAtLoad</key>\n\
    <true/>\n\
    <key>KeepAlive</key>\n\
    <true/>\n\
    <key>ThrottleInterval</key>\n\
    <integer>10</integer>\n\
    <key>ProcessType</key>\n\
    <string>Background</string>\n\
    <key>StandardOutPath</key>\n\
    <string>{log}</string>\n\
    <key>StandardErrorPath</key>\n\
    <string>{log}</string>\n\
</dict>\n\
</plist>\n",
        bin = xml_escape(&bin),
        config = xml_escape(&config)
    ))
}

pub fn linux_systemd_unit_content(bin: &Path, config_dir: &Path) -> Result<String, String> {
    let bin = validate_bin(bin)?;
    let config = validate_config_dir(config_dir)?;
    Ok(format!(
        "{LINUX_UNIT_MARKER}\n\
[Unit]\n\
Description=Singctl proxy and VPN service\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec} --daemon\n\
Environment=SINGCTL_CONFIG_DIR={config}\n\
Restart=on-failure\n\
RestartSec=10\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        exec = systemd_quote(&bin),
        config = systemd_quote(&config)
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupStatus {
    pub installed: bool,
    pub unit_path: PathBuf,
    pub managed: bool,
    pub detail: String,
}

/// User-level startup integration: macOS LaunchAgent in ~/Library/LaunchAgents
/// and Linux systemd --user unit. No root, no system-wide services, no TCC or
/// kernel changes. Operations verify command success; failures are explicit.
pub struct StartupManager {
    runner: Arc<dyn CommandRunner>,
    os: TargetOs,
    home: PathBuf,
    config_dir: PathBuf,
    uid: u32,
}

impl StartupManager {
    pub fn new(
        runner: Arc<dyn CommandRunner>,
        os: TargetOs,
        home: impl Into<PathBuf>,
        config_dir: impl Into<PathBuf>,
        uid: u32,
    ) -> Self {
        Self {
            runner,
            os,
            home: home.into(),
            config_dir: config_dir.into(),
            uid,
        }
    }

    pub fn unit_path(&self) -> PathBuf {
        match self.os {
            TargetOs::MacOs => self
                .home
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{AGENT_LABEL}.plist")),
            TargetOs::Linux => self
                .home
                .join(".config")
                .join("systemd")
                .join("user")
                .join(LINUX_UNIT_NAME),
        }
    }

    pub fn unit_content(&self, bin: &Path) -> Result<String, String> {
        match self.os {
            TargetOs::MacOs => mac_launch_agent_content(bin, &self.config_dir),
            TargetOs::Linux => linux_systemd_unit_content(bin, &self.config_dir),
        }
    }

    fn marker(&self) -> &'static str {
        match self.os {
            TargetOs::MacOs => MAC_PLIST_MARKER,
            TargetOs::Linux => LINUX_UNIT_MARKER,
        }
    }

    pub fn status(&self) -> Result<StartupStatus, String> {
        let path = self.unit_path();
        match read_limited(&path, MAX_STATE_BYTES) {
            Ok(Some(bytes)) => {
                let text = String::from_utf8_lossy(&bytes);
                let managed = text.contains(self.marker());
                Ok(StartupStatus {
                    installed: true,
                    unit_path: path,
                    managed,
                    detail: if managed {
                        "managed singctl user startup file present".to_string()
                    } else {
                        "file exists but is not managed by singctl".to_string()
                    },
                })
            }
            Ok(None) => Ok(StartupStatus {
                installed: false,
                unit_path: path,
                managed: false,
                detail: "not installed".to_string(),
            }),
            Err(e) => Err(e),
        }
    }

    fn run(&self, program: &str, args: &[String]) -> Result<crate::osrun::CommandOutput, String> {
        self.runner.run(program, args, None)
    }

    fn run_must(&self, program: &str, args: &[String]) -> Result<(), String> {
        let out = self.run(program, args)?;
        if out.success() {
            Ok(())
        } else {
            Err(format!(
                "startup: {program} {} failed (exit {}): {}",
                args.join(" "),
                out.status,
                out.stderr.trim()
            ))
        }
    }

    pub fn enable(&self, bin: &Path) -> Result<StartupStatus, String> {
        let content = self.unit_content(bin)?;
        let path = self.unit_path();
        let previous = read_limited(&path, MAX_STATE_BYTES)?;
        if let Some(prev) = previous.as_ref() {
            let text = String::from_utf8_lossy(prev);
            if !text.contains(self.marker()) {
                return Err(format!(
                    "startup: refusing to overwrite unmanaged file {}",
                    path.display()
                ));
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("startup: create directory {}: {e}", parent.display()))?;
        }
        atomic_write(&path, content.as_bytes(), PUBLIC_FILE_MODE)?;
        let result: Result<(), String> = (|| match self.os {
            TargetOs::MacOs => {
                let domain = format!("gui/{}/{AGENT_LABEL}", self.uid);
                // Idempotent: boot out an old job if loaded (ignore failure),
                // then bootstrap the freshly written plist and verify it.
                let _ = self.run("launchctl", &["bootout".to_string(), domain.clone()]);
                self.run_must(
                    "launchctl",
                    &[
                        "bootstrap".to_string(),
                        format!("gui/{}", self.uid),
                        path.display().to_string(),
                    ],
                )?;
                self.run_must("launchctl", &["print".to_string(), domain])?;
                Ok(())
            }
            TargetOs::Linux => {
                let unit_args = vec!["--user".to_string(), "daemon-reload".to_string()];
                self.run_must("systemctl", &unit_args)?;
                let enable_args = vec![
                    "--user".to_string(),
                    "enable".to_string(),
                    "--now".to_string(),
                    LINUX_UNIT_NAME.to_string(),
                ];
                self.run_must("systemctl", &enable_args)?;
                let out = self.run(
                    "systemctl",
                    &[
                        "--user".to_string(),
                        "is-enabled".to_string(),
                        LINUX_UNIT_NAME.to_string(),
                    ],
                )?;
                if !out.success() || out.stdout.trim() != "enabled" {
                    return Err(format!(
                        "startup: systemctl is-enabled did not confirm enabled state: {:?}",
                        out.stdout.trim()
                    ));
                }
                Ok(())
            }
        })();
        if let Err(e) = result {
            // Roll back our file change so failed enable is not half-applied.
            match previous {
                Some(prev) => {
                    let _ = atomic_write(&path, &prev, PUBLIC_FILE_MODE);
                }
                None => {
                    let _ = remove_if_exists(&path);
                }
            }
            return Err(e);
        }
        self.status()
    }

    pub fn disable(&self) -> Result<StartupStatus, String> {
        let path = self.unit_path();
        let current = read_limited(&path, MAX_STATE_BYTES)?;
        if let Some(bytes) = current.as_ref() {
            let text = String::from_utf8_lossy(bytes);
            if !text.contains(self.marker()) {
                return Err(format!(
                    "startup: refusing to remove unmanaged file {}",
                    path.display()
                ));
            }
        } else {
            return self.status();
        }
        match self.os {
            TargetOs::MacOs => {
                let domain = format!("gui/{}/{AGENT_LABEL}", self.uid);
                let out = self.run("launchctl", &["bootout".to_string(), domain.clone()])?;
                if !out.success() {
                    let print = self.run("launchctl", &["print".to_string(), domain])?;
                    if print.success() {
                        return Err(format!(
                            "startup: launchctl bootout failed while job is still loaded (exit {}): {}",
                            out.status,
                            out.stderr.trim()
                        ));
                    }
                }
            }
            TargetOs::Linux => {
                let out = self.run(
                    "systemctl",
                    &[
                        "--user".to_string(),
                        "disable".to_string(),
                        "--now".to_string(),
                        LINUX_UNIT_NAME.to_string(),
                    ],
                )?;
                if !out.success() {
                    let check = self.run(
                        "systemctl",
                        &[
                            "--user".to_string(),
                            "is-enabled".to_string(),
                            LINUX_UNIT_NAME.to_string(),
                        ],
                    )?;
                    let state = check.stdout.trim();
                    if check.success() && state == "enabled" {
                        return Err(format!(
                            "startup: systemctl disable failed while unit remains enabled (exit {}): {}",
                            out.status,
                            out.stderr.trim()
                        ));
                    }
                }
            }
        }
        remove_if_exists(&path)?;
        if self.os == TargetOs::Linux {
            // Reload best-effort: unit file removal is the authoritative state.
            let _ = self.run(
                "systemctl",
                &["--user".to_string(), "daemon-reload".to_string()],
            );
        }
        self.status()
    }

    pub fn ensure_config_dir(&self) -> Result<(), String> {
        ensure_private_dir(&self.config_dir)
    }
}
