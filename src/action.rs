//! The fixed action set of SPEC §7.1.
//!
//! Actions cannot be registered at runtime (SPEC §2.4), so the run-script
//! surface is a picker plus nine positional accelerators rather than one action
//! per script. And unlike event hooks, an action **always answers** (SPEC §3.1):
//! silence in a repo with no config is indistinguishable from an uninstalled
//! plugin or a typo'd filename.

use std::path::{Path, PathBuf};

use crate::alloc::{self, Block, Entry};
use crate::config::{self, Config, Discovery, Placement};
use crate::ctx::Runtime;
use crate::env::{Environment, Facts};
use crate::error::Result;
use crate::event::{self, Identity};
use crate::herdr::Client;
use crate::launcher;
use crate::{bail, err};

/// Everything an action needs about the worktree it was invoked in. Assembled
/// once, because every action wants some subset of it and half of them want to
/// report what was missing.
pub struct Context {
    pub root: PathBuf,
    pub discovery: Discovery,
    pub ident: Identity,
    pub cfg: Option<Config>,
    /// The load error, when config files exist but do not parse. Kept rather
    /// than raised so `paddock.status` can show it in the pane.
    pub cfg_error: Option<String>,
    pub entry: Option<Entry>,
    /// Why `entry` is `None`, when the ledger could not be read at all. One
    /// `ports.json` covers every repo on the machine, so without this a single
    /// unreadable file is indistinguishable everywhere from the primary
    /// checkout's perfectly ordinary "no block" — and `paddock.status` is the
    /// action that has to answer in that state too.
    pub ledger_error: Option<String>,
    pub env: Option<Environment>,
    /// Why `env` is `None`, when the config and the ledger entry are both
    /// present. SPEC §4.9's interpolation rules are enforced where the
    /// environment is built rather than where the config is parsed, because
    /// they need the block to resolve against — so this is the only place a
    /// cycle or an undefined reference can surface.
    pub env_error: Option<String>,
}

impl Context {
    pub fn config(&self) -> Result<&Config> {
        match (&self.cfg, &self.cfg_error) {
            (Some(c), _) => Ok(c),
            (None, Some(e)) => bail!("{e}"),
            (None, None) => bail!(
                "no {} or {} in {}",
                crate::CONFIG_NAME,
                crate::LOCAL_CONFIG_NAME,
                self.root.display()
            ),
        }
    }

    pub fn block(&self) -> Option<Block> {
        self.entry.as_ref().map(|e| Block {
            base: e.base,
            size: e.size,
        })
    }

    /// The worktree path as *Herdr* reported it, which is the only form SPEC
    /// §5.3's worktree lock may be keyed on.
    ///
    /// A pane learns its own root from `getcwd`, which has already resolved
    /// every symlink on the way, and the two spellings differ through any of
    /// them — `/tmp` on macOS, a symlinked home. A lock keyed on the resolved
    /// form takes `wt.<sha256(/private/tmp/wt/art-902)>.lock.d` while the
    /// `worktree.opened` for the same checkout holds
    /// `wt.<sha256(/tmp/wt/art-902)>.lock.d`; both `mkdir`s succeed, and two
    /// copies of the repo's setup hook run against one port block. The ledger
    /// recorded the original at `created`, and it is the only place that
    /// spelling survives into a pane.
    ///
    /// A checkout with no entry receives no worktree events, so there is
    /// nothing for it to be mutually excluded from and its own path is both the
    /// best answer available and a harmless one. An entry whose `path_as_seen`
    /// is empty — written by a paddock from before the field existed — is
    /// treated the same way rather than keying every such worktree on one digest
    /// of `.`.
    pub fn path_as_seen(&self) -> PathBuf {
        self.entry
            .as_ref()
            .map(|e| e.path_as_seen.as_str())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.clone())
    }

    /// The reason there is no environment, when it is something other than
    /// "this checkout has no port block". Every surface that would otherwise
    /// print §10's primary-checkout line asks this first: an unreadable ledger
    /// and an `[env]` cycle both leave `env` empty, and neither of them means
    /// what that line says.
    ///
    /// Deliberately does not consult `cfg_error`: `config()` already turns that
    /// into a hard error for every action, and an `[env]` cycle must not make
    /// `paddock.status` refuse to report.
    pub fn env_problem(&self) -> Option<&str> {
        self.ledger_error.as_deref().or(self.env_error.as_deref())
    }
}

