pub mod backend;
pub mod config;
pub mod manager;
pub mod pac;
pub mod server;

pub use backend::{
    GnomeBackend, LegacyAgentInfo, MacPortDiagnostics, NetworksetupBackend, PortDiagnostics,
    PortHolder, ProxyState, SystemProxyBackend, UnsupportedBackend, UnsupportedPortDiagnostics,
    is_legacy_pac_agent_plist, parse_bypass_domains, parse_gvariant_string, parse_gvariant_strv,
};
pub use config::{
    Config, DEFAULT_DIRECT_RULES, DEFAULT_HOST, DEFAULT_PROXY_PORT, DEFAULT_SERVICE, ImportDecoded,
    LEGACY_PAC_PORT, Mode, decode_import, normalize_domains, parse_config_yaml, parse_domain_list,
    parse_ini, parse_ipv4_cidr,
};
pub use manager::{Manager, Status};
pub use pac::{
    bypass_domains_for, classify_rules, generate_exclude_pac, generate_include_pac, generate_pac,
    glob_match, matches_exclude_direct, matches_include_proxy, matches_rule_set,
};
pub use server::{PacServer, probe_url};
