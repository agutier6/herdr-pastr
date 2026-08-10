//! paddock — per-worktree ports, lifecycle hooks, and run scripts for Herdr.
//!
//! The library half exists so integration tests can reach the modules directly;
//! `src/main.rs` is a thin argv dispatcher over it. Module boundaries follow
//! SPEC §3: config, env, allocator, launcher, report, plus the thin entrypoints.

pub mod action;
pub mod alloc;
pub mod config;
pub mod ctx;
pub mod env;
pub mod error;
pub mod event;
pub mod herdr;
pub mod launcher;
pub mod links;
pub mod paneentry;
pub mod picker;
pub mod report;
pub mod util;

pub use error::{Error, Result};

/// Version reported by `paddock.status`, kept in step with `herdr-plugin.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The plugin id declared in `herdr-plugin.toml`.
///
/// Deliberately bare rather than reverse-DNS. Herdr names an action
/// `<plugin_id>.<action_id>` in a keybinding and rejects a dot inside an action
/// id — measured against 0.8.0 — so this is the only id under which the action
/// a user binds is spelled `paddock.run` rather than `com.example.paddock.run`.
pub const PLUGIN_ID: &str = "paddock";

/// The committed config file.
pub const CONFIG_NAME: &str = ".paddock.toml";

/// The untracked overlay beside it (SPEC §4.8).
pub const LOCAL_CONFIG_NAME: &str = ".paddock.local.toml";
