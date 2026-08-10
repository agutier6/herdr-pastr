//! The runtime environment Herdr injects into every plugin command (SPEC §2.5),
//! parsed once into something typed.
//!
//! Everything here is `Option` on purpose. `paddock` is also runnable from a
//! plain shell — that is how someone diagnoses "is this thing even installed" —
//! and the entrypoints degrade rather than panic when a variable is absent.

use std::env;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::Result;
use crate::PLUGIN_ID;

/// `PluginInvocationContext` from `herdr api schema --json`, delivered in
/// `HERDR_PLUGIN_CONTEXT_JSON`. Only the fields paddock uses are named; the rest
/// are ignored so a newer Herdr adding fields cannot break parsing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct InvocationContext {
    pub workspace_id: Option<String>,
    pub workspace_label: Option<String>,
    pub workspace_cwd: Option<String>,
    pub tab_id: Option<String>,
    pub tab_label: Option<String>,
    pub focused_pane_id: Option<String>,
    pub focused_pane_cwd: Option<String>,
    pub focused_pane_agent: Option<String>,
    pub focused_pane_status: Option<String>,
    pub invocation_source: Option<String>,
    pub clicked_url: Option<String>,
    pub worktree: Option<WorktreeContext>,
}

/// `WorkspaceWorktreeInfo` — the worktree a workspace is backed by.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct WorktreeContext {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub checkout_path: String,
    pub is_linked_worktree: bool,
}

#[derive(Debug, Clone)]
pub struct Runtime {
    pub under_herdr: bool,
    pub bin_path: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub plugin_id: String,
    pub plugin_root: Option<PathBuf>,
    pub plugin_config_dir: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub event: Option<String>,
    pub event_json: Option<String>,
    pub action_id: Option<String>,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    pub pane_id: Option<String>,
    pub context: Option<InvocationContext>,
    /// Where `HERDR_PLUGIN_STATE_DIR` came from, so `paddock.status` can say.
    pub state_dir_from_env: bool,
}

impl Runtime {
    pub fn from_env() -> Self {
        let context = env::var("HERDR_PLUGIN_CONTEXT_JSON")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| serde_json::from_str::<InvocationContext>(&s).ok());

        let state_from_env = env::var_os("HERDR_PLUGIN_STATE_DIR").is_some();
        let plugin_id = env::var("HERDR_PLUGIN_ID").unwrap_or_else(|_| PLUGIN_ID.to_string());

        Runtime {
            under_herdr: env::var("HERDR_ENV").map(|v| v == "1").unwrap_or(false),
            bin_path: env::var_os("HERDR_BIN_PATH").map(PathBuf::from),
            socket_path: env::var_os("HERDR_SOCKET_PATH")
                .map(PathBuf::from)
                .or_else(default_socket_path),
            state_dir: env::var_os("HERDR_PLUGIN_STATE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| default_state_dir(&plugin_id)),
            plugin_id,
            plugin_root: env::var_os("HERDR_PLUGIN_ROOT").map(PathBuf::from),
            plugin_config_dir: env::var_os("HERDR_PLUGIN_CONFIG_DIR").map(PathBuf::from),
            event: env::var("HERDR_PLUGIN_EVENT")
                .ok()
                .filter(|s| !s.is_empty()),
            event_json: env::var("HERDR_PLUGIN_EVENT_JSON")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            action_id: env::var("HERDR_PLUGIN_ACTION_ID")
                .ok()
                .filter(|s| !s.is_empty()),
            workspace_id: env::var("HERDR_WORKSPACE_ID")
                .ok()
                .filter(|s| !s.is_empty()),
            tab_id: env::var("HERDR_TAB_ID").ok().filter(|s| !s.is_empty()),
            pane_id: env::var("HERDR_PANE_ID").ok().filter(|s| !s.is_empty()),
            context,
            state_dir_from_env: state_from_env,
        }
    }

