pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod cli;
pub mod control;
pub mod daemon;
pub mod engine_bridge;
pub mod failover;
pub mod firewall;
pub mod help;
pub mod integrations;
pub mod logger;
pub mod netutil;
pub mod network_watch;
pub mod protocol;
pub mod proxy;
pub mod service;
pub mod settings;
pub mod store;
pub mod sub;
pub mod util;
pub mod vpn;
pub mod vpn_system;

pub use cli::run_cli;
