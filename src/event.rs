//! `worktree.created` / `.opened` / `.removed`: parsing the payload, deriving
//! the identity that outlives the ports, and running the lifecycle through.
//!
//! SPEC §3.1's global-plugin rule governs this file above everything else.
//! paddock receives these events for *every* repo on the machine, so the path
//! from process start to `exit 0` in a repo with no config is two `stat`s and
//! nothing else: no log, no notification, no state.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::alloc::{self, Block, ClaimRequest};
use crate::config::{self, Config, Discovery};
use crate::ctx::Runtime;
use crate::env::{Environment, Facts};
use crate::error::Result;
use crate::launcher;
use crate::report::Reporter;
use crate::util;
use crate::{bail, err};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Created,
    Opened,
    Removed,
}

impl Kind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Created => "created",
            Kind::Opened => "opened",
            Kind::Removed => "removed",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        // The manifest spells events with dots and the wire with underscores
        // (SPEC §2.1); accept both rather than depending on which arrives.
        match s.replace('.', "_").as_str() {
            "worktree_created" => Some(Kind::Created),
            "worktree_opened" => Some(Kind::Opened),
            "worktree_removed" => Some(Kind::Removed),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Payload
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Envelope {
    event: Option<String>,
    data: Option<Payload>,
    #[serde(flatten)]
    inline: Payload,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    already_open: Option<bool>,
    forced: Option<bool>,
    workspace_id: Option<String>,
    workspace: Option<WorkspaceInfo>,
    worktree: Option<WorktreeInfo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct WorkspaceInfo {
    pub workspace_id: String,
    pub label: String,
    pub worktree: Option<crate::ctx::WorktreeContext>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct WorktreeInfo {
    pub path: String,
    pub label: String,
    /// Nullable: a detached HEAD has no branch (SPEC §2.2). Never key on it.
    pub branch: Option<String>,
    pub open_workspace_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub kind: Kind,
    pub already_open: bool,
    pub forced: bool,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub workspace_id: String,
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
}

impl Event {
    pub fn parse(name: Option<&str>, json: &str) -> Result<Event> {
        let env: Envelope = serde_json::from_str(json)
            .map_err(|e| err!("HERDR_PLUGIN_EVENT_JSON is not the expected shape: {e}"))?;

        let payload = env.data.unwrap_or(env.inline);
        let kind = payload
            .kind
            .as_deref()
            .or(env.event.as_deref())
            .or(name)
            .and_then(Kind::parse)
            .ok_or_else(|| err!("not a worktree event"))?;

        let wt = payload
            .worktree
            .ok_or_else(|| err!("worktree event carried no `worktree`"))?;
        if wt.path.is_empty() {
            bail!("worktree event carried an empty path");
        }

        // SPEC §2.2: `workspace` is null on removal, so nothing may depend on it.
        let ws = payload.workspace.clone().unwrap_or_default();
        let repo = ws.worktree.clone().unwrap_or_default();

        Ok(Event {
            kind,
            already_open: payload.already_open.unwrap_or(false),
            forced: payload.forced.unwrap_or(false),
            worktree_path: PathBuf::from(&wt.path),
            branch: wt.branch.unwrap_or_default(),
            workspace_id: payload
                .workspace_id
                .filter(|s| !s.is_empty())
                .or_else(|| Some(ws.workspace_id.clone()).filter(|s| !s.is_empty()))
                .or_else(|| wt.open_workspace_id.clone())
                .unwrap_or_default(),
            repo_key: repo.repo_key,
            repo_name: if repo.repo_name.is_empty() {
                wt.label
            } else {
                repo.repo_name
            },
            repo_root: repo.repo_root,
        })
    }
}

// ---------------------------------------------------------------------------
// Identity — SPEC §5.1
// ---------------------------------------------------------------------------

/// Identity derives from the worktree *path* and never changes; ports may. A
/// repo that namespaced a Docker volume by its port block would lose the volume
/// the first time the block moved, which is why these are separate concerns.
#[derive(Debug, Clone)]
pub struct Identity {
    pub as_seen: PathBuf,
    /// `fs::canonicalize` where possible, a lexically-normalized path where the
    /// directory is already gone — which is the common case on `removed`.
    pub canonical: PathBuf,
    pub canonical_resolved: bool,
    pub id: String,
}

pub fn identify(as_seen: &Path, repo_name: &str) -> Identity {
    let (canonical, resolved) = match std::fs::canonicalize(as_seen) {
        Ok(p) => (p, true),
        Err(_) => (util::lexical_normalize(as_seen), false),
    };
    let digest = util::sha256_hex(canonical.as_os_str().as_encoded_bytes());
    let name = if repo_name.is_empty() {
        as_seen
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        repo_name.to_string()
    };
    Identity {
        as_seen: as_seen.to_path_buf(),
        id: format!("{}_{}", util::sanitize_name(&name), &digest[..8]),
        canonical,
        canonical_resolved: resolved,
    }
}

// ---------------------------------------------------------------------------
// The hook
// ---------------------------------------------------------------------------

/// Returns the process exit code. Errors are reported, never propagated to
/// Herdr as a panic — a failing hook must not block the server (SPEC §6).
pub fn run(rt: &Runtime) -> i32 {
    let Some(json) = rt.event_json.as_deref() else {
        eprintln!("paddock: HERDR_PLUGIN_EVENT_JSON is not set; nothing to do");
        return 0;
    };

    let ev = match Event::parse(rt.event.as_deref(), json) {
        Ok(e) => e,
        Err(e) => {
            // Not a repo-specific failure and not something a user can act on:
            // it goes to the plugin command log, never to a notification.
            eprintln!("paddock: {e}");
            return 1;
        }
    };

    let handled = match dispatch(rt, &ev) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("paddock: {e}");
            crate::report::notify_best_effort(rt, "paddock failed", Some(&e.to_string()));
            // Only a route that found a `.paddock.toml` can fail: [`dispatch`]
            // returns before either removal path can when it finds none, and
            // [`release_orphan`] answers every one of its own failures itself.
            Handled {
                code: 1,
                has_state: true,
            }
        }
    };

    // Last, and only for a removal paddock has state under: see
    // [`sweep_stale_teardowns`] for why this is the one event that owes it and
    // why it happens out here rather than under any of the locks `dispatch`
    // takes.
    if ev.kind == Kind::Removed && handled.has_state {
        sweep_stale_teardowns(rt);
    }
    handled.code
}

/// What handling an event came to, and whether SPEC §3.1 lets paddock act on the
/// machine because of it.
///
/// A `worktree.removed` arrives for every repo on the machine, and the
/// machine-wide collection [`sweep_stale_teardowns`] performs is owed only by a
/// removal that found paddock's own state under its path. In a repo paddock was
/// never set up in, §3.1's "no log, no notification, no state" leaves the sweep
/// with nothing it may write and nothing it may say — and a line on stderr there
/// is a line in the plugin command log of a repo that has never heard of
/// paddock, about a worktree in some other one. The reading that decides it is
/// [`release_orphan`]'s own gate, which is why the answer travels back out with
/// the exit code rather than being taken again out here.
struct Handled {
    code: i32,
    has_state: bool,
}

/// Collect the staged copies §5.6's `created`/`removed` pair will never meet
/// again, once this process has finished being the `removed` half — and only for
/// a removal that found state of paddock's own (see [`Handled`]).
///
/// [`launcher::sweep_teardowns`] collects what no worktree the ledger records
/// still claims, and a removal is the only event that stops a worktree claiming
/// anything — so it is both the moment a copy can first become garbage and, for
/// the copies §5.5's reallocating open abandoned under an earlier spelling, the
/// first moment they can be told apart from a copy the next `removed` will run.
/// It is also the only event that can afford the scan: `created` and `opened`
/// fire on every open and every session restore for every repo on the machine,
/// and a `read` per staged copy there is a recurring cost over a tree that
/// changes only when a worktree dies, while a removal has already run a hook and
/// waited on two locks.
///
/// [`alloc::prune_only`] and [`alloc::claim`] hold the live set already and are
/// still the wrong home for it. SPEC §3 layers the launcher above the allocator,
/// which is what keeps `alloc` about ports and locks and nothing else; and both
/// hold the *ledger* lock, one file shared by every repo on the machine, so a
/// directory scan taken there stalls every other worktree's claim for its
/// duration.
///
/// After [`dispatch`] rather than inside it, because by then every lock this
/// process held is released. Under this removal's own worktree lock the sweep
/// would read that hold as a removal in flight (§5.3's lock is one of the two
/// keyings it asks about) and skip exactly the copies its own worktree
/// stranded. A removal elsewhere on the machine is safe for the mirror-image
/// reason: it either holds the worktree lock or is queued behind a live holder
/// of it, and a copy it can reach is named by one of those two digests — the
/// entry's spelling, which is the staging directory's name, or the canonical
/// path §5.1 falls back to, which is what the copy records as
/// `PADDOCK_WORKTREE`.
///
/// A ledger nobody can read stops the sweep rather than emptying it. §5.6's
/// refusal to hear "unknown" as "no entry" bites hardest here: a live set that
/// could not be read claims nothing, and the difference between those two
/// answers is every staged copy on the machine.
fn sweep_stale_teardowns(rt: &Runtime) {
    let led = match alloc::Ledger::load_readonly(&alloc::ledger::ledger_path(&rt.state_dir)) {
        Ok(l) => l.unwrap_or_else(alloc::Ledger::new),
        Err(_) => return,
    };

    // Exactly the two spellings [`alloc::Ledger::find`] matches an entry by, so
    // that a copy the sweep discards is a copy no removal could have reached
    // through the ledger. They are §5.1's pair and they are different strings
    // through a symlink — a symlinked home, macOS's `/tmp` — which is what makes
    // taking only one of them destructive rather than merely incomplete:
    //
    // - the **key**, the canonical path resolved when the block was claimed,
    //   which is the same path `cache_teardown` wrote into the copy as
    //   `PADDOCK_WORKTREE`, and the only one of the two a copy states about
    //   itself;
    // - the recorded **`path_as_seen`**, which is the spelling `created` staged
    //   under and therefore the name of the directory the copy lives in.
    //
    // Resolving either against the filesystem would answer nothing here and
    // could answer wrongly: a worktree whose checkout is gone — removed outside
    // Herdr, or deleted by the `herdr worktree remove` whose event has not
    // arrived yet — still holds its entry, and `canonicalize` failing on it is
    // precisely when the recorded spelling stops resolving to the key.
    //
    // A blank `path_as_seen` — what every entry from a paddock predating the
    // field records — contributes nothing, and it is
    // [`launcher::sweep_teardowns`] that drops it rather than this loop:
    // `lexical_normalize` answers `.` for a blank, and a `.` among the claimed
    // spellings claims every copy staged under one. The rule guards a deletion,
    // so it belongs with the deletion, where it holds for every caller. Stated
    // in both places it is two filters no test can hold to account, each staying
    // green while the other covers for it.
    let mut live: Vec<PathBuf> = Vec::with_capacity(led.blocks.len() * 2);
    for (key, e) in &led.blocks {
        live.push(PathBuf::from(key));
        live.push(PathBuf::from(&e.path_as_seen));
    }

    for gone in launcher::sweep_teardowns(&rt.state_dir, &live) {
        // §5.3's loud channel: hooks run detached, so stderr is what Herdr keeps
        // in the plugin command log for whoever asks later where a worktree's
        // resolved `[env]` went. §3.1 permits it because this whole function is
        // reached only from a removal that found paddock's own state under its
        // own path.
        eprintln!(
            "paddock: discarded the teardown staged for {}, which no recorded worktree claims",
            gone.display()
        );
    }
}

fn dispatch(rt: &Runtime, ev: &Event) -> Result<Handled> {
    // SPEC §5.7: the worktree was already open, so a previous `opened` did this
    // work already.
    if ev.kind == Kind::Opened && ev.already_open {
        return Ok(Handled {
            code: 0,
            has_state: false,
        });
    }

    let disc = Discovery::at(&ev.worktree_path);

    if !disc.found() {
        // SPEC §3.1's silence, with one exception that is not a violation of
        // it: a `removed` whose checkout is already gone cannot show its config
        // files, and dropping out here would leak the block forever. A ledger
        // entry is itself proof paddock was active in this worktree, so
        // consulting it writes no state in repos paddock never touched.
        if ev.kind == Kind::Removed {
            return release_orphan(rt, ev);
        }
        return Ok(Handled {
            code: 0,
            has_state: false,
        });
    }

    let cfg = match config::load(&disc) {
        Ok(c) => c,
        Err(e) => {
            // SPEC §10: report file, line and reason; never fall back to defaults.
            crate::report::notify_best_effort(
                rt,
                "paddock: config error",
                Some(&format!("{}\n{e}", ev.worktree_path.display())),
            );
            eprintln!("paddock: {e}");
            return Ok(Handled {
                code: 1,
                has_state: true,
            });
        }
    };

    // Identity never changes (SPEC §5.1), and the ledger is where the one that
    // was agreed at `created` lives. Re-deriving it works while the workspace is
    // present, but `removed` arrives with `workspace: null` (SPEC §2.2) and no
    // `repo_name` to derive from — the fallback would then be the worktree
    // label, which is a *different* id, so the teardown log would land in a
    // different directory than every other event for the same worktree.
    // Reading it is a lock-free read of a file the worktree lock protects for
    // writes, and the two only ever disagree in the case just described.
    let mut ident = identify(&ev.worktree_path, &ev.repo_name);
    let recorded = alloc::lookup(&rt.state_dir, &ident.as_seen, &ident.canonical)
        .ok()
        .flatten();
    if let Some(e) = &recorded {
        ident.id = e.id.clone();
    }
    let keyed_on = alloc::ledger::recorded_as_seen(
        recorded.as_ref().map_or("", |e| e.path_as_seen.as_str()),
        &ident.as_seen,
    )
    .to_path_buf();

    let mut rep = Reporter::open(rt, &ident.id, ev.kind.as_str(), Some(&ev.workspace_id));
    rep.line(&format!(
        "{} {} (branch {:?}, id {})",
        ev.kind.as_str(),
        ev.worktree_path.display(),
        ev.branch,
        ident.id
    ));
    if cfg.local_tracked {
        rep.warn(&format!(
            "{} is tracked in git. It is meant to be untracked — add it to .gitignore \
             before a secret lands in a commit",
            crate::LOCAL_CONFIG_NAME
        ));
    }

    // Read before the lock, because that is the only place it can be read: §5.3
    // holds the worktree lock across an entire hook, so the wait below can last
    // a repo's whole `timeout_ms`, and everything a removal must not act on is
    // something that *changed* during it. [`standing`] compares against this
    // once the lock is held. The checkout is true by construction — this
    // function is reached only through a `Discovery` that found one.
    let before = Before {
        checkout: true,
        entry: recorded,
        staged: match ev.kind {
            // Only a removal is about to destroy anything, and only a removal
            // reads the staged copy; the other two would pay a file read for an
            // answer nothing asks for.
            Kind::Removed => launcher::cached_teardown(&rt.state_dir, &keyed_on),
            _ => None,
        },
        keyed_on,
    };

    // SPEC §5.3: worktree lock first, ledger lock inside. Never the reverse.
    let _guard = match alloc::worktree_lock(&rt.state_dir, &ev.worktree_path, cfg.hooks.timeout_ms)
    {
        Ok(g) => g,
        Err(e) => {
            // A removal owes the same three obligations on this route as on the
            // orphan one — the two differ only in which of them Herdr's deletion
            // order happened to reach. `checkout_stands` is true by
            // construction here, since a `Discovery` found one to get this far,
            // so the staged copy belongs to whoever holds the path now.
            if ev.kind == Kind::Removed {
                return Ok(Handled {
                    code: report_removal_busy(
                        rt,
                        &before.keyed_on,
                        &mut rep,
                        &e.to_string(),
                        before.entry.as_ref(),
                        before.staged.is_some(),
                        true,
                    ),
                    has_state: true,
                });
            }
            rep.error(&format!("could not take the worktree lock: {e}"));
            rep.notify("paddock: busy", &format!("{}", e));
            return Ok(Handled {
                code: 1,
                has_state: true,
            });
        }
    };

    let code = match ev.kind {
        Kind::Created | Kind::Opened => {
            bring_up(rt, ev, &cfg, &ident, &alloc::RealProbe, &mut rep)?
        }
        Kind::Removed => tear_down(rt, ev, &cfg, &ident, &before, &mut rep)?,
    };
    Ok(Handled {
        code,
        has_state: true,
    })
}

/// The probe is a parameter because SPEC §5.4's real one answers by *binding*
/// `0.0.0.0:P`, so every claim taken through here competes for host ports with
/// whatever else is running on the machine. A test of what this function writes —
/// which spelling §5.6's copy is staged under, what lands in `.paddock/env.sh` —
/// would otherwise pass or fail on whether a port in the configured range
/// happened to be free at the moment it ran, and §12 wants those answers to be
/// about paddock.
fn bring_up<P: alloc::PortProbe>(
    rt: &Runtime,
    ev: &Event,
    cfg: &Config,
    ident: &Identity,
    probe: &P,
    rep: &mut Reporter,
) -> Result<i32> {
    let hook = match ev.kind {
        Kind::Created => cfg.hooks.setup.clone(),
        _ => cfg.hooks.reopen.clone(),
    };

    if hook.is_some() {
        rep.token("setup…");
    }

    let req = ClaimRequest {
        worktree_as_seen: ident.as_seen.clone(),
        canonical: ident.canonical.clone(),
        id: ident.id.clone(),
        block_size: cfg.ports.block_size,
        range_start: cfg.ports.range.start,
        range_end: cfg.ports.range.end,
        repo_key: ev.repo_key.clone(),
        repo_root: ev.repo_root.clone(),
        branch: ev.branch.clone(),
    };

    let claim = match alloc::claim(&rt.state_dir, &req, probe) {
        Ok(c) => c,
        Err(e) => {
            rep.error(&format!("port allocation failed: {e}"));
            rep.token("no ports");
            rep.notify("paddock: no ports", &e.to_string());
            return Ok(1);
        }
    };

    for p in &claim.pruned {
        rep.line(&format!(
            "pruned ledger entry for a worktree that is gone: {p}"
        ));
    }
    if let alloc::LoadOutcome::Quarantined { moved_to, reason } = &claim.load {
        rep.warn(&format!(
            "ports.json was unreadable ({reason}); moved to {} and rebuilt from empty",
            moved_to.display()
        ));
        rep.notify(
            "paddock: ledger rebuilt",
            &format!(
                "ports.json was unreadable and has been moved to {}",
                moved_to.display()
            ),
        );
    }
    if claim.reallocated {
        let was = claim
            .previous
            .map(|b| format!("{}-{}", b.base, b.last()))
            .unwrap_or_else(|| "none".into());
        rep.line(&format!(
            "reallocated: block {was} is no longer usable; now {}-{}",
            claim.block.base,
            claim.block.last()
        ));
    }

    let facts = facts_for(ev, ident, claim.block, cfg);
    let env = match Environment::build(cfg, &facts) {
        Ok(e) => e,
        Err(e) => {
            rep.error(&e.to_string());
            rep.token("config error");
            rep.notify("paddock: config error", &e.to_string());
            return Ok(1);
        }
    };

    // Resolving links here rather than at open time means a bad url is reported
    // once, now, with the rest of the setup report — instead of surprising
    // someone weeks later when they first press paddock.open.
    if let Err(e) = env.links(cfg) {
        rep.error(&e.to_string());
        rep.token("config error");
        rep.notify("paddock: config error", &e.to_string());
        return Ok(1);
    }

    if let Err(e) = launcher::write_env_sh(&ev.worktree_path, &env) {
        // SPEC §10: not writing the shim file is worth reporting and is never
        // fatal — everything paddock launches still carries the environment.
        rep.warn(&format!("{e}"));
    }

    // Taken now because `worktree.removed` arrives after the checkout has been
    // deleted, taking the hook script and the config with it.
    if let Err(e) = launcher::cache_teardown(
        &rt.state_dir,
        &claim.path_as_seen,
        cfg.hooks.teardown.as_deref(),
        &env,
        &facts.primary,
        cfg.hooks.timeout_ms,
    ) {
        rep.warn(&format!("could not stage the teardown hook: {e}"));
    }

    rep.line(&format!(
        "block {}-{} ({} ports){}",
        claim.block.base,
        claim.block.last(),
        claim.block.size,
        if cfg.ports.names.is_empty() {
            String::new()
        } else {
            format!(
                ": {}",
                cfg.ports
                    .names
                    .iter()
                    .map(|(n, o)| format!("{n}={}", claim.block.base + o))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        }
    ));

    let block_token = format!("{}-{}", claim.block.base, claim.block.last());

    let Some(hook) = hook else {
        rep.token(&block_token);
        report_primary_link(cfg, &env, rep);
        if claim.reallocated {
            rep.notify(
                "paddock: ports reallocated",
                &format!(
                    "{} now holds {}",
                    ev.worktree_path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    block_token
                ),
            );
        }
        return Ok(0);
    };

    let outcome = launcher::run_hook(&hook, &ev.worktree_path, &env, cfg.hooks.timeout_ms, rep)?;
    let label = if ev.kind == Kind::Created {
        "setup"
    } else {
        "reopen"
    };

    if outcome.ok() {
        rep.token(&block_token);
        report_primary_link(cfg, &env, rep);
        rep.notify(
            &format!("paddock: {label} done"),
            &format!("{block_token} · {}", human_ms(outcome.duration_ms)),
        );
        Ok(0)
    } else {
        rep.token("setup failed");
        rep.notify(
            &format!("paddock: {label} failed"),
            &format!("{}\n{}", outcome.describe(), rep.log_hint()),
        );
        Ok(1)
    }
}

/// The `removed` whose checkout was still on disk when `dispatch` routed it.
///
/// Rare against Herdr 0.8.0, which deletes the checkout before firing the event
/// (§5.6) and so sends essentially every removal to [`release_orphan`] — but the
/// two carry identical obligations and answer to the same [`standing`] and the
/// same [`stand_down`], because which one runs is decided by a race inside
/// another program and a user cannot tell from the outside which they got.
fn tear_down(
    rt: &Runtime,
    ev: &Event,
    cfg: &Config,
    ident: &Identity,
    before: &Before,
    rep: &mut Reporter,
) -> Result<i32> {
    // What this removal owns is [`standing`]'s question rather than this event's.
    // `dispatch` chose this path from a `Discovery` taken at process start and
    // then waited out whatever hook held the lock — §4.6's default `timeout_ms`
    // alone is fifteen minutes — and every key in this module is the worktree
    // path, so a `herdr worktree create` landing on it during that wait leaves
    // the entry, the staged copy and the lock all reading as this worktree's
    // while describing the new one.
    let entry = match standing(rt, ev, ident, before) {
        Ok(e) => e,
        Err(s) => return stand_down(rt, ev, &before.keyed_on, rep, s),
    };

    // SPEC §5.6: teardown runs *before* the entry is released, because it needs
    // the ports to stop the services bound to them.
    let block = Block {
        base: entry.base,
        size: entry.size,
    };
    let block_token = format!("{}-{}", block.base, block.last());
    // `workspace` is null on removal, so the event carries no repo key or root.
    // The ledger recorded both at `created`, which is why they are stored.
    let mut ev = ev.clone();
    if ev.repo_key.is_empty() {
        ev.repo_key = entry.repo_key.clone();
    }
    if ev.repo_root.is_empty() {
        ev.repo_root = entry.repo_root.clone();
    }
    if ev.branch.is_empty() {
        ev.branch = entry.branch.clone();
    }

    // Nothing between here and the release may return early. §5.6 releases the
    // block even when the teardown could not be run at all, and a `?` here
    // leaks it for as long as the ledger entry outlives the checkout.
    let mut hook_failed = None;
    let mut hook_ms = None;
    if let Some(hook) = &cfg.hooks.teardown {
        // No reason to resolve an environment when no hook will use it.
        let facts = facts_for(&ev, ident, block, cfg);
        match Environment::build(cfg, &facts) {
            Ok(env) => {
                match launcher::run_hook(hook, &ev.worktree_path, &env, cfg.hooks.timeout_ms, rep) {
                    Ok(o) if o.ok() => hook_ms = Some(o.duration_ms),
                    Ok(o) => hook_failed = Some(o.describe()),
                    Err(e) => {
                        rep.error(&e.to_string());
                        hook_failed = Some(e.to_string());
                    }
                }
            }
            Err(e) => {
                rep.error(&e.to_string());
                hook_failed = Some(format!(
                    "the teardown environment could not be resolved: {e}"
                ));
            }
        }
    }

    // Released even when teardown failed: a permanently leaked block is worse
    // than an orphaned container the user can see and kill (SPEC §5.6).
    let mut release_failed = None;
    match alloc::release(&rt.state_dir, &ident.as_seen, &ident.canonical) {
        Ok(Some(e)) => rep.line(&format!(
            "released block {}-{}",
            e.base,
            e.base + e.size - 1
        )),
        Ok(None) => rep.line("ledger entry was already gone"),
        Err(e) => {
            rep.error(&format!("could not release the ledger entry: {e}"));
            release_failed = Some(e.to_string());
        }
    }
    launcher::forget_teardown(&rt.state_dir, &before.keyed_on);
    rep.clear_tokens();

    if hook_failed.is_none() && release_failed.is_none() {
        report_removal_done(rep, &block_token, hook_ms);
        return Ok(0);
    }
    Ok(report_removal_failure(
        rep,
        &block_token,
        hook_failed,
        release_failed,
    ))
}

/// SPEC §9's "one per completed hook: result, duration, allocated block", for
/// the half of a removal that runs one.
///
/// A removal that ran no teardown completed no hook and gets no notification:
/// the block going back is not news, and §9's budget is one per hook rather than
/// one per event. Both removal paths run the same declared `[hooks] teardown`,
/// so both owe this — a user who is told when the checkout happened to outlive
/// the event and told nothing when it did not is being shown a race inside
/// Herdr.
fn report_removal_done(rep: &mut Reporter, block: &str, hook_ms: Option<u128>) {
    let Some(ms) = hook_ms else { return };
    rep.notify(
        "paddock: teardown done",
        &format!("released {block} · {}", human_ms(ms)),
    );
}

/// The one notification a failed removal owes the user.
///
/// §5.6's two halves fail independently: a teardown that leaves containers
/// running and a release that leaves the block recorded are different problems
/// with different fixes, and a user told about only one of them chases the
/// wrong one. The promise that the block went back anyway is printed only when
/// it did.
/// The one notification a removal that never got the worktree lock owes, for
/// both routes into a removal.
///
/// Nothing is released here. §5.3's wait expires only against a holder that is
/// still alive, so failing means a process is running a hook against these
/// ports — a teardown beside it is the failure the lexical key exists to
/// prevent — or that the state directory cannot be written, which is no better
/// a moment to start destroying things. The entry stays recorded and is
/// ordinary garbage for §5.5's prune once that process is gone.
///
/// The staged copy is the one thing no later event revisits, since a worktree
/// gets exactly one `removed`, so whether it is still this removal's to clear is
/// what the checkout answers. A configured worktree standing at the path means a
/// `created` owns the key now and `cache_teardown` wrote *its* copy under the
/// lock this removal lost; with the checkout gone nothing can fire for this path
/// again, and keeping the file only leaves a resolved `[env]` on disk that
/// nothing will ever run.
fn report_removal_busy(
    rt: &Runtime,
    keyed_on: &Path,
    rep: &mut Reporter,
    why: &str,
    entry: Option<&alloc::Entry>,
    staged: bool,
    checkout_stands: bool,
) -> i32 {
    if !checkout_stands {
        launcher::forget_teardown(&rt.state_dir, keyed_on);
    }
    rep.error(&format!("could not take the worktree lock: {why}"));

    let mut body = vec![why.to_string()];
    if let Some(held) = entry {
        body.push(format!(
            "Block {}-{} stays recorded until that process is gone.",
            held.base,
            held.base + held.size - 1
        ));
    }
    if staged {
        body.push(if checkout_stands {
            "The staged teardown did not run; it is left for the worktree that holds \
             this path now."
                .to_string()
        } else {
            "The staged teardown did not run and has been discarded.".to_string()
        });
    }
    rep.notify("paddock: busy", &body.join("\n"));
    rep.clear_tokens();
    1
}

fn report_removal_failure(
    rep: &mut Reporter,
    block: &str,
    hook: Option<String>,
    release: Option<String>,
) -> i32 {
    let title = if hook.is_some() {
        "paddock: teardown failed"
    } else {
        "paddock: release failed"
    };
    let mut body: Vec<String> = Vec::new();
    if let Some(why) = hook {
        body.push(why);
    }
    match release {
        Some(why) => {
            body.push(format!("the ledger entry could not be released: {why}"));
            body.push(format!(
                "Block {block} is still recorded and will be reclaimed on a later allocation."
            ));
        }
        None => body.push(format!("Block {block} was released anyway.")),
    }
    body.push(rep.log_hint());
    rep.notify(title, &body.join("\n"));
    1
}

/// A `removed` whose checkout is already gone — which, measured against 0.8.0,
/// is what *every* `herdr worktree remove` looks like: the directory is deleted
/// before the event fires. The config and the hook script went with it, so the
/// teardown runs from the copy [`launcher::cache_teardown`] took at `created`.
///
/// Three obligations run through every exit below and no early return may skip
/// one: the staged teardown is run or deliberately not run, the staged copy is
/// cleared or deliberately kept — it is `0600`, it holds the resolved `[env]`,
/// and a worktree gets exactly one `removed`, so no later event for this path
/// will consume it — and the sidebar tokens go with the worktree they described.
/// [`tear_down`] carries the same three through the same [`standing`] and
/// [`stand_down`], so the obligations do not depend on which path Herdr's
/// deletion order happens to pick.
fn release_orphan(rt: &Runtime, ev: &Event) -> Result<Handled> {
    let ident = identify(&ev.worktree_path, &ev.repo_name);
    let read = alloc::lookup(&rt.state_dir, &ident.as_seen, &ident.canonical);
    let recorded = read.as_ref().ok().and_then(|e| e.clone());
    let keyed_on = alloc::ledger::recorded_as_seen(
        recorded.as_ref().map_or("", |e| e.path_as_seen.as_str()),
        &ident.as_seen,
    )
    .to_path_buf();
    let staged = launcher::cached_teardown(&rt.state_dir, &keyed_on);

    // §3.1's silence, and the two things that buy an exception to it: a ledger
    // entry, and a staged copy that only a setup under this very key can have
    // written. With neither, this is a repo paddock has never touched and the
    // log, the notification and the lock directory below would all be first
    // state.
    //
    // An unreadable ledger is not a third exception. It is one machine-wide file
    // shared by every repo, so it answers identically for a worktree that has an
    // entry and one that never did, and treating it as evidence would put a line
    // on stderr — which Herdr records in the plugin command log — for every
    // `worktree.removed` in every repo that has never heard of paddock. That is
    // why nothing below reports it until a `Reporter` exists to report it into:
    // the gate above is what decides paddock may speak here at all — and, through
    // [`Handled`], whether the machine-wide sweep that follows this event may
    // speak either.
    if recorded.is_none() && staged.is_none() {
        return Ok(Handled {
            code: 0,
            has_state: false,
        });
    }

    // §5.6: at `removed` the ledger is the only surviving record of the
    // worktree, and the identity in it is the one every earlier event logged
    // under. The staged copy carries the same id, which is what keeps this
    // removal's log beside the others when the ledger is the thing that could
    // not be read — re-deriving identity here reads the worktree label instead
    // of the repo name and produces a different id.
    let id = recorded
        .as_ref()
        .map(|e| e.id.clone())
        .or_else(|| {
            staged
                .as_ref()
                .and_then(|t| t.vars.get("PADDOCK_ID").cloned())
        })
        .unwrap_or_else(|| ident.id.clone());
    let mut rep = Reporter::open(rt, &id, "removed", Some(&ev.workspace_id));
    if let Err(e) = &read {
        // Worth a line of its own even though [`standing`] asks again under the
        // ledger lock: this is the read that sized the wait below and chose the
        // identity above, so a reader who sees the staged copy's `PADDOCK_ID`
        // rather than the ledger's has the reason here.
        rep.warn(&format!("{e}"));
    }

    // SPEC §5.3 holds the worktree lock across the entire hook, and this is the
    // path that actually runs one: Herdr deletes the checkout first, so dispatch
    // returns here long before it reaches its own lock. §5.6 sizes the wait at
    // "the staged hook's `timeout_ms`", because that is the hook about to run
    // under it. With nothing staged there is no hook, so no number here
    // describes anything and there is nothing to hold a Herdr event process open
    // for: the release is all that is left, and §5.5's prune performs exactly
    // that the moment the holder exits.
    let taking = match &staged {
        Some(t) => alloc::worktree_lock(&rt.state_dir, &ident.as_seen, t.timeout_ms),
        None => alloc::lock::worktree_lock_no_hook(&rt.state_dir, &ident.as_seen),
    };
    let _guard = match taking {
        Ok(g) => g,
        Err(e) => {
            // Nothing is released here on purpose. A live holder's lock is
            // never taken from it, so failing here means either that a process
            // is running a hook against these ports — and a teardown beside it
            // is the failure §5.3's lexical key exists to prevent — or that the
            // state directory itself cannot be written, which is no better a
            // moment to start destroying things. The entry left behind is
            // ordinary garbage for §5.5's prune to reclaim once that process is
            // gone — a leak bounded by another process's lifetime beats an
            // unbounded corruption.
            return Ok(Handled {
                code: report_removal_busy(
                    rt,
                    &keyed_on,
                    &mut rep,
                    &e.to_string(),
                    recorded.as_ref(),
                    staged.is_some(),
                    Discovery::at(&ev.worktree_path).found(),
                ),
                has_state: true,
            });
        }
    };

    let before = Before {
        checkout: false,
        entry: recorded,
        staged,
        keyed_on,
    };
    let entry = match standing(rt, ev, &ident, &before) {
        Ok(e) => e,
        Err(s) => {
            return Ok(Handled {
                code: stand_down(rt, ev, &before.keyed_on, &mut rep, s)?,
                has_state: true,
            })
        }
    };
    let block = format!("{}-{}", entry.base, entry.base + entry.size - 1);

    // SPEC §5.6's ordering holds: teardown first, so it still has the ports it
    // needs to stop what is bound to them; release afterwards regardless. The
    // copy that runs is the one read before the wait, which [`standing`] has
    // just confirmed is still the copy on disk: a directory any `created` for
    // this path was free to rewrite is not evidence until something has compared
    // it, and the ports in a copy staged against a reallocated block stop the
    // wrong services.
    let mut failed = None;
    let mut hook_ms = None;
    match &before.staged {
        Some(t) => {
            rep.line(&format!(
                "{} is gone; running the teardown staged at setup, from {}",
                ev.worktree_path.display(),
                t.cwd.display()
            ));
            // The three names `env::LIFECYCLE_ONLY` marks describe one hook
            // invocation rather than the checkout, so all three come from *this*
            // event: the copy was resolved at setup, and its workspace id names
            // a workspace that may have closed days ago — a teardown passing it
            // to `herdr --workspace` would target the wrong one. §2.2 allows it
            // to be empty on removal, which is the honest value when the event
            // carries none.
            let mut vars = t.vars.clone();
            vars.insert("PADDOCK_EVENT".into(), "removed".into());
            vars.insert("PADDOCK_WORKSPACE_ID".into(), ev.workspace_id.clone());
            vars.insert(
                "PADDOCK_FORCED".into(),
                if ev.forced { "1".into() } else { String::new() },
            );
            // The primary checkout can itself be gone if the whole repo was
            // deleted; fall back to a directory that certainly exists rather
            // than failing to spawn.
            let cwd = if t.cwd.is_dir() {
                t.cwd.clone()
            } else {
                std::env::temp_dir()
            };
            match launcher::run_hook_with(&t.script, &cwd, &vars, t.timeout_ms, &mut rep) {
                Ok(o) if o.ok() => hook_ms = Some(o.duration_ms),
                Ok(o) => failed = Some(o.describe()),
                Err(e) => failed = Some(e.to_string()),
            }
        }
        None => rep.line(&format!(
            "{} is gone and no teardown was declared; releasing block {block}",
            ev.worktree_path.display()
        )),
    }

    let mut release_failed = None;
    match alloc::release(&rt.state_dir, &ident.as_seen, &ident.canonical) {
        Ok(Some(_)) => rep.line(&format!("released block {block}")),
        Ok(None) => rep.line("ledger entry was already gone"),
        Err(e) => {
            rep.error(&format!("could not release the ledger entry: {e}"));
            release_failed = Some(e.to_string());
        }
    }
    launcher::forget_teardown(&rt.state_dir, &before.keyed_on);
    rep.clear_tokens();

    let code = if failed.is_none() && release_failed.is_none() {
        report_removal_done(&mut rep, &block, hook_ms);
        0
    } else {
        report_removal_failure(&mut rep, &block, failed, release_failed)
    };
    Ok(Handled {
        code,
        has_state: true,
    })
}

/// Everything a removal read about this path *before* it waited for the worktree
/// lock.
///
/// §5.3 holds that lock across an entire hook, so a removal can wait out a whole
/// setup — fifteen minutes at §4.6's default `timeout_ms` — before it acts on
/// anything. Nothing it reads afterwards is evidence on its own: a checkout at
/// this path, a ledger entry and a staged copy are exactly what an untroubled
/// removal finds too. What tells them apart is having *changed*, and only a
/// reading taken before the wait can show that.
struct Before {
    /// Whether a configured checkout stood here when the event was routed, which
    /// is what decides the meaning of one standing here now. For a removal whose
    /// checkout was already gone (§5.6's ordinary case, since Herdr deletes it
    /// before firing) a worktree back at this path is a `created` that has taken
    /// the key over; for a removal whose checkout outlived the event it is just
    /// the checkout the event named.
    checkout: bool,
    entry: Option<alloc::Entry>,
    staged: Option<launcher::CachedTeardown>,
    /// The spelling this removal keys the staged copy on, taken from `entry`
    /// before the wait so the reading above, the re-reading under the lock and
    /// the deletion afterwards all name one directory. Comparing two different
    /// directories reads as a takeover that never happened and leaves a live
    /// worktree's block released.
    keyed_on: PathBuf,
}

/// What a removal still owns once the worktree lock has closed behind it: the
/// entry §5.6 lets it tear down and release, or the reason it may do neither.
type Standing = std::result::Result<alloc::Entry, StandDown>;

/// Why a removal stops short of §5.6's teardown-then-release.
enum StandDown {
    /// No entry is recorded for this path: §5.5's prune took it while the
    /// removal waited, or none was ever claimed here. Either way the ports it
    /// named are the ledger's to hand on now.
    Reclaimed,
    /// Something under this key belongs to another worktree. Everything keyed on
    /// the path describes that worktree, so none of it is this removal's to run,
    /// release or delete.
    Superseded(&'static str),
    /// Nobody can say — and §5.6 treats that as "unknown", never as "no entry".
    Unknown(String),
}

/// The question a removal must answer before it destroys anything, asked only
/// once the worktree lock is held.
///
/// Two things can change during a wait as long as a setup hook. The checkout can
/// come back: `herdr worktree remove art-902 && herdr worktree create art-902`
/// recreates it at the same lexical path, and that path is every key in this
/// module — the ledger entry, the staged copy and the lock all read as the old
/// worktree's while describing the new one, so a removal that did not look would
/// run `docker compose down -v` against the setup that just finished and then
/// free a live worktree's ports. And §5.5's prune can decide the entry is
/// garbage, because from the deletion of the checkout until this release the
/// entry looks exactly like the garbage prune collects.
///
/// Three readings answer it, and each sees what the others cannot:
///
/// - **The checkout**, which settles the recreate above whenever the replacement
///   is still on disk — and only for a removal whose own checkout was already
///   gone, since otherwise a directory here is the one the event named.
/// - **The staged copy**, which every `created` and `opened` rewrites
///   ([`launcher::cache_teardown`]) and which only a checkout at this path can
///   produce. It is the one reading that sees §5.5's fast path, where a second
///   claim of a block that is still the right shape and still free returns it
///   and rewrites nothing at all.
/// - **The ledger entry**, which catches a second claim that did rewrite — a
///   reallocation — including one whose own checkout has since gone again.
///
/// None of the three is a proof and neither is the conjunction: a `created` that
/// re-staged byte-identical content after a fast-path re-claim, in a repo that
/// declares no teardown to stage, leaves nothing here to see. What they bound is
/// the damage, by refusing every case where a replacement worktree is live and
/// observable; what a removal declines to touch, §5.5's prune reclaims later.
///
/// The ledger lock is what orders the entry read against prune's decision. Prune
/// takes its decision and publishes it under that lock, so a lock-free read can
/// see an entry a prune has already dropped in memory and is about to save.
/// Taking the lock also settles the race in the other direction: this process
/// already holds the worktree lock, so a prune that has not yet looked finds
/// [`alloc::lock::worktree_is_busy`] true and leaves the entry alone. §5.3's
/// ordering is intact — worktree lock first, ledger lock inside — and the guard
/// is released here rather than held across the hook, which would stall every
/// claim on the machine for the length of a teardown.
fn standing(rt: &Runtime, ev: &Event, ident: &Identity, before: &Before) -> Standing {
    if !before.checkout && Discovery::at(&ev.worktree_path).found() {
        return Err(StandDown::Superseded(
            "a configured worktree lives at this path again",
        ));
    }
    if !same_staging(
        before.staged.as_ref(),
        launcher::cached_teardown(&rt.state_dir, &before.keyed_on).as_ref(),
    ) {
        return Err(StandDown::Superseded("its teardown was staged again"));
    }
    let _ledger = match alloc::lock::ledger_lock(&rt.state_dir) {
        Ok(g) => g,
        Err(e) => return Err(StandDown::Unknown(e.to_string())),
    };
    match alloc::lookup(&rt.state_dir, &ident.as_seen, &ident.canonical) {
        // Only a `claim` rewrites an entry, so a difference in any field is a
        // second worktree at this path rather than a change of mind about this
        // one. Sameness is the weaker half and says only that no claim
        // *reallocated*, which is why it is not asked alone.
        Ok(Some(now)) => match &before.entry {
            Some(b) if *b != now => {
                Err(StandDown::Superseded("its ledger entry was claimed again"))
            }
            _ => Ok(now),
        },
        Ok(None) => Err(StandDown::Reclaimed),
        Err(e) => Err(StandDown::Unknown(e.to_string())),
    }
}

/// Whether two readings of the staged copy are the same staging.
///
/// Field by field rather than by timestamp: [`launcher::cache_teardown`] writes
/// through `write_atomic`, so every re-stage is a fresh inode, and an `opened`
/// of this same worktree that changed nothing would then read as a takeover and
/// leak the block. The content is what distinguishes two worktrees at one path —
/// a replacement carries its own `PADDOCK_WORKSPACE_ID` and, once the block
/// moves, its own ports.
fn same_staging(
    a: Option<&launcher::CachedTeardown>,
    b: Option<&launcher::CachedTeardown>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.script == y.script
                && x.cwd == y.cwd
                && x.timeout_ms == y.timeout_ms
                && x.vars == y.vars
        }
        _ => false,
    }
}

/// The exits a removal takes when [`standing`] says the state under this key is
/// not its to act on.
///
/// Shared by both removal paths on purpose. §5.6's obligations do not depend on
/// whether Herdr had finished deleting the checkout when the event fired, and a
/// user cannot tell which path they got — so any difference between the two is a
/// difference they would experience as randomness.
fn stand_down(
    rt: &Runtime,
    ev: &Event,
    keyed_on: &Path,
    rep: &mut Reporter,
    why: StandDown,
) -> Result<i32> {
    match why {
        StandDown::Reclaimed => {
            // The staged copy names ports the ledger no longer says are this
            // worktree's, so running it would stop whatever holds them now. It
            // is `0600` and holds the resolved `[env]`, and a worktree gets
            // exactly one `removed`, so unrun means deleted rather than left.
            rep.line(
                "no ledger entry for this worktree: either it went back to circulation while \
                 this removal waited for the lock, or none was ever claimed here. Nothing is \
                 released, and the staged teardown is discarded unrun",
            );
            launcher::forget_teardown(&rt.state_dir, keyed_on);
            rep.clear_tokens();
            Ok(0)
        }
        StandDown::Superseded(what) => {
            // The staged copy stays: under this key it describes the worktree
            // that took the path over, and that worktree's own `removed` is
            // what runs it.
            rep.warn(&format!(
                "{what}, so this removal is stale: nothing was torn down and nothing released"
            ));
            rep.clear_tokens();
            Ok(0)
        }
        StandDown::Unknown(why) => {
            // Neither half of §5.6 can be done on a guess: releasing an entry
            // nobody can read risks handing out live ports, and running the
            // teardown risks stopping another worktree's services.
            //
            // The staged copy is a separate question with a different answer,
            // and the checkout gives it: with a configured worktree at this path
            // the copy is something a later `removed` can still consume, while
            // with the checkout gone no event will ever fire for this path again
            // and keeping the file only strands a resolved `[env]` at `0600`
            // that nothing will ever run. The busy exit above answers the same
            // question the same way.
            let consumable = Discovery::at(&ev.worktree_path).found();
            if !consumable {
                launcher::forget_teardown(&rt.state_dir, keyed_on);
            }
            rep.error(&format!("could not confirm this worktree's block: {why}"));
            let body = format!(
                "{why}\nNothing was torn down or released. {}\n{}",
                if consumable {
                    "The staged teardown is left for the worktree at this path."
                } else {
                    "The staged teardown has been discarded."
                },
                rep.log_hint()
            );
            rep.notify("paddock: removal stopped", &body);
            rep.clear_tokens();
            Ok(1)
        }
    }
}

pub fn facts_for(ev: &Event, ident: &Identity, block: Block, _cfg: &Config) -> Facts {
    Facts {
        event: ev.kind.as_str().to_string(),
        worktree: ident.canonical.clone(),
        primary: if ev.repo_root.is_empty() {
            ident.canonical.clone()
        } else {
            PathBuf::from(&ev.repo_root)
        },
        branch: ev.branch.clone(),
        repo_key: ev.repo_key.clone(),
        id: ident.id.clone(),
        workspace_id: ev.workspace_id.clone(),
        block,
        forced: ev.forced,
    }
}

fn report_primary_link(cfg: &Config, env: &Environment, rep: &mut Reporter) {
    let Ok(links) = env.links(cfg) else { return };
    let Some(link) = links.iter().find(|l| l.primary) else {
        return;
    };
    let badge = match link.port {
        Some(p) => format!("{} :{p}", link.display()),
        None => link.display(),
    };
    rep.link_token(&badge);
}

fn human_ms(ms: u128) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::testsupport::TempDir;
    use crate::alloc::FakeProbe;
    use std::fs;
    use std::time::{Duration, Instant};

    /// The `timeout_ms` every staged teardown below is written with, sized for
    /// the machine rather than for the one `echo` these scripts run.
    ///
    /// Same reason as `launcher::tests::HOOK_BUDGET_MS`, which documents it in
    /// full: a hook's budget is wall clock from `spawn`, and while this suite
    /// runs a freshly `exec`'d shell can sit in dyld for seconds before it
    /// reaches `main`. At 5 s that headroom ran out once in thirty runs and took
    /// `a_removal_confirms_its_entry_under_the_ledger_lock` with it. No test
    /// here asserts a teardown times out, so no test here should be able to lose
    /// that race.
    const STAGED_HOOK_BUDGET_MS: u64 = 60_000;

    const CREATED: &str = r#"{
      "event": "worktree_created",
      "data": {
        "type": "worktree_created",
        "workspace": {
          "workspace_id": "ws-1", "label": "art-902", "active_tab_id": "t1",
          "number": 1, "pane_count": 1, "tab_count": 1, "focused": true,
          "agent_status": "idle", "tokens": {},
          "worktree": {
            "repo_key": "/repo/.git", "repo_name": "reporting-platform",
            "repo_root": "/repo", "checkout_path": "/wt/art-902",
            "is_linked_worktree": true
          }
        },
        "worktree": {
          "path": "/wt/art-902", "label": "art-902", "is_bare": false,
          "is_detached": false, "is_prunable": false, "is_linked_worktree": true,
          "branch": "art-902-human-review-gate", "open_workspace_id": "ws-1"
        }
      }
    }"#;

    fn removed_event(wt: &Path, primary: &Path) -> Event {
        Event {
            kind: Kind::Removed,
            already_open: false,
            forced: false,
            worktree_path: wt.to_path_buf(),
            branch: "main".into(),
            workspace_id: String::new(),
            repo_key: "/repo/.git".into(),
            repo_name: "repo".into(),
            repo_root: primary.to_string_lossy().into_owned(),
        }
    }

    /// Claim a block for `wt` under the fixed id `repo_deadbeef`, so the log
    /// directory these tests read is a known name.
    fn claim_for(state: &Path, wt: &Path, primary: &Path, cfg: &Config) -> Block {
        let ident = identify(wt, "repo");
        let req = ClaimRequest {
            worktree_as_seen: ident.as_seen.clone(),
            canonical: ident.canonical.clone(),
            id: "repo_deadbeef".into(),
            block_size: cfg.ports.block_size,
            range_start: cfg.ports.range.start,
            range_end: cfg.ports.range.end,
            repo_key: "/repo/.git".into(),
            repo_root: primary.to_string_lossy().into_owned(),
            branch: "main".into(),
        };
        alloc::claim(state, &req, &FakeProbe::all_free())
            .unwrap()
            .block
    }

    #[cfg(unix)]
    fn executable(p: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(p, body).unwrap();
        fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A state directory that cannot be written is `lock::acquire`'s hard-error
    /// arm — the lock cannot be made now and will not become available by
    /// waiting, which is the busy exit without the wait.
    #[cfg(unix)]
    fn chmod(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A worktree with a block and no teardown to run — the repo that declares
    /// no `[hooks] teardown`, which is most of them.
    fn removed_with_no_teardown(state: &Path, wt: &Path, primary: &Path) -> (Runtime, Event) {
        fs::write(wt.join(crate::CONFIG_NAME), "version = 1\n").unwrap();
        let cfg = config::load(&Discovery::at(wt)).unwrap();
        claim_for(state, wt, primary, &cfg);
        let ev = removed_event(wt, primary);
        fs::remove_dir_all(wt).unwrap();
        (Runtime::for_test(state), ev)
    }

    /// Exactly what `herdr worktree remove` leaves behind: a claimed block, a
    /// staged teardown, and no checkout.
    #[cfg(unix)]
    fn removed_with_staged_teardown(
        state: &Path,
        wt: &Path,
        primary: &Path,
        script_body: &str,
    ) -> (Runtime, Event) {
        executable(&wt.join("teardown.sh"), script_body);
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[ports]\nnames = [\"WEB_PORT\"]\n[hooks]\nteardown = \"teardown.sh\"\n",
        )
        .unwrap();

        let cfg = config::load(&Discovery::at(wt)).unwrap();
        let ident = identify(wt, "repo");
        let block = claim_for(state, wt, primary, &cfg);
        let ev = removed_event(wt, primary);
        let facts = facts_for(&ev, &ident, block, &cfg);
        let env = Environment::build(&cfg, &facts).unwrap();
        launcher::cache_teardown(
            state,
            &ident.as_seen,
            cfg.hooks.teardown.as_deref(),
            &env,
            primary,
            STAGED_HOOK_BUDGET_MS,
        )
        .unwrap();

        fs::remove_dir_all(wt).unwrap();
        (Runtime::for_test(state), ev)
    }

    /// The same worktree with its checkout still standing: a claimed block, a
    /// staged teardown, and a `.paddock.toml` `Discovery` can still find — which
    /// is the state `dispatch` routes to [`tear_down`] rather than to
    /// [`release_orphan`].
    #[cfg(unix)]
    fn configured_worktree(state: &Path, wt: &Path, primary: &Path, script_body: &str) -> Config {
        executable(&wt.join("teardown.sh"), script_body);
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[ports]\nnames = [\"WEB_PORT\"]\n[hooks]\nteardown = \"teardown.sh\"\n",
        )
        .unwrap();
        let cfg = config::load(&Discovery::at(wt)).unwrap();
        let block = claim_for(state, wt, primary, &cfg);
        stage_teardown(state, wt, primary, &cfg, block, "ws-at-setup");
        cfg
    }

    /// A setup's staged copy, written the way `bring_up` writes it, so a second
    /// call is a second setup rather than an edited file.
    #[cfg(unix)]
    fn stage_teardown(
        state: &Path,
        wt: &Path,
        primary: &Path,
        cfg: &Config,
        block: Block,
        workspace: &str,
    ) {
        let ident = identify(wt, "repo");
        let mut created = removed_event(wt, primary);
        created.kind = Kind::Created;
        created.workspace_id = workspace.into();
        let env = Environment::build(cfg, &facts_for(&created, &ident, block, cfg)).unwrap();
        launcher::cache_teardown(
            state,
            &ident.as_seen,
            cfg.hooks.teardown.as_deref(),
            &env,
            primary,
            STAGED_HOOK_BUDGET_MS,
        )
        .unwrap();
    }

    /// A copy staged *for* `worktree` but keyed on `staged_under`, which is what
    /// an open reporting a spelling other than the recorded one leaves behind:
    /// the directory a `removed` reads is named after the entry, and this one is
    /// named after an event that will not repeat. `PADDOCK_WORKTREE` is the only
    /// thing in it that still says which worktree it belongs to.
    #[cfg(unix)]
    fn stage_stray(
        state: &Path,
        primary: &Path,
        worktree: &Path,
        staged_under: &Path,
        hook: &Path,
        cfg: &Config,
    ) {
        let ev = removed_event(worktree, primary);
        let ident = identify(worktree, "repo");
        let facts = facts_for(
            &ev,
            &ident,
            Block {
                base: 3100,
                size: 1,
            },
            cfg,
        );
        let env = Environment::build(cfg, &facts).unwrap();
        launcher::cache_teardown(
            state,
            staged_under,
            Some(hook),
            &env,
            primary,
            STAGED_HOOK_BUDGET_MS,
        )
        .unwrap();
    }

    /// One checkout under the two spellings §5.1 distinguishes: `home-link/wt-a`,
    /// reached through a symlink, and the resolved path underneath it. Both name
    /// this directory while it exists, so a `created` reported under one and a
    /// `removed` reported under the other — a `~` expansion that changed, a
    /// worktrees root that became a link, a server upgrade between the two
    /// events — describe the same worktree, and the entry is the only surviving
    /// record of which one the setup used.
    ///
    /// Left standing on return, with nothing claimed and nothing staged, so a
    /// caller can drive the setup through [`dispatch`] itself.
    #[cfg(unix)]
    fn linked_checkout(td: &TempDir, script: &str) -> (PathBuf, PathBuf) {
        let real = td.child_dir("checkouts/wt-a");
        std::os::unix::fs::symlink(td.join("checkouts"), td.join("home-link")).unwrap();
        let as_seen = td.join("home-link").join("wt-a");
        let resolved = fs::canonicalize(&as_seen).unwrap();
        assert_ne!(
            as_seen, resolved,
            "the fixture must actually go through a symlink"
        );

        executable(&real.join("teardown.sh"), script);
        fs::write(
            real.join(crate::CONFIG_NAME),
            "version = 1\n[hooks]\nteardown = \"teardown.sh\"\n",
        )
        .unwrap();
        (as_seen, resolved)
    }

    /// The same checkout with the setup already behind it: a block claimed and a
    /// teardown staged under the symlinked spelling, exactly where `bring_up`
    /// puts one.
    #[cfg(unix)]
    fn two_spellings(
        td: &TempDir,
        state: &Path,
        primary: &Path,
        script: &str,
    ) -> (PathBuf, PathBuf) {
        let (as_seen, resolved) = linked_checkout(td, script);
        let cfg = config::load(&Discovery::at(&as_seen)).unwrap();
        let block = claim_for(state, &as_seen, primary, &cfg);
        stage_teardown(state, &as_seen, primary, &cfg, block, "ws-at-setup");
        (as_seen, resolved)
    }

    /// The readings `dispatch` takes before it queues for the worktree lock,
    /// which is the only moment they can be taken. `checkout` is true because
    /// `dispatch` reaches [`tear_down`] only through a `Discovery` that found
    /// one.
    fn before_the_wait(state: &Path, wt: &Path) -> Before {
        let ident = identify(wt, "repo");
        let entry = alloc::lookup(state, &ident.as_seen, &ident.canonical)
            .ok()
            .flatten();
        let keyed_on = alloc::ledger::recorded_as_seen(
            entry.as_ref().map_or("", |e| e.path_as_seen.as_str()),
            &ident.as_seen,
        )
        .to_path_buf();
        let staged = launcher::cached_teardown(state, &keyed_on);
        Before {
            checkout: true,
            entry,
            staged,
            keyed_on,
        }
    }

    /// An open driven through [`bring_up`] exactly as [`dispatch`] drives one —
    /// same config, same identity, same reporter — but with a scripted probe.
    ///
    /// §5.4's real probe answers by binding `0.0.0.0:P`, so a claim taken through
    /// `dispatch` competes for host ports with everything else on the machine and
    /// with every other test binding one. §12 puts the allocator's cases on
    /// [`FakeProbe`] for that reason, and a test about what an open *writes* has
    /// even less business holding a real socket than one about allocation does.
    #[cfg(unix)]
    fn opened_through_bring_up(rt: &Runtime, ev: &Event, probe: &FakeProbe) -> i32 {
        let cfg = config::load(&Discovery::at(&ev.worktree_path)).unwrap();
        let mut ident = identify(&ev.worktree_path, &ev.repo_name);
        if let Some(e) = alloc::lookup(&rt.state_dir, &ident.as_seen, &ident.canonical)
            .ok()
            .flatten()
        {
            ident.id = e.id;
        }
        let mut rep = Reporter::open(rt, &ident.id, ev.kind.as_str(), Some(&ev.workspace_id));
        bring_up(rt, ev, &cfg, &ident, probe, &mut rep).unwrap()
    }

    /// A ledger a full disk truncated mid-write: `Ledger::load_readonly` refuses
    /// to read it and, correctly, refuses to answer "no entry" (§10).
    fn truncate_ledger(state: &Path) {
        fs::write(state.join("ports.json"), "{ truncated by a full disk").unwrap();
    }

    /// §5.1's identity as the staged copy recorded it, which is the one every
    /// event for this worktree logged under. Re-deriving it once the checkout is
    /// gone answers with the lexical path where `created` had a canonical one.
    #[cfg(unix)]
    fn staged_id(state: &Path, wt: &Path) -> String {
        launcher::cached_teardown(state, wt).unwrap().vars["PADDOCK_ID"].clone()
    }

    /// Everything the Reporter wrote for `id`. With `socket_path: None` there is
    /// no client, so `notify` lands here as `notify: <title> — <body>`.
    fn only_log(state: &Path, id: &str) -> String {
        let dir = state.join("logs").join(id);
        let mut out = String::new();
        for e in fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            if e.path().extension().is_some_and(|x| x == "log") {
                out.push_str(&fs::read_to_string(e.path()).unwrap());
            }
        }
        out
    }

    #[test]
    fn a_created_payload_parses() {
        let e = Event::parse(Some("worktree.created"), CREATED).unwrap();
        assert_eq!(e.kind, Kind::Created);
        assert_eq!(e.worktree_path, PathBuf::from("/wt/art-902"));
        assert_eq!(e.branch, "art-902-human-review-gate");
        assert_eq!(e.workspace_id, "ws-1");
        assert_eq!(e.repo_name, "reporting-platform");
        assert_eq!(e.repo_root, "/repo");
        assert!(!e.already_open);
    }

    #[test]
    fn an_unenveloped_payload_parses_too() {
        let raw = r#"{"type":"worktree_opened","already_open":true,
                      "worktree":{"path":"/wt/x","label":"x","branch":null}}"#;
        let e = Event::parse(None, raw).unwrap();
        assert_eq!(e.kind, Kind::Opened);
        assert!(e.already_open);
        // SPEC §2.2: a detached HEAD has no branch, and nothing may key on it.
        assert_eq!(e.branch, "");
    }

    #[test]
    fn a_removal_survives_a_null_workspace() {
        let raw = r#"{"event":"worktree_removed","data":{
            "type":"worktree_removed","forced":true,"workspace_id":"ws-9",
            "workspace":null,
            "worktree":{"path":"/wt/gone","label":"gone","branch":null}}}"#;
        let e = Event::parse(None, raw).unwrap();
        assert_eq!(e.kind, Kind::Removed);
        assert!(e.forced);
        assert_eq!(e.workspace_id, "ws-9");
        assert_eq!(e.repo_root, "");
        assert_eq!(e.repo_name, "gone");
    }

    #[test]
    fn a_non_worktree_event_is_rejected_rather_than_guessed_at() {
        let raw = r#"{"event":"pane_created","data":{"type":"pane_created"}}"#;
        assert!(Event::parse(None, raw).is_err());
    }

    #[test]
    fn identity_is_stable_across_ports_and_branches_and_hashes_the_path() {
        let a = identify(Path::new("/wt/art-902"), "reporting-platform");
        let b = identify(Path::new("/wt/art-902"), "reporting-platform");
        assert_eq!(a.id, b.id);
        assert!(a.id.starts_with("reporting_platform_"));
        assert_eq!(a.id.len(), "reporting_platform_".len() + 8);

        // Two paths that sanitize to the same name still differ by hash.
        let c = identify(Path::new("/wt/other"), "reporting.platform");
        assert_ne!(a.id, c.id);
    }

    #[test]
    fn identity_survives_a_worktree_that_is_already_gone() {
        let missing = Path::new("/definitely/not/here/wt-x");
        let i = identify(missing, "repo");
        assert!(!i.canonical_resolved);
        assert!(!i.id.is_empty());
        // Whatever else changes at teardown, the lock key must not.
        assert_eq!(
            alloc::worktree_lock_key(missing),
            alloc::worktree_lock_key(Path::new("/definitely/./not/here/../here/wt-x"))
        );
    }

    /// SPEC §5.3 holds the worktree lock "across the entire hook", and this is
    /// the path every real removal takes. The staged hook is the witness: it
    /// records whether the lock directory was there while it ran.
    #[cfg(unix)]
    #[test]
    fn an_orphan_removal_runs_its_staged_teardown_under_the_worktree_lock() {
        let td = TempDir::new("event-orphan-lock");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let lock = state.join(format!("wt.{}.lock.d", alloc::worktree_lock_key(&wt)));
        let script = format!(
            "#!/bin/sh\nif [ -d '{}' ]; then echo held > '{}'; else echo free > '{}'; fi\n",
            lock.display(),
            witness.display(),
            witness.display()
        );

        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, &script);
        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);
        assert_eq!(
            fs::read_to_string(&witness).unwrap().trim(),
            "held",
            "the teardown ran with no mutual exclusion at all"
        );
        assert!(!lock.exists(), "the lock outlived the removal");
        assert!(launcher::cached_teardown(&state, &wt).is_none());
        assert!(alloc::lookup(&state, &wt, &util::lexical_normalize(&wt))
            .unwrap()
            .is_none());
    }

    /// §5.6's copy is reached through the ledger, so it has to be keyed the way
    /// the ledger answers. `Ledger::find` matches the canonical key as well as
    /// the recorded `path_as_seen`, and a removal reporting the resolved
    /// spelling of a checkout set up through a symlink is exactly the input
    /// where the two differ: the entry is found, and a copy keyed on this
    /// event's own spelling is not. The repo's teardown then never runs, the
    /// removal says none was declared, and the `0600` copy holding the resolved
    /// `[env]` is left with nothing that will ever consume it.
    #[cfg(unix)]
    #[test]
    fn a_removal_reporting_the_resolved_path_runs_the_teardown_staged_under_the_symlinked_one() {
        let td = TempDir::new("event-orphan-two-spellings");
        let state = td.child_dir("state");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let (as_seen, resolved) = two_spellings(&td, &state, &primary, &script);

        // `herdr worktree remove`: the checkout goes first, so nothing left can
        // prove the two spellings ever named one directory.
        fs::remove_dir_all(td.join("checkouts")).unwrap();
        assert!(fs::canonicalize(&as_seen).is_err());

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&resolved, &primary);
        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);

        assert!(
            witness.exists(),
            "the staged teardown never ran, so the repo's containers and volumes are still up"
        );
        assert!(
            launcher::cached_teardown(&state, &as_seen).is_none(),
            "a resolved environment was left where nothing will ever run it"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(
            !log.contains("no teardown was declared"),
            "the removal reported a falsehood about a teardown it had staged: {log}"
        );
        assert!(
            alloc::lookup(&state, &resolved, &resolved)
                .unwrap()
                .is_none(),
            "the block was not released"
        );
    }

    /// The same divergence on the route Herdr's deletion order sometimes picks
    /// instead. Here the checkout outlived the event, so the teardown runs from
    /// the `.paddock.toml` still on disk and only the staged copy is at stake —
    /// and §5.6 gives it exactly one owner, this removal.
    #[cfg(unix)]
    #[test]
    fn a_removal_on_the_surviving_checkout_route_clears_the_copy_staged_under_the_recorded_path() {
        let td = TempDir::new("event-teardown-two-spellings");
        let state = td.child_dir("state");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let (as_seen, resolved) = two_spellings(&td, &state, &primary, &script);

        let rt = Runtime::for_test(&state);
        assert_eq!(
            dispatch(&rt, &removed_event(&resolved, &primary))
                .unwrap()
                .code,
            0
        );

        assert!(witness.exists(), "the declared teardown never ran");
        assert!(
            alloc::lookup(&state, &resolved, &resolved)
                .unwrap()
                .is_none(),
            "the block was not released"
        );
        assert!(
            launcher::cached_teardown(&state, &as_seen).is_none(),
            "a resolved environment was left where nothing will ever run it"
        );
    }

    /// The other half of keying §5.6's copy on the entry: the writing half, which
    /// only a setup and a reopen driven all the way through [`bring_up`] reach.
    ///
    /// §5.5's fast path hands a recorded block back without rewriting the entry,
    /// so the spelling the ledger holds is the first claim's for the worktree's
    /// whole life, and the removal reads the copy through that entry. A reopen
    /// that keyed its copy on the spelling *its* event carried would write a
    /// second `0600` copy under a name no `removed` ever looks for, and leave the
    /// one the removal does read holding the previous open's `[env]` — a teardown
    /// running with a stale `PADDOCK_WORKSPACE_ID` and stale ports, beside a
    /// resolved environment nothing on the machine consumes.
    ///
    /// Both opens run against a scripted probe. What is under test is which key
    /// the copy is written under, and a `RealProbe` would decide that on whether
    /// §4.9's default range was free at two separate instants on the machine
    /// running the suite: a port going busy between the two turns the second open
    /// into §5.5's reallocation, which records this event's spelling for good
    /// reasons and answers a question nobody asked here.
    #[cfg(unix)]
    #[test]
    fn a_reopen_restages_under_the_recorded_spelling_not_the_one_it_was_reported_with() {
        let td = TempDir::new("event-reopen-two-spellings");
        let state = td.child_dir("state");
        let primary = td.child_dir("primary");
        let (as_seen, resolved) = linked_checkout(&td, "#!/bin/sh\nexit 0\n");
        let rt = Runtime::for_test(&state);
        let probe = FakeProbe::all_free();

        // `created`, reported through the symlink: the entry records that
        // spelling and the copy is staged under it.
        let mut created = removed_event(&as_seen, &primary);
        created.kind = Kind::Created;
        created.workspace_id = "ws-at-setup".into();
        assert_eq!(opened_through_bring_up(&rt, &created, &probe), 0);
        assert!(
            launcher::cached_teardown(&state, &as_seen).is_some(),
            "the setup staged nothing for a removal to find"
        );

        // `opened`, reported under the resolved spelling — a `~` expansion that
        // changed, a worktrees root that became a link, a server upgrade.
        let mut opened = removed_event(&resolved, &primary);
        opened.kind = Kind::Opened;
        opened.workspace_id = "ws-at-reopen".into();
        assert_eq!(opened_through_bring_up(&rt, &opened, &probe), 0);

        assert!(
            launcher::cached_teardown(&state, &resolved).is_none(),
            "the reopen stranded a second resolved environment under its own spelling"
        );
        assert_eq!(
            launcher::cached_teardown(&state, &as_seen).unwrap().vars["PADDOCK_WORKSPACE_ID"],
            "ws-at-reopen",
            "the copy the removal will read still holds the setup's environment"
        );
    }

    /// §5.6 gives every staged copy exactly one consumer — the `removed` of the
    /// worktree it was staged for — and two inputs leave a copy no such event
    /// will ever name: §5.5's reallocating open, which stages under this event's
    /// spelling and abandons the one before it, and a removal reporting a
    /// spelling that reaches neither the entry nor the copy. Each abandoned
    /// directory is `0600` over a resolved `[env]`, `.paddock.local.toml`
    /// included, so leaving them is one live secret per stranded worktree kept
    /// for as long as the machine lasts.
    ///
    /// A removal is where the collecting belongs and both of the ways it can be
    /// got wrong are pinned here. The live set has to be the ledger's, or a
    /// worktree whose checkout is merely gone loses the copy its own `removed`
    /// was about to run; and the sweep has to happen once this removal's own
    /// worktree lock is released, or [`launcher::sweep_teardowns`] reads that
    /// hold as a removal in flight and spares precisely the copies this worktree
    /// stranded.
    #[cfg(unix)]
    #[test]
    fn a_removal_collects_the_staged_copies_no_recorded_worktree_claims() {
        let td = TempDir::new("event-sweep");
        // Canonical from the start: on a machine whose temp directory is itself
        // reached through a symlink, an as-seen path and its resolved form are
        // two spellings, and this fixture is about which copies a *removal* can
        // see rather than about that divergence.
        let root = fs::canonicalize(td.path()).unwrap();
        let state = root.join("state");
        let primary = root.join("primary");
        let wt = root.join("wt-a");
        let declaring = root.join("declaring");
        let recorded_elsewhere = root.join("wt-c");
        for d in [&state, &primary, &wt, &declaring, &recorded_elsewhere] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(declaring.join(crate::CONFIG_NAME), "version = 1\n").unwrap();
        let cfg = config::load(&Discovery::at(&declaring)).unwrap();
        let hook = declaring.join("teardown.sh");
        executable(&hook, "#!/bin/sh\nexit 0\n");
        let witness = root.join("witness");

        // Claimed while both checkouts are still standing: §5.5's prune runs
        // inside every claim, and a claim taken after either directory went
        // would reclaim the other's entry and turn the removal below into a
        // stand-down that tears nothing down.
        claim_for(&state, &recorded_elsewhere, &primary, &cfg);
        let _ = removed_with_staged_teardown(
            &state,
            &wt,
            &primary,
            &format!("#!/bin/sh\necho ran > '{}'\n", witness.display()),
        );
        fs::remove_dir_all(&recorded_elsewhere).unwrap();

        let unclaimed = root.join("ghost");
        let strays = [&unclaimed, &recorded_elsewhere, &wt];
        for worktree in strays {
            let staged_under = root.join("home-link").join(worktree.file_name().unwrap());
            stage_stray(&state, &primary, worktree, &staged_under, &hook, &cfg);
            assert!(launcher::cached_teardown(&state, &staged_under).is_some());
        }

        let json = format!(
            r#"{{"event":"worktree_removed","data":{{"type":"worktree_removed",
               "worktree":{{"path":"{}","label":"wt-a","branch":"main"}}}}}}"#,
            wt.display()
        );
        let mut rt = Runtime::for_test(&state);
        rt.event = Some("worktree.removed".into());
        rt.event_json = Some(json);
        assert_eq!(run(&rt), 0);
        assert!(
            witness.exists(),
            "the fixture stopped being a removal that runs its staged teardown"
        );
        assert!(
            alloc::lookup(&state, &wt, &wt).unwrap().is_none(),
            "the block was not released"
        );

        let staged_under =
            |worktree: &Path| root.join("home-link").join(worktree.file_name().unwrap());
        assert!(
            launcher::cached_teardown(&state, &staged_under(&unclaimed)).is_none(),
            "a resolved environment no worktree claims was kept for the life of the machine"
        );
        assert!(
            launcher::cached_teardown(&state, &staged_under(&wt)).is_none(),
            "the copy this very worktree stranded outlived its own removal"
        );
        assert!(
            launcher::cached_teardown(&state, &staged_under(&recorded_elsewhere)).is_some(),
            "took the copy of a worktree the ledger still records, which its own removal was \
             about to run"
        );
        assert!(
            launcher::cached_teardown(&state, &wt).is_none(),
            "the removal left its own staged copy behind"
        );
    }

    /// The sweep's live set has to answer for every input
    /// [`alloc::Ledger::find`] answers for, and §5.1's two spellings are where
    /// the two come apart. A checkout reached through a symlink — a symlinked
    /// home, macOS's `/tmp`, a worktrees root that is a link — records the
    /// symlinked spelling in its entry, is keyed by the resolved one, and stages
    /// its copy under the recorded spelling with the resolved one written inside
    /// it as `PADDOCK_WORKTREE`. A live set that offers only the recorded
    /// spelling therefore never names what the copy calls itself.
    ///
    /// `git worktree remove` in a plain shell fires no event (§5.5), so the entry
    /// outlives the checkout until the next claim prunes it, and every removal
    /// elsewhere on the machine sweeps inside that window. Taking the copy there
    /// is the leak's own failure mode turned around: the `removed` that follows
    /// finds the entry through `find`, finds no copy, reports that no teardown
    /// was declared, and releases the block with the repo's containers and
    /// volumes still up.
    #[cfg(unix)]
    #[test]
    fn the_sweep_keeps_the_copy_of_a_symlinked_worktree_the_ledger_still_records() {
        let td = TempDir::new("event-sweep-symlink");
        let state = td.child_dir("state");
        let primary = td.child_dir("primary");
        let (as_seen, resolved) = two_spellings(&td, &state, &primary, "#!/bin/sh\nexit 0\n");
        assert_ne!(as_seen, resolved);
        assert!(launcher::cached_teardown(&state, &as_seen).is_some());

        // Another worktree, whose removal is the event that sweeps. Claimed while
        // both checkouts still stand, since §5.5's prune runs inside every claim.
        let elsewhere = td.child_dir("wt-elsewhere");
        removed_with_staged_teardown(&state, &elsewhere, &primary, "#!/bin/sh\nexit 0\n");

        // The symlinked checkout goes with no event of its own.
        fs::remove_dir_all(td.join("checkouts")).unwrap();
        assert!(fs::canonicalize(&as_seen).is_err());

        let json = format!(
            r#"{{"event":"worktree_removed","data":{{"type":"worktree_removed",
               "worktree":{{"path":"{}","label":"wt-elsewhere","branch":"main"}}}}}}"#,
            elsewhere.display()
        );
        let mut rt = Runtime::for_test(&state);
        rt.event = Some("worktree.removed".into());
        rt.event_json = Some(json);
        assert_eq!(run(&rt), 0);

        assert!(
            alloc::lookup(&state, &as_seen, &util::lexical_normalize(&as_seen))
                .unwrap()
                .is_some(),
            "the fixture stopped being a worktree the ledger still records"
        );
        assert!(
            launcher::cached_teardown(&state, &as_seen).is_some(),
            "the sweep discarded the teardown of a worktree the ledger still records: its \
             own removal will now report that none was declared and release the block with \
             the repo's containers and volumes still up"
        );
    }

    /// The other half of the live set, and the half a symlinked checkout cannot
    /// reach: what the entry *recorded*, which is the one thing that says where
    /// the copy was staged.
    ///
    /// §5.1's two spellings are both resolved at claim time, and neither is
    /// re-derived afterwards — so a worktrees root that is re-pointed between
    /// the claim and the next open moves the canonical path out from under an
    /// entry that goes on recording the spelling every event has used. The copy
    /// is still staged under that recorded spelling, which is the directory the
    /// `removed` will read, but the resolved path inside it now
    /// names the new root and matches neither the entry's key nor its checkout,
    /// which was deleted along with the old root. A live set holding keys alone
    /// therefore names nothing about this copy at all, and the copy the entry's
    /// own removal is going to run is collected while the entry is live: that
    /// `removed` then reports no teardown was declared and releases the block
    /// with the repo's containers and volumes still up.
    #[cfg(unix)]
    #[test]
    fn the_sweep_keeps_the_copy_staged_where_a_live_entry_says_it_was_staged() {
        let td = TempDir::new("event-sweep-moved-root");
        let root = fs::canonicalize(td.path()).unwrap();
        let state = root.join("state");
        let primary = root.join("primary");
        for d in [&state, &primary] {
            fs::create_dir_all(d).unwrap();
        }
        let declare = |wt: &Path| {
            fs::create_dir_all(wt).unwrap();
            executable(&wt.join("teardown.sh"), "#!/bin/sh\nexit 0\n");
            fs::write(
                wt.join(crate::CONFIG_NAME),
                "version = 1\n[hooks]\nteardown = \"teardown.sh\"\n",
            )
            .unwrap();
        };

        // The worktrees root as it stood when the block was claimed: the entry
        // is keyed on `r1/wt-a` and records `home-link/wt-a`.
        let before = root.join("r1/wt-a");
        declare(&before);
        std::os::unix::fs::symlink(root.join("r1"), root.join("home-link")).unwrap();
        let as_seen = root.join("home-link/wt-a");
        let cfg = config::load(&Discovery::at(&as_seen)).unwrap();
        claim_for(&state, &as_seen, &primary, &cfg);

        // The worktree whose removal is the event that sweeps. Claimed while
        // both checkouts still stand, since §5.5's prune runs inside every
        // claim.
        let elsewhere = td.child_dir("wt-elsewhere");
        removed_with_staged_teardown(&state, &elsewhere, &primary, "#!/bin/sh\nexit 0\n");

        // The root is re-pointed and the old one goes with it. Nothing about
        // the entry changes: it is still keyed on a path that no longer exists
        // and still records the spelling Herdr keeps reporting.
        let now = root.join("r2/wt-a");
        declare(&now);
        fs::remove_file(root.join("home-link")).unwrap();
        std::os::unix::fs::symlink(root.join("r2"), root.join("home-link")).unwrap();
        fs::remove_dir_all(root.join("r1")).unwrap();
        assert_eq!(fs::canonicalize(&as_seen).unwrap(), now);

        // The open that follows stages under the recorded spelling, as
        // `bring_up` does, and writes the canonical path it resolves *now* into
        // the copy as `PADDOCK_WORKTREE`.
        let cfg = config::load(&Discovery::at(&as_seen)).unwrap();
        let hook = now.join("teardown.sh");
        stage_stray(&state, &primary, &as_seen, &as_seen, &hook, &cfg);
        assert_eq!(
            launcher::cached_teardown(&state, &as_seen).unwrap().vars["PADDOCK_WORKTREE"],
            now.to_string_lossy(),
            "the fixture stopped being a copy whose resolved path left its entry behind"
        );

        // A copy no entry names at all, so a sweep that collects nothing cannot
        // pass this.
        let ghost = root.join("ghost");
        let ghost_staged = root.join("home-link/ghost");
        stage_stray(&state, &primary, &ghost, &ghost_staged, &hook, &cfg);

        // And the checkout goes the way §5.5 describes: no event of its own,
        // so the entry outlives it until the next claim prunes it.
        fs::remove_dir_all(root.join("r2")).unwrap();

        let json = format!(
            r#"{{"event":"worktree_removed","data":{{"type":"worktree_removed",
               "worktree":{{"path":"{}","label":"wt-elsewhere","branch":"main"}}}}}}"#,
            elsewhere.display()
        );
        let mut rt = Runtime::for_test(&state);
        rt.event = Some("worktree.removed".into());
        rt.event_json = Some(json);
        assert_eq!(run(&rt), 0);

        assert!(
            alloc::lookup(&state, &as_seen, &util::lexical_normalize(&as_seen))
                .unwrap()
                .is_some(),
            "the fixture stopped being a worktree the ledger still records"
        );
        assert!(
            launcher::cached_teardown(&state, &as_seen).is_some(),
            "the sweep discarded the copy staged under the very spelling the live entry \
             records, which is the one its own removal will read"
        );
        assert!(
            launcher::cached_teardown(&state, &ghost_staged).is_none(),
            "the sweep collected nothing at all, so it was never asked about the copy above"
        );
    }

    /// The other half of what the ledger holds about a worktree. An entry from a
    /// paddock predating [`alloc::Entry::path_as_seen`] records no spelling, and
    /// §5.1's key is then the whole of what names it — the same canonical path
    /// `cache_teardown` wrote into its copy as `PADDOCK_WORKTREE`. A live set
    /// built from recorded spellings alone has nothing at all from such an
    /// entry, so its copy reads as a stray and the sweep takes the teardown of a
    /// worktree [`alloc::Ledger::find`] still answers for.
    #[cfg(unix)]
    #[test]
    fn the_sweep_keeps_the_copy_of_an_entry_that_records_no_spelling() {
        let td = TempDir::new("event-sweep-legacy");
        let state = td.child_dir("state");
        let primary = td.child_dir("primary");
        let wt = td.child_dir("wt-legacy");
        executable(&wt.join("teardown.sh"), "#!/bin/sh\nexit 0\n");
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[hooks]\nteardown = \"teardown.sh\"\n",
        )
        .unwrap();
        let cfg = config::load(&Discovery::at(&wt)).unwrap();
        let ident = identify(&wt, "repo");
        stage_teardown(
            &state,
            &wt,
            &primary,
            &cfg,
            Block {
                base: 3100,
                size: 1,
            },
            "ws-at-setup",
        );

        // Another worktree, whose removal is the event that sweeps. Claimed
        // first, because §5.5's prune runs inside every claim and the entry
        // below describes a checkout that is about to go.
        let elsewhere = td.child_dir("wt-elsewhere");
        removed_with_staged_teardown(&state, &elsewhere, &primary, "#!/bin/sh\nexit 0\n");

        // What a paddock from before the field left behind: keyed canonically,
        // with nothing to say about how Herdr spelled the path.
        let path = alloc::ledger::ledger_path(&state);
        let (mut led, _) = alloc::Ledger::load(&path).unwrap();
        led.blocks.insert(
            alloc::ledger::key_for(&ident.canonical),
            alloc::Entry {
                base: 3100,
                size: 1,
                id: "repo_deadbeef".into(),
                path_as_seen: String::new(),
                repo_key: "/repo/.git".into(),
                repo_root: primary.to_string_lossy().into_owned(),
                branch: "main".into(),
                claimed_at: "2026-08-08T11:48:00Z".into(),
            },
        );
        led.save(&path).unwrap();
        fs::remove_dir_all(&wt).unwrap();

        let json = format!(
            r#"{{"event":"worktree_removed","data":{{"type":"worktree_removed",
               "worktree":{{"path":"{}","label":"wt-elsewhere","branch":"main"}}}}}}"#,
            elsewhere.display()
        );
        let mut rt = Runtime::for_test(&state);
        rt.event = Some("worktree.removed".into());
        rt.event_json = Some(json);
        assert_eq!(run(&rt), 0);

        assert!(
            launcher::cached_teardown(&state, &wt).is_some(),
            "the sweep discarded the teardown of a worktree the ledger records by its key"
        );
    }

    /// §3.1 governs this file above everything else, and the sweep is the one
    /// thing here that is machine-wide while the event triggering it is not:
    /// `worktree.removed` fires for every repo on the machine. In a repo paddock
    /// was never set up in, "no log, no notification, no state" leaves it nothing
    /// to collect and nothing to say — and its one line goes to stderr, which
    /// Herdr keeps in the plugin command log of the repo that got the event,
    /// naming a worktree in some other one.
    ///
    /// The staged copy left standing is the evidence, because the sweep is the
    /// only thing on the machine that would take it.
    #[cfg(unix)]
    #[test]
    fn a_removal_in_a_repo_paddock_never_touched_collects_nothing() {
        let td = TempDir::new("event-sweep-untouched");
        let root = fs::canonicalize(td.path()).unwrap();
        let state = root.join("state");
        let primary = root.join("primary");
        let declaring = root.join("declaring");
        for d in [&state, &primary, &declaring] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(declaring.join(crate::CONFIG_NAME), "version = 1\n").unwrap();
        let cfg = config::load(&Discovery::at(&declaring)).unwrap();
        let hook = declaring.join("teardown.sh");
        executable(&hook, "#!/bin/sh\nexit 0\n");

        // Exactly what the sweep exists for: a `0600` resolved `[env]` for a
        // worktree no entry names and no checkout stands at.
        let ghost = root.join("ghost");
        let staged_under = root.join("home-link/ghost");
        stage_stray(&state, &primary, &ghost, &staged_under, &hook, &cfg);

        // A `worktree.removed` in a repo with no config, no ledger entry and no
        // staged copy of its own.
        let stranger = root.join("stranger");
        let json = format!(
            r#"{{"event":"worktree_removed","data":{{"type":"worktree_removed",
               "worktree":{{"path":"{}","label":"stranger","branch":"main"}}}}}}"#,
            stranger.display()
        );
        let mut rt = Runtime::for_test(&state);
        rt.event = Some("worktree.removed".into());
        rt.event_json = Some(json);
        assert_eq!(run(&rt), 0);

        assert!(
            launcher::cached_teardown(&state, &staged_under).is_some(),
            "a repo paddock was never set up in ran the machine-wide sweep, so it also \
             wrote a line about another repo's worktree into that repo's command log"
        );
        assert!(
            !state.join("logs").exists(),
            "a repo that never used paddock got a log directory out of it"
        );
    }

    /// §5.6 gives the removal "the staged hook's `timeout_ms` as its wait", and
    /// a removal with nothing staged has no hook and therefore no such number.
    /// Borrowing a default one makes a Herdr event process sit on a lock it only
    /// wants in order to release a block — work §5.5's prune does for free the
    /// moment the holder exits.
    #[test]
    fn a_removal_with_nothing_staged_does_not_queue_for_a_hook_it_will_not_run() {
        let td = TempDir::new("event-orphan-no-hook");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_no_teardown(&state, &wt, &primary);

        let held = alloc::worktree_lock(&state, &wt, 900_000).unwrap();
        let started = Instant::now();
        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 1);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the removal queued for a hook nobody staged"
        );
        assert!(
            alloc::lookup(&state, &wt, &util::lexical_normalize(&wt))
                .unwrap()
                .is_some(),
            "the block was released under a live holder"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("could not take the worktree lock"), "{log}");
        drop(held);
    }

    /// §3.1: paddock receives this event for every repo on the machine, and the
    /// ledger is one file for all of them. An unreadable one says nothing about
    /// whether *this* worktree ever had an entry, so it cannot be the reason a
    /// repo with no `.paddock.toml` is told paddock failed — nor the reason it
    /// gets a line in the plugin command log, which is what "no log, no
    /// notification, no state" costs when a machine-wide file is the thing that
    /// broke. Nothing here may reach stderr either, and the absent log directory
    /// is the proof: the reporter is the only channel that complaint has, and it
    /// does not exist until §3.1's gate has been passed.
    #[test]
    fn an_unreadable_ledger_stays_silent_in_a_repo_paddock_never_touched() {
        let td = TempDir::new("event-orphan-unreadable");
        let state = td.child_dir("state");
        let primary = td.child_dir("primary");
        let wt = td.join("wt-never-here");
        truncate_ledger(&state);

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);
        assert!(
            !state.join("logs").exists(),
            "a repo that never used paddock got a log directory out of it"
        );
    }

    /// The other side of the same gate. Where paddock *does* have state the
    /// unreadable ledger has to be said out loud, because it is why the identity
    /// this log is filed under came from the staged copy rather than from the
    /// entry — and §5.6 leans on that identity being the one every earlier event
    /// used.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_ledger_is_reported_where_paddock_already_has_state() {
        let td = TempDir::new("event-orphan-unreadable-ours");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        let id = staged_id(&state, &wt);
        truncate_ledger(&state);

        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 1);
        let log = only_log(&state, &id);
        assert!(
            log.lines()
                .any(|l| l.contains("WARN") && l.contains("ports.json")),
            "the read that chose this log's own identity went unexplained: {log}"
        );
    }

    /// §5.6's staged copy has exactly one owner — this function — and holds the
    /// resolved `[env]`, secrets included. An entry pruned or quarantined before
    /// the event arrives must still take it with it, since no later event for a
    /// checkout that is gone will ever come back for it.
    #[cfg(unix)]
    #[test]
    fn a_removal_whose_entry_is_already_gone_still_clears_the_staged_copy() {
        let td = TempDir::new("event-orphan-pruned");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());

        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, &script);
        let canonical = util::lexical_normalize(&wt);
        alloc::release(&state, &wt, &canonical).unwrap().unwrap();

        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);
        assert!(
            launcher::cached_teardown(&state, &wt).is_none(),
            "a resolved environment outlived the worktree it was resolved for"
        );
        assert!(
            !witness.exists(),
            "the teardown ran against ports another worktree may already hold"
        );
    }

    /// The busy exit still owes the user an answer about the staged copy. With
    /// the checkout gone, nothing will ever fire for this path again, so keeping
    /// it means a `0600` file holding the resolved `[env]` stays on disk for
    /// good with no teardown left that could consume it.
    #[cfg(unix)]
    #[test]
    fn a_removal_that_cannot_take_the_lock_does_not_strand_a_resolved_environment() {
        let td = TempDir::new("event-orphan-busy-staged");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        // The log directory has to exist before the state directory closes.
        fs::create_dir_all(state.join("logs").join("repo_deadbeef")).unwrap();

        chmod(&state, 0o500);
        let code = release_orphan(&rt, &ev);
        chmod(&state, 0o700);

        assert_eq!(code.unwrap().code, 1);
        assert!(
            launcher::cached_teardown(&state, &wt).is_none(),
            "a resolved environment was left behind by a removal that gave up"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("could not take the worktree lock"), "{log}");
        assert!(log.contains("discarded"), "{log}");
    }

    /// The mirror of the same exit: a configured worktree back at this path
    /// means the copy under this key is *its* copy, written by the setup that
    /// holds the lock we could not take.
    #[cfg(unix)]
    #[test]
    fn a_removal_that_loses_the_race_leaves_the_staged_copy_to_whoever_took_the_path() {
        let td = TempDir::new("event-orphan-busy-retaken");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(crate::CONFIG_NAME), "version = 1\n").unwrap();

        chmod(&state, 0o500);
        let code = release_orphan(&rt, &ev);
        chmod(&state, 0o700);

        assert_eq!(code.unwrap().code, 1);
        assert!(
            launcher::cached_teardown(&state, &wt).is_some(),
            "the removal deleted the teardown staged for the worktree that replaced it"
        );
    }

    /// Which route a `removed` takes is Herdr's deletion order, not a difference
    /// in what the removal owes: a checkout that outlived the event reaches
    /// `tear_down` through `dispatch`, and giving up on the lock there owes the
    /// same account of the block and the staged copy as the orphan route does.
    #[cfg(unix)]
    #[test]
    fn a_removal_reaching_tear_down_gives_up_the_way_the_orphan_route_does() {
        let td = TempDir::new("event-dispatch-busy");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        fs::create_dir_all(state.join("logs").join("repo_deadbeef")).unwrap();
        // Still configured when the event fires, so `Discovery` finds it and
        // `dispatch` never reaches `release_orphan`.
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(crate::CONFIG_NAME), "version = 1\n").unwrap();

        chmod(&state, 0o500);
        let code = dispatch(&rt, &ev);
        chmod(&state, 0o700);

        assert_eq!(code.unwrap().code, 1);
        assert!(
            launcher::cached_teardown(&state, &wt).is_some(),
            "the copy belongs to the worktree standing at this path"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("could not take the worktree lock"), "{log}");
        assert!(log.contains("left for the worktree"), "{log}");
    }

    /// `herdr worktree remove art-902 && herdr worktree create art-902`: every
    /// key here is the lexical path, so the new worktree's entry, staged copy and
    /// lock all read as the old one's while the removal waits behind the setup
    /// hook.
    #[cfg(unix)]
    #[test]
    fn a_worktree_recreated_at_the_same_path_is_not_torn_down_by_the_old_removal() {
        let td = TempDir::new("event-orphan-recreated");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());

        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, &script);
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(crate::CONFIG_NAME), "version = 1\n").unwrap();

        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);
        assert!(
            !witness.exists(),
            "the old removal tore down the worktree that replaced it"
        );
        assert!(
            alloc::lookup(&state, &wt, &identify(&wt, "repo").canonical)
                .unwrap()
                .is_some(),
            "a live worktree's ports went back into circulation"
        );
        assert!(
            launcher::cached_teardown(&state, &wt).is_some(),
            "the new worktree's staged teardown was deleted by the old removal"
        );
    }

    /// The same collision with the checkout already gone again — a worktree
    /// created at this path and removed a second time while the first removal
    /// queued. The second claim is a real one, through `alloc::claim`, because a
    /// hand-edited entry proves only that this comparison compares: what has to
    /// hold is that a claim which *reallocates* leaves a difference here at all.
    #[cfg(unix)]
    #[test]
    fn an_entry_claimed_again_under_the_same_path_is_not_this_removals_to_release() {
        let td = TempDir::new("event-orphan-reclaimed");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        let ident = identify(&wt, "repo");
        let read_before_the_wait = alloc::lookup(&state, &wt, &ident.canonical)
            .unwrap()
            .unwrap();

        // The replacement worktree, claiming for itself. Its predecessor's
        // containers still hold that block, so §5.5 reallocates rather than
        // handing the same one back.
        fs::create_dir_all(&wt).unwrap();
        let cfg = config::load(&Discovery::at(&wt)).unwrap();
        let held = Block {
            base: read_before_the_wait.base,
            size: read_before_the_wait.size,
        };
        let req = ClaimRequest {
            worktree_as_seen: ident.as_seen.clone(),
            canonical: ident.canonical.clone(),
            id: "repo_deadbeef".into(),
            block_size: cfg.ports.block_size,
            range_start: cfg.ports.range.start,
            range_end: cfg.ports.range.end,
            repo_key: "/repo/.git".into(),
            repo_root: primary.to_string_lossy().into_owned(),
            branch: "main".into(),
        };
        let again = alloc::claim(&state, &req, &FakeProbe::new(held.ports())).unwrap();
        assert_ne!(again.block.base, held.base, "the claim did not reallocate");
        fs::remove_dir_all(&wt).unwrap();

        let stale = Before {
            checkout: false,
            entry: Some(read_before_the_wait),
            staged: launcher::cached_teardown(&state, &wt),
            keyed_on: wt.clone(),
        };
        assert!(
            matches!(
                standing(&rt, &ev, &ident, &stale),
                Err(StandDown::Superseded(_))
            ),
            "a removal released a block that had been claimed again since it read it"
        );

        let current = Before {
            entry: alloc::lookup(&state, &wt, &ident.canonical).unwrap(),
            ..stale
        };
        assert!(standing(&rt, &ev, &ident, &current).is_ok());
    }

    /// §5.5's fast path is the common re-claim: a recorded block that is still
    /// the right size, still in range and still free comes back unchanged and
    /// nothing is written, so the ledger cannot tell a second `created` at this
    /// path from none at all. The staged copy can — `cache_teardown` runs on
    /// every `created` and `opened`, and only a checkout at this path produces
    /// either event.
    #[cfg(unix)]
    #[test]
    fn a_teardown_staged_again_under_the_same_path_is_not_this_removals_to_run() {
        let td = TempDir::new("event-orphan-restaged");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let ident = identify(&wt, "repo");
        let cfg = configured_worktree(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        let stale = Before {
            checkout: false,
            entry: alloc::lookup(&state, &wt, &ident.canonical).unwrap(),
            staged: launcher::cached_teardown(&state, &wt),
            keyed_on: wt.clone(),
        };

        // The replacement worktree's setup: it re-claims the block it finds
        // recorded, so the entry it leaves behind is byte-identical.
        let block = claim_for(&state, &wt, &primary, &cfg);
        stage_teardown(&state, &wt, &primary, &cfg, block, "ws-that-took-the-path");
        assert_eq!(
            alloc::lookup(&state, &wt, &ident.canonical).unwrap(),
            stale.entry,
            "the re-claim rewrote the entry, so this is not the fast path"
        );
        fs::remove_dir_all(&wt).unwrap();

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        assert!(
            matches!(
                standing(&rt, &ev, &ident, &stale),
                Err(StandDown::Superseded(_))
            ),
            "a removal claimed a teardown another worktree staged under this key"
        );
    }

    /// §5.5's prune decides and publishes under the ledger lock, so a removal
    /// that re-reads without it can see an entry the prune holding that lock has
    /// already dropped and is about to save — and then stop services on ports
    /// the same prune is handing to the next worktree.
    #[cfg(unix)]
    #[test]
    fn a_removal_confirms_its_entry_under_the_ledger_lock() {
        let td = TempDir::new("event-orphan-ledger-lock");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, &script);

        let ledger = alloc::lock::ledger_lock(&state).unwrap();
        let removal = std::thread::spawn(move || release_orphan(&rt, &ev).unwrap().code);
        // Several times what spawning the staged hook costs, so a removal that
        // reads the ledger without the lock has finished running it well inside
        // this window rather than merely being slow.
        std::thread::sleep(Duration::from_millis(1_500));
        assert!(
            !witness.exists(),
            "the removal confirmed its entry while a prune held the ledger lock"
        );
        drop(ledger);

        assert_eq!(removal.join().unwrap(), 0);
        assert!(witness.exists(), "the teardown never ran");
    }

    /// `env::LIFECYCLE_ONLY` names the three variables that describe one hook
    /// invocation rather than the checkout. The staged copy was resolved at
    /// setup, so all three of them in it are that setup's — and a teardown that
    /// passes `PADDOCK_WORKSPACE_ID` to `herdr` would address a workspace that
    /// closed days ago.
    #[cfg(unix)]
    #[test]
    fn a_staged_teardown_hears_this_removals_workspace_and_not_the_setups() {
        let td = TempDir::new("event-orphan-workspace");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        executable(
            &wt.join("teardown.sh"),
            &format!(
                "#!/bin/sh\nprintf %s \"$PADDOCK_WORKSPACE_ID\" > '{}'\n",
                witness.display()
            ),
        );
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[hooks]\nteardown = \"teardown.sh\"\n",
        )
        .unwrap();

        let cfg = config::load(&Discovery::at(&wt)).unwrap();
        let ident = identify(&wt, "repo");
        let block = claim_for(&state, &wt, &primary, &cfg);
        let mut created = removed_event(&wt, &primary);
        created.kind = Kind::Created;
        created.workspace_id = "ws-at-setup".into();
        let facts = facts_for(&created, &ident, block, &cfg);
        let env = Environment::build(&cfg, &facts).unwrap();
        launcher::cache_teardown(
            &state,
            &ident.as_seen,
            cfg.hooks.teardown.as_deref(),
            &env,
            &primary,
            STAGED_HOOK_BUDGET_MS,
        )
        .unwrap();
        fs::remove_dir_all(&wt).unwrap();
        assert_eq!(
            launcher::cached_teardown(&state, &wt).unwrap().vars["PADDOCK_WORKSPACE_ID"],
            "ws-at-setup"
        );

        let rt = Runtime::for_test(&state);
        let mut ev = removed_event(&wt, &primary);
        ev.workspace_id = "ws-now".into();
        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);
        assert_eq!(
            fs::read_to_string(&witness).unwrap(),
            "ws-now",
            "the teardown was handed the workspace it was staged in, not the one removing it"
        );
    }

    /// §5.6 promises the failure is reported and the staged copy — which can hold
    /// a resolved secret — does not outlive the removal. A release that fails
    /// must not take both promises down with it. The hook is the only thing
    /// running at the right moment, so it is what leaves the ledger unusable: a
    /// version paddock refuses to guess at fails the release without waiting out
    /// any lock.
    #[cfg(unix)]
    #[test]
    fn a_removal_whose_release_fails_still_clears_its_staged_copy_and_says_so() {
        let td = TempDir::new("event-release-fails");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let script = format!(
            "#!/bin/sh\nprintf '{{\"version\": 2, \"blocks\": {{}}}}' > '{}'\n",
            state.join("ports.json").display()
        );

        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, &script);
        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 1);
        assert!(
            launcher::cached_teardown(&state, &wt).is_none(),
            "the staged copy outlived the removal"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("could not release the ledger entry"), "{log}");
        assert!(log.contains("notify: paddock: release failed"), "{log}");
    }

    /// The `removed` that arrives with the checkout still in place. An [env]
    /// cycle is caught in the resolver, not at config load, so the environment
    /// fails to build with the ledger entry still held — and returning there
    /// leaks the block for good.
    #[cfg(unix)]
    #[test]
    fn a_teardown_whose_environment_cannot_be_resolved_still_releases_the_block() {
        let td = TempDir::new("event-teardown-env");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        executable(&wt.join("teardown.sh"), "#!/bin/sh\nexit 0\n");
        fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[hooks]\nteardown = \"teardown.sh\"\n[env]\nA = \"$B\"\nB = \"$A\"\n",
        )
        .unwrap();

        let cfg = config::load(&Discovery::at(&wt)).unwrap();
        let ident = identify(&wt, "repo");
        claim_for(&state, &wt, &primary, &cfg);
        let before = before_the_wait(&state, &wt);

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        let mut rep = Reporter::open(&rt, "repo_deadbeef", "removed", None);
        assert_eq!(
            tear_down(&rt, &ev, &cfg, &ident, &before, &mut rep).unwrap(),
            1
        );
        assert!(
            alloc::lookup(&state, &wt, &ident.canonical)
                .unwrap()
                .is_none(),
            "the block leaked when the environment could not be resolved"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("reference cycle"), "{log}");
        assert!(log.contains("notify: paddock: teardown failed"), "{log}");
    }

    /// §9 budgets one notification per completed hook, and a staged teardown is
    /// a completed hook — the same declared `[hooks] teardown`, run from §5.6's
    /// copy because the checkout it lived in is gone. This is the path every
    /// real `herdr worktree remove` takes, so silence here is silence for
    /// practically every teardown on the machine.
    #[cfg(unix)]
    #[test]
    fn a_staged_teardown_that_ran_is_notified_like_any_other_completed_hook() {
        let td = TempDir::new("event-orphan-notify");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        let block = alloc::lookup(&state, &wt, &identify(&wt, "repo").canonical)
            .unwrap()
            .unwrap();

        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 0);
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("notify: paddock: teardown done"), "{log}");
        assert!(
            log.contains(&format!("{}-{}", block.base, block.base + block.size - 1)),
            "the notification named no block: {log}"
        );
    }

    /// `herdr worktree remove art-902 && herdr worktree create art-902`, with the
    /// create's `git worktree add` landing before the removal is routed:
    /// `Discovery` finds a config, so the removal comes here rather than to
    /// [`release_orphan`], and then waits out the new worktree's setup hook.
    /// Every key in this module is the path, so what it finds afterwards is the
    /// replacement's block and the replacement's teardown.
    #[cfg(unix)]
    #[test]
    fn a_worktree_set_up_again_at_this_path_is_not_torn_down_by_the_removal_that_waited() {
        let td = TempDir::new("event-teardown-recreated");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let cfg = configured_worktree(&state, &wt, &primary, &script);
        let ident = identify(&wt, "repo");
        let before = before_the_wait(&state, &wt);

        // The replacement's setup, under the lock this removal is queued behind.
        let block = claim_for(&state, &wt, &primary, &cfg);
        stage_teardown(&state, &wt, &primary, &cfg, block, "ws-that-took-the-path");

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        let mut rep = Reporter::open(&rt, "repo_deadbeef", "removed", None);
        assert_eq!(
            tear_down(&rt, &ev, &cfg, &ident, &before, &mut rep).unwrap(),
            0
        );
        assert!(
            !witness.exists(),
            "the stale removal tore down the worktree that replaced it"
        );
        assert!(
            alloc::lookup(&state, &wt, &ident.canonical)
                .unwrap()
                .is_some(),
            "a live worktree's ports went back into circulation"
        );
        assert!(
            launcher::cached_teardown(&state, &wt).is_some(),
            "the replacement's staged teardown was deleted by the stale removal"
        );
    }

    /// The staged copy is `0600` and holds the resolved `[env]`, a worktree gets
    /// exactly one `removed`, and these two functions are the only things on the
    /// machine that delete it. An entry that a prune — or a `Ledger::load` that
    /// quarantined a corrupt file and rebuilt from empty — took first must
    /// therefore still take the copy with it, on the path where the checkout
    /// happened to outlive the event as much as on the other one.
    #[cfg(unix)]
    #[test]
    fn a_removal_with_no_entry_left_clears_the_staged_copy_on_a_surviving_checkout() {
        let td = TempDir::new("event-teardown-pruned");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let cfg = configured_worktree(&state, &wt, &primary, &script);
        let ident = identify(&wt, "repo");
        let before = before_the_wait(&state, &wt);
        alloc::release(&state, &wt, &ident.canonical)
            .unwrap()
            .unwrap();

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        let mut rep = Reporter::open(&rt, "repo_deadbeef", "removed", None);
        assert_eq!(
            tear_down(&rt, &ev, &cfg, &ident, &before, &mut rep).unwrap(),
            0
        );
        assert!(
            launcher::cached_teardown(&state, &wt).is_none(),
            "a resolved environment outlived the worktree it was resolved for"
        );
        assert!(
            !witness.exists(),
            "the teardown ran against ports another worktree may already hold"
        );
    }

    /// §10: a `ports.json` that cannot be read is never answered as "no entry",
    /// and it is not an event failure either. It is one machine-wide file, so
    /// propagating it out of here reports "paddock failed" for a worktree whose
    /// removal was fine, and takes the teardown, the staged copy and the sidebar
    /// token down on the way past.
    #[cfg(unix)]
    #[test]
    fn a_removal_that_cannot_read_the_ledger_stops_rather_than_failing_the_event() {
        let td = TempDir::new("event-teardown-unreadable");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let cfg = configured_worktree(&state, &wt, &primary, &script);
        let ident = identify(&wt, "repo");
        let before = before_the_wait(&state, &wt);
        truncate_ledger(&state);

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        let mut rep = Reporter::open(&rt, "repo_deadbeef", "removed", None);
        assert_eq!(
            tear_down(&rt, &ev, &cfg, &ident, &before, &mut rep).unwrap(),
            1
        );
        assert!(
            !witness.exists(),
            "a teardown ran against a block nobody could confirm"
        );
        assert!(
            launcher::cached_teardown(&state, &wt).is_some(),
            "the copy was discarded while a checkout at this path could still consume it"
        );
        let log = only_log(&state, "repo_deadbeef");
        assert!(log.contains("notify: paddock: removal stopped"), "{log}");
    }

    /// The mirror of the same exit with the checkout gone: nothing will ever
    /// fire for this path again, so a kept copy is a resolved `[env]` at `0600`
    /// that nothing can run. §5.6 answers the busy exit the same way, and these
    /// are the same question.
    #[cfg(unix)]
    #[test]
    fn a_removal_that_cannot_confirm_its_block_does_not_strand_a_resolved_environment() {
        let td = TempDir::new("event-orphan-unconfirmable");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let (rt, ev) = removed_with_staged_teardown(&state, &wt, &primary, "#!/bin/sh\nexit 0\n");
        let id = staged_id(&state, &wt);
        truncate_ledger(&state);

        assert_eq!(release_orphan(&rt, &ev).unwrap().code, 1);
        assert!(
            launcher::cached_teardown(&state, &wt).is_none(),
            "a resolved environment was left with nothing that will ever run it"
        );
        let log = only_log(&state, &id);
        assert!(log.contains("discarded"), "{log}");
    }

    /// What happened to this key between the removal reading it and taking the
    /// worktree lock.
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy)]
    enum Meanwhile {
        /// §5.5's prune, or a `Ledger::load` that quarantined a corrupt file and
        /// rebuilt from empty.
        EntryTaken,
        /// A full disk truncated the one ledger every repo on the machine shares.
        LedgerUnreadable,
    }

    /// What a removal did with the state under one key.
    #[cfg(unix)]
    #[derive(Debug, PartialEq)]
    struct Outcome {
        code: i32,
        entry_recorded: bool,
        staged_kept: bool,
        teardown_ran: bool,
    }

    #[cfg(unix)]
    fn removal_outcome(tag: &str, meanwhile: Meanwhile, orphan: bool) -> Outcome {
        let td = TempDir::new(tag);
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let primary = td.child_dir("primary");
        let witness = td.join("witness");
        let script = format!("#!/bin/sh\necho ran > '{}'\n", witness.display());
        let cfg = configured_worktree(&state, &wt, &primary, &script);
        let ident = identify(&wt, "repo");
        let before = before_the_wait(&state, &wt);

        match meanwhile {
            Meanwhile::EntryTaken => {
                alloc::release(&state, &wt, &ident.canonical)
                    .unwrap()
                    .unwrap();
            }
            Meanwhile::LedgerUnreadable => truncate_ledger(&state),
        }
        // Herdr deletes the checkout on every removal; *when* it finishes is the
        // only thing that picks a path, so it is held constant here.
        fs::remove_dir_all(&wt).unwrap();

        let rt = Runtime::for_test(&state);
        let ev = removed_event(&wt, &primary);
        let code = if orphan {
            release_orphan(&rt, &ev).unwrap().code
        } else {
            let mut rep = Reporter::open(&rt, "repo_deadbeef", "removed", None);
            tear_down(&rt, &ev, &cfg, &ident, &before, &mut rep).unwrap()
        };
        Outcome {
            code,
            entry_recorded: alloc::lookup(&state, &wt, &ident.canonical)
                .unwrap_or_default()
                .is_some(),
            staged_kept: launcher::cached_teardown(&state, &wt).is_some(),
            teardown_ran: witness.exists(),
        }
    }

    /// The assumption this whole file leans on — Herdr deletes the checkout
    /// before firing `worktree.removed` (§5.6), so [`release_orphan`] is the path
    /// that matters — is a claim about the current behaviour of another program,
    /// and it is unenforceable from here. What is enforceable is that it decides
    /// nothing: it picks which function runs, and for the same state under the
    /// same key both must answer the same. Only the teardown-then-release path
    /// itself differs, and it has to — the copy §5.6 stages exists precisely
    /// because the checkout the hook lived in is gone.
    #[cfg(unix)]
    #[test]
    fn both_removal_paths_answer_the_same_state_the_same_way() {
        for meanwhile in [Meanwhile::EntryTaken, Meanwhile::LedgerUnreadable] {
            let orphan = removal_outcome("event-agree-orphan", meanwhile, true);
            let survived = removal_outcome("event-agree-teardown", meanwhile, false);
            assert_eq!(
                orphan, survived,
                "the two removal paths disagree about {meanwhile:?}, so which one Herdr's \
                 deletion order picks is visible to the user"
            );
            assert!(!orphan.teardown_ran && !orphan.staged_kept);
        }
    }
}