    /// The worktree an *action* was invoked against. Actions carry a context
    /// rather than an event payload, so the checkout path comes from
    /// `worktree.checkout_path`, then the workspace cwd, then the process cwd —
    /// the last of which is what makes `paddock status` work from a bare shell.
    pub fn action_worktree(&self) -> Option<PathBuf> {
        if let Some(c) = &self.context {
            if let Some(w) = &c.worktree {
                if !w.checkout_path.is_empty() {
                    return Some(PathBuf::from(&w.checkout_path));
                }
            }
            if let Some(cwd) = c.workspace_cwd.as_ref().filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(cwd));
            }
            if let Some(cwd) = c.focused_pane_cwd.as_ref().filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(cwd));
            }
        }
        env::current_dir().ok()
    }

    /// The workspace an action or event belongs to, preferring the explicit
    /// environment variable over the context blob.
    pub fn effective_workspace_id(&self) -> Option<String> {
        self.workspace_id.clone().or_else(|| {
            self.context
                .as_ref()
                .and_then(|c| c.workspace_id.clone())
                .filter(|s| !s.is_empty())
        })
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    pub fn ledger_path(&self) -> PathBuf {
        self.state_dir.join("ports.json")
    }

    /// The `paddock` binary itself, for the detached link watcher of SPEC §7.2.
    pub fn self_exe(&self) -> Result<PathBuf> {
        Ok(env::current_exe()?)
    }

    /// A runtime built by hand rather than from the environment, for tests.
    ///
    /// Tests run in parallel inside one process, so `from_env` would read
    /// whatever another test happened to leave set. `socket_path` is `None` on
    /// purpose: `Client::connect` then fails immediately, so a `Reporter` opened
    /// against this runtime writes to its log file and to stderr and never
    /// touches a socket.
    #[cfg(test)]
    pub(crate) fn for_test(state_dir: &Path) -> Runtime {
        Runtime {
            under_herdr: false,
            bin_path: None,
            socket_path: None,
            plugin_id: "paddock".into(),
            plugin_root: None,
            plugin_config_dir: None,
            state_dir: state_dir.to_path_buf(),
            event: None,
            event_json: None,
            action_id: None,
            workspace_id: None,
            tab_id: None,
            pane_id: None,
            context: None,
            state_dir_from_env: false,
        }
    }
}

fn home() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Herdr's observed default (SPEC §2.5). Only used when the variable is absent,
/// which means paddock was run outside a plugin command.
fn default_state_dir(plugin_id: &str) -> PathBuf {
    home()
        .map(|h| h.join(".local/state/herdr/plugins").join(plugin_id))
        .unwrap_or_else(|| PathBuf::from("/tmp/herdr-paddock-state"))
}

fn default_socket_path() -> Option<PathBuf> {
    let p = home()?.join(".config/herdr/herdr.sock");
    if Path::new(&p).exists() {
        Some(p)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_json_parses_the_fields_actions_need() {
        let raw = r#"{
            "workspace_id": "ws1",
            "workspace_cwd": "/tmp/wt",
            "focused_pane_id": "p9",
            "focused_pane_status": "working",
            "unknown_future_field": 42,
            "worktree": {
                "repo_key": "/repo/.git",
                "repo_name": "reporting-platform",
                "repo_root": "/repo",
                "checkout_path": "/wt/art-902",
                "is_linked_worktree": true
            }
        }"#;
        let c: InvocationContext = serde_json::from_str(raw).unwrap();
        assert_eq!(c.workspace_id.as_deref(), Some("ws1"));
        assert_eq!(c.focused_pane_id.as_deref(), Some("p9"));
        assert_eq!(c.worktree.unwrap().checkout_path, "/wt/art-902");
    }

    #[test]
    fn an_empty_context_is_tolerated() {
        let c: InvocationContext = serde_json::from_str("{}").unwrap();
        assert!(c.workspace_id.is_none());
        assert!(c.worktree.is_none());
    }

    #[test]
    fn a_test_runtime_points_at_the_state_directory_it_was_given() {
        let rt = Runtime::for_test(Path::new("/tmp/paddock-fixture"));
        assert_eq!(rt.state_dir, Path::new("/tmp/paddock-fixture"));
        assert_eq!(rt.logs_dir(), Path::new("/tmp/paddock-fixture/logs"));
        assert!(
            rt.socket_path.is_none(),
            "a fixture must never be able to reach a real herdr socket"
        );
        assert!(rt.effective_workspace_id().is_none());
    }
}