/// Read the world for `worktree`, without allocating anything. Actions never
/// claim a block: allocation belongs to the lifecycle events, and a checkout
/// with no entry is a real state the README documents (the primary checkout).
pub fn context(rt: &Runtime, worktree: &Path) -> Result<Context> {
    let discovery = Discovery::at(worktree);
    let repo_name = rt
        .context
        .as_ref()
        .and_then(|c| c.worktree.as_ref())
        .map(|w| w.repo_name.clone())
        .unwrap_or_default();
    let mut ident = event::identify(worktree, &repo_name);

    let (cfg, cfg_error) = if discovery.found() {
        match config::load(&discovery) {
            Ok(c) => (Some(c), None),
            Err(e) => (None, Some(e.to_string())),
        }
    } else {
        (None, None)
    };

    // `Err` is "the ledger could not be read", which is not the same answer as
    // "this worktree has no block" and must never be shown as one. Healing the
    // file needs the ledger lock (§5.3), which an action does not hold, so the
    // reason is carried instead.
    let (entry, ledger_error) = match alloc::lookup(&rt.state_dir, &ident.as_seen, &ident.canonical)
    {
        Ok(e) => (e, None),
        Err(e) => (None, Some(e.to_string())),
    };

    // The ledger holds the identity agreed at `created`, and it is the one that
    // names the log directory and fills `PADDOCK_ID`. Re-deriving it here works
    // only when the invocation carried a repo name; from a bare shell it falls
    // back to the directory name and would report a *different* id than the
    // environment right below it.
    if let Some(e) = &entry {
        ident.id = e.id.clone();
    }

    let (env, env_error) = match (&cfg, &entry) {
        (Some(cfg), Some(e)) => {
            let repo = rt.context.as_ref().and_then(|c| c.worktree.as_ref());
            match Environment::build(
                cfg,
                &Facts {
                    event: String::new(),
                    worktree: ident.canonical.clone(),
                    primary: repo
                        .map(|r| PathBuf::from(&r.repo_root))
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| PathBuf::from(&e.repo_root)),
                    branch: e.branch.clone(),
                    repo_key: repo
                        .map(|r| r.repo_key.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| e.repo_key.clone()),
                    id: e.id.clone(),
                    workspace_id: rt.effective_workspace_id().unwrap_or_default(),
                    block: Block {
                        base: e.base,
                        size: e.size,
                    },
                    forced: false,
                },
            ) {
                Ok(env) => (Some(env), None),
                // SPEC §10 makes a cycle or an undefined reference a hard error
                // naming what broke. Dropped here, it left every surface
                // reporting "no port block" — a different fault with a different
                // fix, in a checkout that plainly has one.
                Err(e) => (None, Some(e.to_string())),
            }
        }
        _ => (None, None),
    };

    Ok(Context {
        root: worktree.to_path_buf(),
        discovery,
        ident,
        cfg,
        cfg_error,
        entry,
        ledger_error,
        env,
        env_error,
    })
}

/// Used by the launcher to resolve an inline prompt before submitting it.
pub fn environment_for(rt: &Runtime, worktree: &Path) -> Result<Option<Environment>> {
    let ctx = context(rt, worktree)?;
    // `None` has to keep meaning "no block, so there is nothing to interpolate
    // against": the caller reads a `prompt_file` straight through on that
    // answer, and it would do the same for a repo whose `[env]` does not
    // resolve if the reason stopped here.
    if let Some(why) = ctx.env_problem() {
        bail!("{why}");
    }
    Ok(ctx.env)
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

pub fn run(rt: &Runtime) -> i32 {
    let Some(id) = rt.action_id.clone() else {
        eprintln!("paddock: HERDR_PLUGIN_ACTION_ID is not set");
        return 1;
    };
    match dispatch(rt, &id) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("paddock {id}: {e}");
            crate::report::notify_best_effort(rt, &format!("paddock: {id}"), Some(&e.to_string()));
            1
        }
    }
}

