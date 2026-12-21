use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rule {
    #[serde(default)]
    pub id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub domain: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cidr: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Rule {
    pub fn validate(&self) -> Result<(), String> {
        match self.action.as_str() {
            "block" | "allow" => {}
            other => {
                return Err(format!(
                    "firewall: unknown action {:?} (want \"block\" or \"allow\")",
                    other
                ));
            }
        }
        let n = [
            !self.domain.is_empty(),
            !self.cidr.is_empty(),
            !self.process.is_empty(),
        ]
        .iter()
        .filter(|b| **b)
        .count();
        if n != 1 {
            return Err(format!(
                "firewall: rule must match exactly one of domain, cidr, or process (got {})",
                n
            ));
        }
        if !self.cidr.is_empty() {
            parse_cidr(&self.cidr)
                .map_err(|e| format!("firewall: invalid cidr {:?}: {}", self.cidr, e))?;
        }
        Ok(())
    }

    pub fn match_description(&self) -> String {
        if !self.domain.is_empty() {
            format!("{} domain {}", self.action, self.domain)
        } else if !self.cidr.is_empty() {
            format!("{} cidr {}", self.action, self.cidr)
        } else if !self.process.is_empty() {
            format!("{} process {}", self.action, self.process)
        } else {
            self.action.clone()
        }
    }
}

#[derive(Debug, Clone)]
struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

fn parse_cidr(s: &str) -> Result<Cidr, String> {
    let (ip_s, prefix_s) = s
        .split_once('/')
        .ok_or_else(|| "missing /prefix".to_string())?;
    let addr: IpAddr = ip_s.parse().map_err(|_| "invalid IP address".to_string())?;
    let prefix: u8 = prefix_s
        .parse()
        .map_err(|_| "invalid prefix length".to_string())?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if prefix > max {
        return Err(format!("prefix length {} out of range for address", prefix));
    }
    Ok(Cidr { addr, prefix })
}

impl Cidr {
    fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - self.prefix as u32);
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - self.prefix as u32);
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Proceed,
    Block,
    AllowDirect,
    UnresolvedProcessBlock,
}

pub fn domain_matches(rule: &str, host: &str) -> bool {
    let rule = rule.trim().trim_start_matches("*.").to_ascii_lowercase();
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if rule.is_empty() || host.is_empty() {
        return false;
    }
    host == rule || host.ends_with(&format!(".{}", rule))
}

/// Evaluate the rules in order. Block/allow decisions match either by domain
/// (suffix), literal destination IP (CIDR) or source process name.
pub fn evaluate(rules: &[Rule], host: &str, ip: Option<IpAddr>, process: Option<&str>) -> Decision {
    for rule in rules {
        let matched = if !rule.domain.is_empty() {
            domain_matches(&rule.domain, host)
        } else if !rule.cidr.is_empty() {
            match parse_cidr(&rule.cidr) {
                Ok(c) => ip.map(|ip| c.contains(ip)).unwrap_or(false),
                Err(_) => false,
            }
        } else if !rule.process.is_empty() {
            match process {
                Some(p) => p.eq_ignore_ascii_case(rule.process.trim()),
                None => {
                    if rule.action == "block" {
                        return Decision::UnresolvedProcessBlock;
                    }
                    false
                }
            }
        } else {
            false
        };
        if matched {
            return if rule.action == "block" {
                Decision::Block
            } else {
                Decision::AllowDirect
            };
        }
    }
    Decision::Proceed
}
