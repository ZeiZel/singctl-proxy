//! Egress selection over one or more proxy profiles with URLTest-aware manual
//! pinning. All connections go through the selected tunnel; there is no direct
//! fallback.

use std::io;

use crate::parse::{Profile, parse_link};
use crate::stream::{Datagram, Stream};
use crate::urltest::{ProbeResult, URLTestGroup, URLTestParams};

#[derive(Debug, Clone)]
pub struct EgressEntry {
    pub tag: String,
    pub link: String,
}

#[derive(Debug, Clone, Default)]
pub struct EgressState {
    pub now: Option<String>,
    pub manual: Option<String>,
}

/// Multi-server egress selector backed by a `URLTestGroup`.
pub struct Egress {
    group: URLTestGroup,
    profiles: Vec<(String, Profile)>,
}

impl Egress {
    /// Build from tagged links. Invalid links fail immediately.
    pub fn new(entries: Vec<EgressEntry>, params: URLTestParams) -> io::Result<Self> {
        let mut links = Vec::with_capacity(entries.len());
        let mut profiles = Vec::with_capacity(entries.len());
        for entry in entries {
            let profile = parse_link(&entry.link)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            links.push((entry.tag.clone(), entry.link));
            profiles.push((entry.tag, profile));
        }
        if links.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "egress: no proxy servers configured",
            ));
        }
        let mut group = URLTestGroup::new(params, links);
        let first = profiles[0].0.clone();
        group
            .pin(&first)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        group.clear_manual();
        Ok(Self { group, profiles })
    }

    pub fn tags(&self) -> Vec<String> {
        self.profiles.iter().map(|(tag, _)| tag.clone()).collect()
    }

    pub fn state(&self) -> EgressState {
        let s = self.group.state();
        EgressState {
            now: s.now,
            manual: s.manual,
        }
    }

    /// Pin one server manually; preserved across automatic probes.
    pub fn select_manual(&mut self, tag: &str) -> Result<(), String> {
        if !self.profiles.iter().any(|(t, _)| t == tag) {
            return Err(format!("egress: unknown server {tag}"));
        }
        self.group.pin(tag)
    }

    /// Return to automatic URLTest selection.
    pub fn select_auto(&mut self) -> Result<(), String> {
        self.group.clear_manual();
        Ok(())
    }

    pub fn apply_probe_result(&mut self, tag: &str, result: &ProbeResult) {
        self.group.apply_result(tag, result);
    }

    pub async fn run_probe_round(&mut self) {
        let _ = self.group.run_round().await;
    }

    fn selected_profile(&self) -> io::Result<&Profile> {
        let tag = self.group.current().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "egress: no healthy proxy server selected",
            )
        })?;
        self.profiles
            .iter()
            .find(|(t, _)| t == tag)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("egress: selected server {tag} is missing"),
                )
            })
    }

    /// Connect a TCP stream through the selected server.
    pub async fn connect(&self, host: &str, port: u16) -> io::Result<Box<dyn Stream>> {
        let profile = self.selected_profile()?;
        crate::connect_profile(profile, host, port).await
    }

    /// Connect a UDP relay through the selected server.
    pub async fn connect_udp(&self, host: &str, port: u16) -> io::Result<Box<dyn Datagram>> {
        let profile = self.selected_profile()?;
        crate::connect_udp_profile(profile, host, port).await
    }
}
