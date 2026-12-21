use crate::files::{FILE_MODE, MAX_STATE_BYTES, atomic_write, read_limited, remove_if_exists};
use crate::osrun::CommandRunner;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsSetting {
    #[serde(default)]
    pub servers: Vec<String>,
}

impl DnsSetting {
    pub fn empty() -> Self {
        Self {
            servers: Vec::new(),
        }
    }

    pub fn from_servers(servers: Vec<String>) -> Result<Self, String> {
        let mut out = Vec::with_capacity(servers.len());
        for s in servers {
            let trimmed = s.trim();
            let ip: IpAddr = trimmed
                .parse()
                .map_err(|_| format!("dns: invalid server address {trimmed:?}"))?;
            let canonical = ip.to_string();
            if !out.contains(&canonical) {
                out.push(canonical);
            }
        }
        Ok(Self { servers: out })
    }
}

pub trait DnsBackend: Send + Sync {
    fn platform(&self) -> &'static str;
    fn read(&self, target: &str) -> Result<DnsSetting, String>;
    fn apply(&self, target: &str, setting: &DnsSetting) -> Result<(), String>;
    /// Refuse before touching OS if the original state cannot later be
    /// restored faithfully with this backend.
    fn can_restore(&self, _original: &DnsSetting) -> Result<(), String> {
        Ok(())
    }
}

fn validate_target(target: &str) -> Result<(), String> {
    if target.trim().is_empty() || target.contains('\0') || target.contains('\n') {
        return Err("dns: invalid target interface/service name".to_string());
    }
    Ok(())
}

fn run_checked(runner: &dyn CommandRunner, program: &str, args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = runner.run(program, &args, None)?;
    if !out.success() {
        return Err(format!(
            "{program} {}: exit {}: {}",
            args.join(" "),
            out.status,
            out.stderr.trim()
        ));
    }
    Ok(out.stdout)
}

/// macOS DNS backend using `networksetup -getdnsservers/-setdnsservers` on an
/// explicit network service. "Empty" restores DHCP-provided resolvers.
pub struct MacDnsBackend {
    runner: Arc<dyn CommandRunner>,
}

impl MacDnsBackend {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

impl DnsBackend for MacDnsBackend {
    fn platform(&self) -> &'static str {
        "macos-networksetup"
    }

    fn read(&self, target: &str) -> Result<DnsSetting, String> {
        validate_target(target)?;
        let out = run_checked(
            self.runner.as_ref(),
            "networksetup",
            &["-getdnsservers", target],
        )?;
        if out.to_ascii_lowercase().contains("aren't any dns servers") {
            return Ok(DnsSetting::empty());
        }
        let mut servers = Vec::new();
        for line in out.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if !line.to_ascii_lowercase().contains("there aren't any")
                && line.parse::<IpAddr>().is_err()
            {
                return Err(format!(
                    "dns: networksetup returned unexpected DNS line {line:?} for {target}"
                ));
            }
            if line.parse::<IpAddr>().is_ok() {
                servers.push(line.parse::<IpAddr>().unwrap().to_string());
            }
        }
        Ok(DnsSetting { servers })
    }

    fn apply(&self, target: &str, setting: &DnsSetting) -> Result<(), String> {
        validate_target(target)?;
        DnsSetting::from_servers(setting.servers.clone())?;
        let mut args: Vec<String> = vec!["-setdnsservers".to_string(), target.to_string()];
        if setting.servers.is_empty() {
            args.push("Empty".to_string());
        } else {
            args.extend(setting.servers.iter().cloned());
        }
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let _ = run_checked(self.runner.as_ref(), "networksetup", &arg_refs)?;
        let observed = self.read(target)?;
        let expected = DnsSetting::from_servers(setting.servers.clone())?;
        if observed != expected {
            return Err(format!(
                "dns: networksetup readback mismatch on {target}: wrote {expected:?}, observed {observed:?}"
            ));
        }
        Ok(())
    }
}

