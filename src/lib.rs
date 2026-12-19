//! Ark Server Hub: a free, open-source server manager for ARK: Survival Ascended.
//! Every module lives here; the programs in `main.rs` and `bin/` stay thin.

mod appupdate;
// shortcut: Keep desktop helpers until 2c routes UI and command operations through the host API.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod arkasm_db;
mod arkversion;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod asadm;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod background;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod backup;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod banlist;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod bot;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod catalog;
#[cfg_attr(not(windows), path = "certs/linux.rs")]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod certs;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod checks;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod config;
#[cfg_attr(not(windows), path = "conpty/linux.rs")]
mod conpty;
#[cfg(feature = "desktop")]
mod crash;
#[cfg(feature = "desktop")]
pub mod desktop;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod dynamic;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod engine;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod eos;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod events;
#[cfg(test)]
mod findings_guard;
#[cfg(feature = "desktop")]
mod fonts;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod hang;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod hashing;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod history;
pub mod host;
pub mod host_client;
#[cfg(any(feature = "desktop", feature = "headless", test))]
mod host_runtime;
#[cfg(feature = "headless")]
pub use host_runtime::daemon;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod import;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod ini;
mod ini_guard;
#[cfg_attr(all(windows, not(feature = "desktop")), allow(dead_code))]
mod ipc;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod launch;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod local_socket;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod logwatch;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod mcp_settings;
#[cfg(any(windows, feature = "desktop"))]
#[cfg_attr(not(windows), path = "mesa/linux.rs")]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod mesa;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod mods;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod net;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod notices;
#[cfg(feature = "desktop")]
mod offsite;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod paths;
#[cfg(windows)]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod pipe_name;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
#[path = "ui/plugins/document.rs"]
mod plugin_document;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod plugin_feed;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod plugin_merge;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod plugin_schema;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod plugins;
#[cfg_attr(not(windows), path = "process/linux.rs")]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod process;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod rcon;
pub mod release_sig;
#[cfg(feature = "desktop")]
mod remote_host;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod roots;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod schedule;
mod secure;
#[cfg(feature = "desktop")]
mod selfupdate;
#[cfg(feature = "desktop")]
#[cfg_attr(not(windows), path = "session_end/linux.rs")]
mod session_end;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod settings_file;
#[cfg(any(feature = "desktop", test))]
mod start;
#[cfg(not(windows))]
pub mod state_dirs;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod steam;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod supervise;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod tls;
#[cfg(feature = "desktop")]
mod ui;
#[cfg(feature = "desktop")]
pub mod updater;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod web;
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
mod webhooks;