fn dispatch(rt: &Runtime, id: &str) -> Result<()> {
    let worktree = rt
        .action_worktree()
        .ok_or_else(|| err!("could not tell which worktree this action was invoked in"))?;

    // `paddock.status` is the one action that must work in every state,
    // including a repo with no config and a broken one — that is the whole
    // point of it.
    if id == "status" {
        let client = Client::connect(rt)?;
        launcher::open_mode_pane(
            &client,
            rt,
            "status",
            &[],
            Placement::Popup,
            &worktree,
            true,
        )?;
        return Ok(());
    }

    let ctx = context(rt, &worktree)?;
    if !ctx.discovery.found() {
        // SPEC §3.1: an explicitly invoked action never stays silent.
        let looked: Vec<String> = ctx
            .discovery
            .looked_at()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        crate::report::notify_best_effort(
            rt,
            "paddock: not configured here",
            Some(&format!("Looked for:\n{}", looked.join("\n"))),
        );
        return Ok(());
    }
    // Surfacing a parse error here rather than acting on a half-read config.
    let cfg = ctx.config()?;
    let client = Client::connect(rt)?;

    match id {
        "run" => {
            if cfg.scripts.is_empty() {
                crate::report::notify_best_effort(
                    rt,
                    "paddock: no scripts",
                    Some("This repo declares no [scripts] entries"),
                );
                return Ok(());
            }
            launcher::open_mode_pane(
                &client,
                rt,
                "pick-run",
                &[],
                Placement::Popup,
                &worktree,
                true,
            )?;
            Ok(())
        }
        "open" => {
            if cfg.links.entries.is_empty() {
                crate::report::notify_best_effort(
                    rt,
                    "paddock: no links",
                    Some("This repo declares no [links] entries"),
                );
                return Ok(());
            }
            launcher::open_mode_pane(
                &client,
                rt,
                "pick-open",
                &[],
                Placement::Popup,
                &worktree,
                true,
            )?;
            Ok(())
        }
        "shell" => {
            launcher::open_mode_pane(&client, rt, "shell", &[], Placement::Split, &worktree, true)?;
            Ok(())
        }
        "forward" => {
            launcher::open_mode_pane(
                &client,
                rt,
                "forward",
                &[],
                Placement::Popup,
                &worktree,
                true,
            )?;
            Ok(())
        }
        "logs" => {
            launcher::open_mode_pane(&client, rt, "logs", &[], Placement::Popup, &worktree, true)?;
            Ok(())
        }
        "setup" | "teardown" => {
            let which = id;
            let declared = match which {
                "setup" => cfg.hooks.setup.is_some(),
                _ => cfg.hooks.teardown.is_some(),
            };
            if !declared {
                crate::report::notify_best_effort(
                    rt,
                    &format!("paddock: no {which} hook"),
                    Some(&format!("This repo declares no [hooks] {which}")),
                );
                return Ok(());
            }
            launcher::open_mode_pane(
                &client,
                rt,
                "hook",
                &[(launcher::ARG, which)],
                Placement::Split,
                &worktree,
                true,
            )?;
            Ok(())
        }
        _ => {
            // Positional accelerators. The action id is the bare digit;
            // Herdr spells the whole name `paddock.1` from the plugin id.
            let Some(slot) = id.parse::<u8>().ok().filter(|n| (1..=9).contains(n)) else {
                bail!("unknown action {id}");
            };
            let script = cfg.scripts.values().find(|s| s.slot == Some(slot));
            let Some(script) = script else {
                // SPEC §7.1: an out-of-range slot notifies and exits 0.
                let have = cfg.scripts.len();
                crate::report::notify_best_effort(
                    rt,
                    &format!("paddock: nothing in slot {slot}"),
                    Some(&format!(
                        "This repo declares {have} script{}. Run paddock.run for the picker",
                        if have == 1 { "" } else { "s" }
                    )),
                );
                return Ok(());
            };
            let what =
                launcher::launch_script(&client, rt, cfg, script, &worktree, ctx.env.as_ref())?;
            eprintln!("paddock: {what}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::testsupport::TempDir;
    use std::fs;

    fn ctx_with(root: &Path, entry: Option<Entry>) -> Context {
        Context {
            root: root.to_path_buf(),
            discovery: Discovery::at(root),
            ident: event::identify(root, "reporting-platform"),
            cfg: None,
            cfg_error: None,
            entry,
            ledger_error: None,
            env: None,
            env_error: None,
        }
    }

    fn entry_seen_at(as_seen: &Path) -> Entry {
        Entry {
            base: 3100,
            size: 10,
            id: "reporting_platform_a3f19c22".into(),
            path_as_seen: as_seen.to_string_lossy().into_owned(),
            repo_key: "/repo/.git".into(),
            repo_root: "/repo".into(),
            branch: "main".into(),
            claimed_at: "2026-08-09T14:15:00Z".into(),
        }
    }

    /// A ledger entry keyed the way `context` will look it up — canonically,
    /// which through a symlinked temp directory is not the path handed in.
    fn record_block(state_dir: &Path, wt: &Path) {
        let canonical = fs::canonicalize(wt).expect("the fixture worktree must exist");
        let mut led = alloc::Ledger::new();
        led.blocks
            .insert(alloc::ledger::key_for(&canonical), entry_seen_at(wt));
        led.save(&alloc::ledger::ledger_path(state_dir)).unwrap();
    }

    /// SPEC §5.3: the worktree lock is keyed on the path Herdr reported. A pane
    /// learns its root from `getcwd`, which has resolved every symlink on the
    /// way, so deriving the key there takes a *different* lock than the
    /// `worktree.created` for the same checkout holds — and two setup hooks run
    /// side by side against one block.
    #[cfg(unix)]
    #[test]
    fn a_pane_keys_the_worktree_lock_on_the_path_herdr_reported() {
        let td = TempDir::new("ctx-as-seen");
        let checkouts = td.child_dir("checkouts");
        td.child_dir("checkouts/art-902");
        let link = td.join("home-link");
        std::os::unix::fs::symlink(&checkouts, &link).unwrap();

        let as_seen = link.join("art-902");
        let resolved = fs::canonicalize(&as_seen).unwrap();
        assert_ne!(
            resolved, as_seen,
            "the fixture must actually go through a symlink"
        );

        let ctx = ctx_with(&resolved, Some(entry_seen_at(&as_seen)));
        assert_eq!(ctx.path_as_seen(), as_seen);
        assert_eq!(
            alloc::worktree_lock_key(&ctx.path_as_seen()),
            alloc::worktree_lock_key(&as_seen),
            "the pane and the lifecycle event must take the same lock"
        );
        assert_ne!(
            alloc::worktree_lock_key(&ctx.path_as_seen()),
            alloc::worktree_lock_key(&resolved),
            "the pane's own cwd is the derivation that produced two locks"
        );
    }

    /// The primary checkout has no entry and no worktree events to collide
    /// with; neither has an entry old enough to predate `path_as_seen`.
    #[test]
    fn a_checkout_without_a_recorded_path_falls_back_to_its_own() {
        let td = TempDir::new("ctx-no-entry");
        let wt = td.child_dir("repo");
        assert_eq!(ctx_with(&wt, None).path_as_seen(), wt);

        let mut old = entry_seen_at(&wt);
        old.path_as_seen = String::new();
        assert_eq!(
            ctx_with(&wt, Some(old)).path_as_seen(),
            wt,
            "an empty recorded path would key every such worktree on one lock"
        );
    }

    /// §4.9's cycle rule is enforced where the environment is built, so this is
    /// the only place it can be heard.
    #[test]
    fn an_env_cycle_is_kept_rather_than_read_as_a_missing_block() {
        let td = TempDir::new("action-env-cycle");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[env]\nA = \"$B\"\nB = \"$A\"\n",
        )
        .unwrap();
        record_block(&state, &wt);

        let ctx = context(&Runtime::for_test(&state), &wt).unwrap();
        assert!(ctx.entry.is_some(), "the fixture must have a block");
        assert!(ctx.env.is_none());
        let why = ctx
            .env_problem()
            .expect("the reason the environment is missing");
        assert!(why.contains("reference cycle"), "{why}");
        assert_eq!(ctx.env_error.as_deref(), Some(why));
        assert!(ctx.ledger_error.is_none());
    }

    /// The prompt path resolves through here, and its no-block fallback reads a
    /// `prompt_file` through unchanged — the wrong answer for a checkout that
    /// has a block and a broken `[env]`.
    #[test]
    fn a_prompt_is_not_resolved_against_an_environment_that_did_not_build() {
        let td = TempDir::new("action-env-for");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[env]\nA = \"$B\"\nB = \"$A\"\n",
        )
        .unwrap();
        record_block(&state, &wt);

        let e = environment_for(&Runtime::for_test(&state), &wt).unwrap_err();
        assert!(e.message().contains("reference cycle"), "{e}");
    }

    /// A ledger nobody can read is not this checkout saying it has no block.
    #[test]
    fn an_unreadable_ledger_is_reported_rather_than_read_as_no_block() {
        let td = TempDir::new("action-bad-ledger");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        fs::write(wt.join(crate::CONFIG_NAME), "version = 1\n").unwrap();
        let ledger = alloc::ledger::ledger_path(&state);
        fs::write(&ledger, b"{\"version\": 1, \"blocks\": {\"/wt/a\": ").unwrap();

        let ctx = context(&Runtime::for_test(&state), &wt).unwrap();
        assert!(ctx.entry.is_none());
        let why = ctx
            .ledger_error
            .as_deref()
            .expect("the reason the ledger is missing");
        assert!(why.contains("ports.json"), "{why}");
        assert_eq!(ctx.env_problem(), Some(why));
        assert!(ledger.exists(), "an action must not quarantine the ledger");
    }
}