/// Linux DNS backend using `resolvectl dns <iface>`. It fails closed when the
/// original per-link DNS is empty because clearing via `resolvectl revert`
/// would also reset unrelated link settings (domains/routing).
pub struct LinuxResolvectlDnsBackend {
    runner: Arc<dyn CommandRunner>,
}

impl LinuxResolvectlDnsBackend {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

impl DnsBackend for LinuxResolvectlDnsBackend {
    fn platform(&self) -> &'static str {
        "linux-resolvectl"
    }

    fn read(&self, target: &str) -> Result<DnsSetting, String> {
        validate_target(target)?;
        let out = run_checked(self.runner.as_ref(), "resolvectl", &["dns", target])?;
        let mut servers = Vec::new();
        for line in out.lines() {
            let Some(idx) = line.find(':') else { continue };
            let rest = &line[idx + 1..];
            for tok in rest.split_whitespace() {
                if tok.is_empty() || tok == "(null)" || tok == "--" {
                    continue;
                }
                let ip: IpAddr = tok
                    .parse()
                    .map_err(|_| format!("dns: resolvectl returned unexpected token {tok:?}"))?;
                let s = ip.to_string();
                if !servers.contains(&s) {
                    servers.push(s);
                }
            }
        }
        Ok(DnsSetting { servers })
    }

    fn apply(&self, target: &str, setting: &DnsSetting) -> Result<(), String> {
        validate_target(target)?;
        let expected = DnsSetting::from_servers(setting.servers.clone())?;
        if expected.servers.is_empty() {
            return Err(
                "dns: refusing to clear per-link DNS with resolvectl: reverting an empty resolver list also resets unrelated link domains/routing"
                    .to_string(),
            );
        }
        let mut args: Vec<String> = vec!["dns".to_string(), target.to_string()];
        args.extend(expected.servers.iter().cloned());
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let _ = run_checked(self.runner.as_ref(), "resolvectl", &arg_refs)?;
        let observed = self.read(target)?;
        if observed != expected {
            return Err(format!(
                "dns: resolvectl readback mismatch on {target}: wrote {expected:?}, observed {observed:?}"
            ));
        }
        Ok(())
    }

    fn can_restore(&self, original: &DnsSetting) -> Result<(), String> {
        if original.servers.is_empty() {
            return Err(
                "dns: cannot safely restore Linux per-link DNS when the original resolver list is empty (resolvectl revert would change unrelated link settings); refusing to override DNS"
                    .to_string(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DnsJournal {
    platform: String,
    target: String,
    original: DnsSetting,
    applied: DnsSetting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsApplyReport {
    pub target: String,
    pub original: DnsSetting,
    pub applied: DnsSetting,
    pub changed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsRestoreReport {
    pub target: String,
    pub restored: DnsSetting,
}

/// Journals DNS changes before returning success and restores only when the
/// OS still contains exactly what we applied. Never overwrites an external
/// resolver change and never claims a restore that did not verify.
pub struct DnsGuard {
    backend: Arc<dyn DnsBackend>,
    config_dir: PathBuf,
}

impl DnsGuard {
    pub fn new(backend: Arc<dyn DnsBackend>, config_dir: impl Into<PathBuf>) -> Self {
        Self {
            backend,
            config_dir: config_dir.into(),
        }
    }

    pub fn journal_path(&self, config_dir: &Path) -> PathBuf {
        config_dir.join("dns-journal.json")
    }

    pub fn backend_platform(&self) -> &'static str {
        self.backend.platform()
    }

    fn load_journal(&self) -> Result<Option<DnsJournal>, String> {
        let path = self.journal_path(&self.config_dir);
        let Some(bytes) = read_limited(&path, MAX_STATE_BYTES)? else {
            return Ok(None);
        };
        let journal: DnsJournal = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "dns: corrupt rollback journal {}: {e}; refusing to guess prior DNS state",
                path.display()
            )
        })?;
        if journal.platform != self.backend.platform() {
            return Err(format!(
                "dns: rollback journal {} belongs to backend {:?}, current backend is {:?}; refusing to touch DNS on the wrong platform",
                path.display(),
                journal.platform,
                self.backend.platform()
            ));
        }
        Ok(Some(journal))
    }

    fn save_journal(&self, journal: &DnsJournal) -> Result<(), String> {
        crate::files::ensure_private_dir(&self.config_dir)?;
        let data = serde_json::to_vec_pretty(journal)
            .map_err(|e| format!("dns: marshal rollback journal: {e}"))?;
        atomic_write(&self.journal_path(&self.config_dir), &data, FILE_MODE)
    }

    pub fn pending(&self) -> Result<bool, String> {
        Ok(self.load_journal()?.is_some())
    }

    pub fn apply(&self, target: &str, servers: Vec<String>) -> Result<DnsApplyReport, String> {
        validate_target(target)?;
        let applied = DnsSetting::from_servers(servers)?;
        if applied.servers.is_empty() {
            return Err("dns: refusing to set an empty DNS override".to_string());
        }
        if self.load_journal()?.is_some() {
            return Err(
                "dns: a previous singctl DNS override is still journaled; restore it before applying another override"
                    .to_string(),
            );
        }
        let original = self.backend.read(target)?;
        self.backend.can_restore(&original)?;
        if original == applied {
            return Ok(DnsApplyReport {
                target: target.to_string(),
                original,
                applied,
                changed: false,
            });
        }
        self.backend.apply(target, &applied)?;
        let observed = self.backend.read(target)?;
        if observed != applied {
            let rollback = self.backend.apply(target, &original).and_then(|_| {
                let after = self.backend.read(target)?;
                if after == original {
                    Ok(())
                } else {
                    Err(format!(
                        "rollback readback mismatch: wanted {original:?}, observed {after:?}"
                    ))
                }
            });
            return Err(match rollback {
                Ok(()) => format!(
                    "dns: readback mismatch after apply on {target}: wanted {applied:?}, observed {observed:?}; rolled back"
                ),
                Err(re) => format!(
                    "dns: readback mismatch after apply on {target}: wanted {applied:?}, observed {observed:?}; rollback failed: {re}"
                ),
            });
        }
        let journal = DnsJournal {
            platform: self.backend.platform().to_string(),
            target: target.to_string(),
            original: original.clone(),
            applied: applied.clone(),
        };
        if let Err(e) = self.save_journal(&journal) {
            let rollback = self.backend.apply(target, &original).and_then(|_| {
                let after = self.backend.read(target)?;
                if after == original {
                    Ok(())
                } else {
                    Err(format!(
                        "rollback readback mismatch: wanted {original:?}, observed {after:?}"
                    ))
                }
            });
            return Err(match rollback {
                Ok(()) => format!("{e}; DNS was rolled back"),
                Err(re) => format!("{e}; DNS rollback ALSO FAILED: {re}"),
            });
        }
        Ok(DnsApplyReport {
            target: target.to_string(),
            original,
            applied,
            changed: true,
        })
    }

    pub fn restore_pending(&self) -> Result<Option<DnsRestoreReport>, String> {
        let Some(journal) = self.load_journal()? else {
            return Ok(None);
        };
        let current = self.backend.read(&journal.target)?;
        if current != journal.applied {
            return Err(format!(
                "dns: refusing to restore {}: current DNS {current:?} differs from what singctl applied {:?} (external change); journal kept at {}",
                journal.target,
                journal.applied,
                self.journal_path(&self.config_dir).display()
            ));
        }
        self.backend.apply(&journal.target, &journal.original)?;
        let observed = self.backend.read(&journal.target)?;
        if observed != journal.original {
            return Err(format!(
                "dns: restore readback mismatch on {}: wanted {:?}, observed {:?}; journal kept for retry",
                journal.target, journal.original, observed
            ));
        }
        remove_if_exists(&self.journal_path(&self.config_dir))?;
        Ok(Some(DnsRestoreReport {
            target: journal.target,
            restored: journal.original,
        }))
    }
}
